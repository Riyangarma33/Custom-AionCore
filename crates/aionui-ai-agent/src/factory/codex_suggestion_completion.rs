//! Owner-scoped Codex launch resolution without constructing a chat session.
use super::AgentFactoryDeps;
use crate::{session_context::AgentSessionKind, types::BuildTaskOptions};
use aionui_common::{CommandSpec, EnvVar};
use std::sync::Arc;

/// Resolve the same catalog/executable identity as interactive Codex, but never
/// carry helper tokens, skills, tools, resume bindings, or chat event channels.
pub async fn complete(
    deps: Arc<AgentFactoryDeps>,
    options: BuildTaskOptions,
    context: String,
    allow_local_cli_identity: bool,
) -> Result<Vec<String>, &'static str> {
    // The current process spawner inherits HOME/auth. Only the explicitly local
    // identity mode authorizes that machine identity. Multi-user deployments
    // must fail closed until a per-owner CLI home/spawner exists.
    let user_id = &options.context.conversation.user_id;
    authorize_cli_identity(allow_local_cli_identity, user_id)?;
    let AgentSessionKind::Acp(acp) = &options.context.kind else {
        return Err("unsupported suggestion backend");
    };
    let meta = super::acp::resolve_catalog_metadata(&deps.agent_registry, &acp.config, user_id)
        .await
        .map_err(|_| "codex authorization unavailable")?;
    if meta.backend.as_deref() != Some("codex") || !meta.enabled || !meta.available {
        return Err("codex authorization unavailable");
    }
    let model = acp
        .session_snapshot
        .as_ref()
        .and_then(|s| s.current_model_id.as_ref().map(|id| id.as_str().to_owned()))
        .or_else(|| acp.config.current_model_id.clone())
        .filter(|m| !m.trim().is_empty())
        .ok_or("selected codex model unavailable")?;
    let command =
        crate::session_agent::resolve_session_cli_program("codex", &meta).ok_or("codex executable unavailable")?;
    let spec = CommandSpec {
        command,
        args: vec!["app-server".into(), "--stdio".into()],
        env: meta
            .env
            .iter()
            .map(|entry| EnvVar {
                name: entry.name.clone(),
                value: entry.value.clone(),
            })
            .collect(),
        cwd: Some(options.context.workspace.path.clone()),
    };
    let result =
        aionui_session::codex_suggestions::complete(deps.session_spawner.clone(), spec, &model, &context).await;
    let latest = super::acp::resolve_catalog_metadata(&deps.agent_registry, &acp.config, user_id)
        .await
        .map_err(|_| "codex authorization changed")?;
    if !latest.enabled
        || !latest.available
        || latest.backend != meta.backend
        || !latest
            .env
            .iter()
            .map(|e| (&e.name, &e.value))
            .eq(meta.env.iter().map(|e| (&e.name, &e.value)))
        || crate::session_agent::resolve_session_cli_program("codex", &latest)
            != crate::session_agent::resolve_session_cli_program("codex", &meta)
    {
        return Err("codex authorization changed");
    }
    result
}

