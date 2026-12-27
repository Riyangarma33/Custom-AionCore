//! Integration tests for workspace skill discovery, explicit selection, and slash commands.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use aionui_ai_agent::{AgentError, IWorkerTaskManager};
use aionui_api_types::{CloneConversationRequest, CreateConversationRequest, UpdateConversationRuntimeBindingsRequest};
use aionui_common::{AgentKillReason, TimestampMs};
use aionui_conversation::ConversationService;
use aionui_conversation::skill_resolver::ExtensionSkillResolver;
use aionui_db::{
    SqliteAcpSessionRepository, SqliteAgentMetadataRepository, SqliteConversationRepository, SqliteSkillRepository,
    init_database_memory,
};
use aionui_extension::SkillPaths;
use aionui_realtime::EventBroadcaster;
use serde_json::json;
use tempfile::TempDir;

struct TestBroadcaster;
impl EventBroadcaster for TestBroadcaster {
    fn broadcast(&self, _event: aionui_api_types::WebSocketMessage<serde_json::Value>) {}
}

struct NoopTaskManager;
#[async_trait::async_trait]
impl IWorkerTaskManager for NoopTaskManager {
    fn get_task(&self, _: &str) -> Option<aionui_ai_agent::AgentInstance> {
        None
    }
    async fn get_or_build_task(
        &self,
        _: &str,
        _: aionui_ai_agent::types::BuildTaskOptions,
    ) -> Result<aionui_ai_agent::AgentInstance, AgentError> {
        Err(AgentError::internal("noop"))
    }
    fn kill(&self, _: &str, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill_and_wait(
        &self,
        _: &str,
        _: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        0
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        vec![]
    }
}

fn make_paths(base: &Path) -> Arc<SkillPaths> {
    Arc::new(SkillPaths {
        data_dir: base.to_path_buf(),
        user_skills_dir: base.join("skills"),
        cron_skills_dir: base.join("cron").join("skills"),
        builtin_skills_dir: base.join("builtin-skills"),
        builtin_rules_dir: base.join("builtin-rules"),
        assistant_rules_dir: base.join("assistant-rules"),
        assistant_skills_dir: base.join("assistant-skills"),
    })
}

#[tokio::test]
async fn test_conversation_creation_discovers_workspace_skills_without_auto_enabling() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    let skill_dir = ws.join(".claude").join("skills").join("ops-aws");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: ops-aws\ndescription: AWS Infrastructure Guardian\n---\n# AWS Ops\n\nManage AWS.",
    )
    .unwrap();

    let db = init_database_memory().await.unwrap();
    sqlx::query("INSERT INTO users (id, username, password_hash, created_at, updated_at) VALUES (?, ?, '', 0, 0)")
        .bind("user_test")
        .bind("user_test")
        .execute(db.pool())
        .await
        .unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let skill_repo = Arc::new(SqliteSkillRepository::new(db.pool().clone()));
    let paths = make_paths(tmp.path());
    let skill_resolver = Arc::new(ExtensionSkillResolver::new(paths.clone(), skill_repo));

    let broadcaster = Arc::new(TestBroadcaster);
    let agent_metadata_repo = Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone()));
    let acp_session_repo = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
    let task_mgr: Arc<dyn IWorkerTaskManager> = Arc::new(NoopTaskManager);

    let svc = ConversationService::new(
        tmp.path().to_path_buf(),
        broadcaster,
        skill_resolver,
        task_mgr.clone(),
        repo,
        agent_metadata_repo,
        acp_session_repo,
    );
    svc.with_mcp_server_repo(Arc::new(aionui_db::SqliteMcpServerRepository::new(db.pool().clone())));

    // 1. Create conversation with workspace containing ops-aws
    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "name": "Ops Conv",
        "extra": {
            "workspace": ws.to_str().unwrap(),
            "backend": "claude",
        }
    }))
    .unwrap();

    let created = svc.create("user_test", req).await.unwrap();

    // An existing conversation must remain hidden from another user.
    assert!(matches!(
        svc.get_slash_commands("system_default_user", &created.id).await,
        Err(aionui_conversation::ConversationError::NotFound { .. })
    ));

    // Invariant: extra.skills remains empty of workspace skills!
    let skills = created.extra["skills"].as_array().expect("skills array");
    assert!(
        skills.is_empty() || !skills.iter().any(|s| s.as_str() == Some("ops-aws")),
        "ops-aws must NOT be auto-enabled in extra.skills on creation"
    );

    // Discovered workspace skills are surfaced under workspace_skills / suggested_skills
    let ws_skills = created.extra["workspace_skills"]
        .as_array()
        .expect("workspace_skills array");
    assert_eq!(ws_skills.len(), 1);
    assert_eq!(ws_skills[0]["name"], "ops-aws");
    assert_eq!(ws_skills[0]["description"], "AWS Infrastructure Guardian");
    assert_eq!(created.extra["suggested_skills"], created.extra["workspace_skills"]);

    // A legacy row missing discovery metadata is backfilled on read and persisted.
    let mut legacy_extra = created.extra.clone();
    let obj = legacy_extra.as_object_mut().unwrap();
    obj.remove("workspace_skills");
    obj.remove("suggested_skills");
    sqlx::query("UPDATE conversations SET extra = ? WHERE id = ? AND user_id = ?")
        .bind(legacy_extra.to_string())
        .bind(&created.id)
        .bind("user_test")
        .execute(db.pool())
        .await
        .unwrap();
    let backfilled = svc.get("user_test", &created.id).await.unwrap();
    assert_eq!(backfilled.extra["workspace_skills"], created.extra["workspace_skills"]);
    assert_eq!(backfilled.extra["suggested_skills"], created.extra["workspace_skills"]);
    let stored: String = sqlx::query_scalar("SELECT extra FROM conversations WHERE id = ? AND user_id = ?")
        .bind(&created.id)
        .bind("user_test")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["workspace_skills"], created.extra["workspace_skills"]);
    assert_eq!(stored["suggested_skills"], created.extra["workspace_skills"]);

    // Existing discovery metadata, including an empty array, must not be rescanned.
    for existing in [json!([]), created.extra["workspace_skills"].clone()] {
        let mut extra = backfilled.extra.clone();
        extra["workspace_skills"] = existing.clone();
        extra["suggested_skills"] = json!(["preserve-existing-alias"]);
        sqlx::query("UPDATE conversations SET extra = ? WHERE id = ? AND user_id = ?")
            .bind(extra.to_string())
            .bind(&created.id)
            .bind("user_test")
            .execute(db.pool())
            .await
            .unwrap();
        let fetched = svc.get("user_test", &created.id).await.unwrap();
        assert_eq!(fetched.extra["workspace_skills"], existing);
        assert_eq!(fetched.extra["suggested_skills"], json!(["preserve-existing-alias"]));
    }
    sqlx::query("UPDATE conversations SET extra = ? WHERE id = ? AND user_id = ?")
        .bind(backfilled.extra.to_string())
        .bind(&created.id)
        .bind("user_test")
        .execute(db.pool())
        .await
        .unwrap();

    // 2. Disabled skill does NOT appear in slash commands
    let slash_cmds = svc.get_slash_commands("user_test", &created.id).await.unwrap();
    assert!(
        !slash_cmds.iter().any(|c| c.command == "ops-aws"),
        "disabled workspace skill must not appear in slash commands"
    );

    // 3. User explicitly enables ops-aws via Phase 2A update_runtime_bindings
    let update_req = UpdateConversationRuntimeBindingsRequest {
        mcp_server_ids: None,
        skills: Some(vec!["ops-aws".to_string()]),
    };
    let update_resp = svc
        .update_runtime_bindings("user_test", &created.id, update_req, &task_mgr)
        .await
        .unwrap();

    assert_eq!(update_resp.skills, vec!["ops-aws"]);
    assert_eq!(update_resp.conversation.extra["skills"], json!(["ops-aws"]));

    // 4. Now that ops-aws is enabled, it surfaces in slash commands with its frontmatter description!
    let slash_cmds_after = svc.get_slash_commands("user_test", &created.id).await.unwrap();
    let aws_cmd = slash_cmds_after
        .iter()
        .find(|c| c.command == "ops-aws")
        .expect("ops-aws slash command must be present once enabled");
    assert_eq!(aws_cmd.description, "AWS Infrastructure Guardian");

    // A preset/global skill with the same name does not opt into the project copy.
    let builtin = paths.builtin_skills_dir.join("ops-aws");
    fs::create_dir_all(&builtin).unwrap();
    fs::write(
        builtin.join("SKILL.md"),
        "---\nname: ops-aws\ndescription: Global AWS skill\n---\nGlobal body",
    )
    .unwrap();
    let mut draft = json!({
        "type": "aionrs",
        "extra": { "workspace": ws, "preset_enabled_skills": ["ops-aws"] }
    });
    let sources = |id: &str| aionui_extension::skill_view::view_skills_dir(tmp.path(), "user_test", id).unwrap();
    for selection in [None, Some(json!([])), Some(json!(["ops-aws", "ops-aws"]))] {
        let checked = selection.as_ref().is_some_and(|value| *value != json!([]));
        let mut draft = draft.clone();
        if let Some(selection) = selection {
            draft["extra"]["selected_workspace_skill_names"] = selection;
        }
        let created = svc
            .create("user_test", serde_json::from_value(draft).unwrap())
            .await
            .unwrap();
        assert!(created.extra.get("selected_workspace_skill_names").is_none());
        assert_eq!(
            created.extra["workspace_skill_names"],
            if checked { json!(["ops-aws"]) } else { json!([]) }
        );
        assert_eq!(
            fs::canonicalize(sources(&created.id).join("ops-aws")).unwrap(),
            fs::canonicalize(if checked { &skill_dir } else { &builtin }).unwrap()
        );
        let commands = svc.get_slash_commands("user_test", &created.id).await.unwrap();
        let command = commands.iter().find(|cmd| cmd.command == "ops-aws").unwrap();
        assert_eq!(
            command.description,
            if checked {
                "AWS Infrastructure Guardian"
            } else {
                "Global AWS skill"
            }
        );
    }

    // Reject an invalid snapshot rather than silently treating it as an empty selection.
    let mut malformed = draft.clone();
    malformed["extra"]["selected_workspace_skill_names"] = json!("ops-aws");
    assert!(matches!(
        svc.create("user_test", serde_json::from_value(malformed).unwrap()).await,
        Err(aionui_conversation::ConversationError::BadRequest { reason })
            if reason == "selected_workspace_skill_names must be an array of names"
    ));

    // Selecting an existing global name is stale if its workspace copy disappeared.
    draft["extra"]["selected_workspace_skill_names"] = json!(["ops-aws"]);
    fs::rename(&skill_dir, tmp.path().join("removed-skill")).unwrap();
    assert!(
        matches!(svc.create("user_test", serde_json::from_value(draft.clone()).unwrap()).await,
        Err(aionui_conversation::ConversationError::WorkspaceSkillSelectionStale { names }) if names == ["ops-aws"])
    );
    fs::rename(tmp.path().join("removed-skill"), &skill_dir).unwrap();

    // Clone must ignore the create-only field, including when the catalog matches.
    let cloned = svc
        .clone_create(
            "user_test",
            CloneConversationRequest {
                conversation: serde_json::from_value(draft.clone()).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(cloned.extra.get("workspace_skill_names").is_none());
    assert!(cloned.extra.get("selected_workspace_skill_names").is_none());
    assert_eq!(
        fs::canonicalize(sources(&cloned.id).join("ops-aws")).unwrap(),
        fs::canonicalize(&builtin).unwrap()
    );

    draft["extra"].as_object_mut().unwrap().remove("workspace");
    assert!(matches!(
        svc.create("user_test", serde_json::from_value(draft).unwrap()).await,
        Err(aionui_conversation::ConversationError::WorkspaceSkillSelectionStale { .. })
    ));
}