fn authorize_cli_identity(local: bool, user_id: &str) -> Result<(), &'static str> {
    if local && user_id == "system_default_user" {
        Ok(())
    } else {
        Err("owner-isolated codex launch unavailable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[tokio::test]
    async fn inflight_catalog_revocation_and_environment_changes_reject_results() {
        use crate::session_context::{
            AcpSessionBuildContext, AgentSessionContext, ConversationContext, WorkspaceContext,
        };
        use aionui_common::{AgentType, ProviderWithModel};
        use aionui_db::{
            SqliteAcpSessionRepository, SqliteAgentMetadataRepository, SqliteProviderRepository, init_database_memory,
        };
        use std::os::unix::fs::PermissionsExt;
        for change in ["enabled", "env_override", "command_override"] {
            let dir = tempfile::tempdir().unwrap();
            let entered = dir.path().join("entered");
            let release = dir.path().join("release");
            let protocol = dir.path().join("protocol.py");
            std::fs::write(&protocol, r#"import json, sys, time
from pathlib import Path
root = Path(__file__).parent
def emit(v): print(json.dumps(v), flush=True)
for line in sys.stdin:
 f = json.loads(line)
 if f['method'] == 'initialize': emit({'id':1,'result':{}})
 elif f['method'] == 'thread/start':
  emit({'id':2,'result':{'thread':{'id':'t','ephemeral':True},'model':'selected','isolatedDynamicTools':True,'runtimeWorkspaceRoots':[],'instructionSources':[]}})
 elif f['method'] == 'turn/start':
  emit({'id':3,'result':{'turn':{'id':'u'}}})
  (root/'entered').touch()
  while not (root/'release').exists(): time.sleep(.01)
  emit({'method':'item/completed','params':{'threadId':'t','item':{'type':'agentMessage','text':'{"choices":["Stale choice"]}'}}})
  emit({'method':'turn/completed','params':{'threadId':'t','turn':{'id':'u','status':'completed','error':None}}})
"#).unwrap();
            let executable = dir.path().join("codex-fixture");
            std::fs::write(&executable, format!("#!/bin/sh\nif [ \"$1\" = --version ]; then printf 'codex-cli 0.179.0\\n'; exit 0; fi\nexec /usr/bin/python3 '{}'\n", protocol.display())).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
            let db = init_database_memory().await.unwrap();
            sqlx::query("UPDATE agent_metadata SET enabled=1, command_override=? WHERE id='8e1acf31'")
                .bind(executable.to_str().unwrap())
                .execute(db.pool())
                .await
                .unwrap();
            let registry =
                crate::registry::AgentRegistry::new(Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())));
            let deps = Arc::new(AgentFactoryDeps {
                skill_manager: crate::AcpSkillManager::new(Arc::new(aionui_extension::resolve_skill_paths(
                    dir.path(),
                    dir.path(),
                ))),
                provider_repo: Arc::new(SqliteProviderRepository::new(db.pool().clone())),
                conversation_repo: None,
                encryption_key: [0; 32],
                agent_registry: registry,
                acp_agent_service: crate::AcpSessionSyncService::new(Arc::new(SqliteAcpSessionRepository::new(
                    db.pool().clone(),
                ))),
                data_dir: dir.path().to_path_buf(),
                dump_prompts: false,
                broadcaster: Arc::new(aionui_realtime::BroadcastEventBus::new(16)),
                backend_binary_path: Arc::new(dir.path().join("unused")),
                mcp_server_repo: None,
                session_spawner: Arc::new(aionui_process::RealSpawner::new(
                    Arc::new(aionui_process::FileRegistryStore::new(dir.path())),
                    uuid::Uuid::new_v4(),
                    "catalog-test",
                )),
                antigravity_hook_base_url: None,
                antigravity_hook_tokens: Arc::new(crate::antigravity_hook::HookTokenRegistry::new()),
            });
            let options = BuildTaskOptions::new(AgentSessionContext {
                conversation: ConversationContext {
                    conversation_id: "catalog-race".into(),
                    user_id: "system_default_user".into(),
                    agent_type: AgentType::Acp,
                    source: None,
                },
                workspace: WorkspaceContext {
                    path: dir.path().to_string_lossy().into_owned(),
                    stored_path: String::new(),
                    is_custom: true,
                },
                model: ProviderWithModel {
                    provider_id: String::new(),
                    model: String::new(),
                    use_model: None,
                },
                skills: vec![],
                runtime_env: vec![],
                team: None,
                kind: AgentSessionKind::Acp(Box::new(AcpSessionBuildContext {
                    config: aionui_api_types::AcpBuildExtra {
                        backend: Some("codex".into()),
                        agent_id: Some("8e1acf31".into()),
                        current_model_id: Some("selected".into()),
                        ..Default::default()
                    },
                    team: None,
                    belongs_to_team: false,
                    session_id: None,
                    session_snapshot: None,
                })),
            });
            let mut task = tokio::spawn(complete(deps, options, "synthetic context".into(), true));
            tokio::select! {
                result = &mut task => panic!("invocation exited before gate: {result:?}"),
                gate = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while !entered.exists() { tokio::time::sleep(std::time::Duration::from_millis(10)).await; }
                }) => {
                    if gate.is_err() {
                        task.abort();
                        let _ = task.await;
                        panic!("isolated invocation must reach gated turn");
                    }
                }
            }
            match change {
                "enabled" => {
                    sqlx::query("UPDATE agent_metadata SET enabled=0 WHERE id='8e1acf31'")
                        .execute(db.pool())
                        .await
                        .unwrap();
                }
                "env_override" => {
                    sqlx::query("UPDATE agent_metadata SET env_override=? WHERE id='8e1acf31'")
                        .bind(r#"[{"name":"SYNTHETIC_CONFIG","value":"changed"}]"#)
                        .execute(db.pool())
                        .await
                        .unwrap();
                }
                _ => {
                    sqlx::query("UPDATE agent_metadata SET command_override='/bin/echo' WHERE id='8e1acf31'")
                        .execute(db.pool())
                        .await
                        .unwrap();
                }
            }
            std::fs::write(&release, "").unwrap();
            assert_eq!(task.await.unwrap(), Err("codex authorization changed"), "{change}");
        }
    }

    #[test]
    fn machine_credentials_are_only_authorized_for_local_identity() {
        assert_eq!(authorize_cli_identity(true, "system_default_user"), Ok(()));
        for (local, user) in [(false, "system_default_user"), (false, "tenant"), (true, "tenant")] {
            assert_eq!(
                authorize_cli_identity(local, user),
                Err("owner-isolated codex launch unavailable")
            );
        }
    }
}
