use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use aion_config::config::{CompactContextWindowSource, McpServerConfig, TransportType};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::time::timeout;

use super::*;
use crate::agent_task::IAgentTask;
use crate::protocol::events::FinishEventData;

async fn assert_no_stop_signal(agent: &AionrsAgentManager) {
    let notified = agent.cancel_notify.notified();
    tokio::pin!(notified);

    assert!(
        timeout(Duration::from_millis(20), &mut notified).await.is_err(),
        "idle stop must not leave a stale cancellation signal for the next turn"
    );
}

fn make_test_config() -> AionrsResolvedConfig {
    AionrsResolvedConfig {
        provider: "anthropic".into(),
        api_key: "sk-test-key".into(),
        model: "claude-sonnet-4-20250514".into(),
        base_url: None,
        system_prompt: None,
        max_tokens: None,
        max_turns: None,
        max_tool_call_malformed_turns: None,
        max_tool_call_failure_turns: None,
        compat_overrides: Default::default(),
        session_directory: env::temp_dir().join("aionrs-test-sessions"),
        session_mode: None,
        skills: Vec::new(),
        extra_mcp_servers: HashMap::new(),
        bedrock_config: None,
        runtime_env: Vec::new(),
        prompt_dump_dir: None,
    }
}

#[tokio::test]
async fn native_skill_tool_uses_the_conversation_snapshot() {
    use crate::capability::skill_manager::AcpSkillManager;
    use crate::factory::aionrs::prepare_isolated_skill_root;
    use aionui_extension::SkillPaths;

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let workspace = tmp.path().join("actual-project");
    let write_skill = |dir: PathBuf, name: &str, body: &str| {
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Test skill\n---\n{body}"),
        )
        .unwrap();
    };
    write_skill(
        workspace.join(".aionrs/skills/shared-39f"),
        "shared-39f",
        "workspace body",
    );
    write_skill(
        workspace.join(".aionrs/skills/unselected-39f"),
        "unselected-39f",
        "unselected body",
    );
    write_skill(
        workspace.join(".claude/skills/checked-39f"),
        "checked-39f",
        "checked body",
    );
    let paths = SkillPaths {
        data_dir: data_dir.clone(),
        user_skills_dir: data_dir.join("skills"),
        cron_skills_dir: data_dir.join("cron"),
        builtin_skills_dir: data_dir.join("builtin-skills"),
        builtin_rules_dir: data_dir.join("builtin-rules"),
        assistant_rules_dir: data_dir.join("assistant-rules"),
        assistant_skills_dir: data_dir.join("assistant-skills"),
    };
    write_skill(
        paths.builtin_skills_dir.join("shared-39f"),
        "shared-39f",
        "builtin body",
    );
    let manager = AcpSkillManager::new(Arc::new(paths));
    for (label, names, selected, expected) in [
        ("empty", vec![], Some(vec![]), None),
        ("global", vec!["shared-39f"], Some(vec![]), Some("builtin body")),
        (
            "checked",
            vec!["shared-39f", "checked-39f"],
            Some(vec!["shared-39f", "checked-39f"]),
            Some("workspace body"),
        ),
        ("missing", vec!["shared-39f"], Some(vec!["shared-39f"]), None),
        ("legacy", vec![], None, None),
    ] {
        if label == "missing" {
            fs::remove_dir_all(workspace.join(".aionrs/skills/shared-39f")).unwrap();
        }
        let names: Vec<String> = names.into_iter().map(str::to_owned).collect();
        let selected = selected.map(|values| values.into_iter().map(str::to_owned).collect::<Vec<_>>());
        let root = prepare_isolated_skill_root(
            &manager,
            &data_dir,
            "test-user",
            label,
            &workspace,
            &names,
            selected.as_deref(),
        )
        .await
        .unwrap();
        let root_path = root.clone();
        let mut config = make_test_config();
        config.session_directory = data_dir.join("sessions");
        let agent = AionrsAgentManager::new_with_skill_root(
            label.into(),
            workspace.to_string_lossy().into_owned(),
            config,
            None,
            root,
        )
        .await
        .unwrap();
        assert_eq!(agent.workspace(), workspace.to_str().unwrap());
        {
            let mut engine = agent.engine.lock().await;
            assert_eq!(
                engine.skill_names().iter().any(|name| name == "unselected-39f"),
                label == "legacy"
            );
            let tool = engine
                .registry_mut()
                .get("Skill")
                .expect("bootstrap must register the real SDK Skill tool");
            let unchecked = tool.execute(serde_json::json!({"skill":"unselected-39f"})).await;
            assert_eq!(unchecked.is_error, label != "legacy", "{label}");
            let shared = tool.execute(serde_json::json!({"skill":"shared-39f"})).await;
            if let Some(body) = expected {
                assert!(
                    !shared.is_error && shared.content.contains(body),
                    "{label}: {}",
                    shared.content
                );
            } else {
                assert!(
                    shared.is_error && shared.content.contains("not found"),
                    "{label}: {}",
                    shared.content
                );
            }
            if label == "checked" {
                let checked = tool.execute(serde_json::json!({"skill":"checked-39f"})).await;
                assert!(!checked.is_error && checked.content.contains("checked body"));
            }
        }
        if let Some(path) = root_path {
            assert!(path.is_dir());
            let link_targets: Vec<PathBuf> = fs::read_dir(path.join(".aionrs/skills"))
                .unwrap()
                .map(|entry| fs::read_link(entry.unwrap().path()).unwrap())
                .collect();
            let expected_links = match label {
                "global" => 1,
                "checked" => 2,
                _ => 0,
            };
            assert_eq!(link_targets.len(), expected_links, "{label}: linked skills");

            // The path the model saw must survive the agent: a rebuilt runtime
            // reuses the same root, so base directories recorded in earlier turns
            // keep resolving.
            drop(agent);
            assert!(path.is_dir(), "{label}: the root must outlive the agent");
            let rebuilt = prepare_isolated_skill_root(
                &manager,
                &data_dir,
                "test-user",
                label,
                &workspace,
                &names,
                selected.as_deref(),
            )
            .await
            .unwrap();
            assert_eq!(rebuilt.as_deref(), Some(path.as_path()), "{label}: stable path");

            // Removing the conversation's view deletes only links, never the
            // project or built-in skill directories behind them.
            aionui_extension::skill_view::remove_view(&data_dir, "test-user", label)
                .await
                .unwrap();
            assert!(!path.exists(), "{label}: the root goes away with the view");
            for target in link_targets {
                assert!(
                    target.join("SKILL.md").is_file(),
                    "{label}: removing the view must not delete {}",
                    target.display()
                );
            }
        }
    }
}

fn make_cli_args(project_dir: PathBuf, provider: &str, model: &str) -> CliArgs {
    CliArgs {
        provider: Some(provider.to_owned()),
        api_key: Some("sk-test-key".to_owned()),
        base_url: None,
        model: Some(model.to_owned()),
        max_tokens: None,
        thinking: None,
        thinking_budget: None,
        max_turns: None,
        max_tool_call_malformed_turns: None,
        max_tool_call_failure_turns: None,
        system_prompt: None,
        profile: None,
        auto_approve: false,
        project_dir: Some(project_dir),
    }
}

#[test]
fn resolve_aionui_config_discards_standalone_max_token_settings() {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join(".aionrs.toml"),
        r#"
[default]
max_tokens = 1234

[providers.openai.compat]
default_max_tokens = 2345

[[providers.openai.compat.model_max_tokens]]
pattern = "gpt-test"
max_tokens = 3456
"#,
    )
    .unwrap();
    let cli_args = make_cli_args(project.path().to_path_buf(), "openai", "gpt-test");

    let standalone = Config::resolve(&cli_args).unwrap();
    assert_eq!(standalone.max_tokens, Some(1234));
    assert_eq!(standalone.compat.default_max_tokens_for_model("gpt-test"), Some(3456));

    let embedded = resolve_aionui_config(&cli_args).unwrap();
    assert_eq!(embedded.max_tokens, None);
    assert_eq!(embedded.compat.default_max_tokens_for_model("gpt-test"), None);
}

#[test]
fn resolve_aionui_config_keeps_builtin_provider_max_token_policy() {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join(".aionrs.toml"),
        r#"
[providers.anthropic.compat]
default_max_tokens = 42

[[providers.anthropic.compat.model_max_tokens]]
pattern = "claude-sonnet-4-6"
max_tokens = 42
"#,
    )
    .unwrap();
    let cli_args = make_cli_args(project.path().to_path_buf(), "anthropic", "claude-sonnet-4-6");

    let embedded = resolve_aionui_config(&cli_args).unwrap();
    assert_eq!(embedded.max_tokens, None);
    assert_eq!(
        embedded.compat.default_max_tokens_for_model("claude-sonnet-4-6"),
        Some(128_000)
    );
}

#[test]
fn aionrs_final_input_dump_value_contains_raw_split_input_and_context() {
    let mut mcp_env = HashMap::new();
    mcp_env.insert("TOKEN".to_owned(), "raw-token-value".to_owned());

    let mut mcp_servers = HashMap::new();
    mcp_servers.insert(
        "raw-mcp".to_owned(),
        McpServerConfig {
            transport: TransportType::Stdio,
            command: Some("/bin/raw-mcp".to_owned()),
            args: Some(vec!["--serve".to_owned()]),
            env: Some(mcp_env),
            url: None,
            headers: None,
            deferred: Some(false),
            startup_timeout_ms: None,
        },
    );

    let context = AionrsFinalInputDumpContext {
        dump_dir: PathBuf::from("/tmp/prompt-dumps"),
        provider: "openai".to_owned(),
        model: "gpt-test".to_owned(),
        base_url: Some("https://example.test/v1".to_owned()),
        system_prompt: Some("assistant rule raw".to_owned()),
        session_mode: Some("yolo".to_owned()),
        skills: vec!["aionui-config".to_owned()],
        mcp_servers,
        runtime_env: vec![("AIONUI_RAW".to_owned(), "raw-env-value".to_owned())],
    };
    let data = SendMessageData {
        content: "team wake raw content".to_owned(),
        msg_id: "msg-aionrs-final".to_owned(),
        turn_id: Some("turn-aionrs-final".to_owned()),
        files: Vec::new(),
        inject_skills: Vec::new(),
    };

    let value = build_aionrs_final_input_dump_value("conv-aionrs", "/workspace", &context, &data);

    assert_eq!(value["kind"], "aionrs-final-input");
    assert_eq!(value["backend"], "aionrs");
    assert_eq!(value["conversation_id"], "conv-aionrs");
    assert_eq!(value["msg_id"], "msg-aionrs-final");
    assert_eq!(value["turn_id"], "turn-aionrs-final");
    assert_eq!(value["input"]["system_prompt"], "assistant rule raw");
    assert_eq!(value["input"]["user_content"], "team wake raw content");
    assert_eq!(value["resolved_context"]["provider"], "openai");
    assert_eq!(value["resolved_context"]["model"], "gpt-test");
    assert_eq!(value["resolved_context"]["workspace"]["path"], "/workspace");
    assert_eq!(value["resolved_context"]["skills"][0], "aionui-config");
    assert_eq!(
        value["resolved_context"]["mcp_servers"]["raw-mcp"]["env"]["TOKEN"],
        "raw-token-value"
    );
    assert_eq!(value["resolved_context"]["runtime_env"][0][1], "raw-env-value");
}

#[tokio::test]
async fn aionrs_agent_returns_correct_type() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert_eq!(agent.agent_type(), AgentType::Aionrs);
    assert_eq!(agent.workspace(), "/project");
    assert_eq!(agent.conversation_id(), "conv-1");
}

#[tokio::test]
async fn aionrs_agent_initial_status_is_pending() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert_eq!(agent.status(), Some(ConversationStatus::Pending));
}

#[tokio::test]
async fn aionrs_agent_subscribe_returns_receiver() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    let _rx = agent.subscribe();
}

#[tokio::test]
async fn aionrs_agent_kill_succeeds() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert!(agent.kill(None).is_ok());
    // Idle kill only clears transient state; task-manager removal owns lifecycle cleanup.
    assert_eq!(agent.status(), Some(ConversationStatus::Pending));
}

#[tokio::test]
async fn aionrs_agent_kill_with_reason_succeeds() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert!(agent.kill(Some(AgentKillReason::IdleTimeout)).is_ok());
}

#[tokio::test]
async fn aionrs_agent_kill_running_turn_sends_stop_signal() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    agent.runtime.reset_for_new_turn(ConversationStatus::Running);

    let notified = agent.cancel_notify.notified();
    tokio::pin!(notified);
    assert!(timeout(Duration::from_millis(20), &mut notified).await.is_err());

    agent
        .kill(Some(AgentKillReason::ConversationDeleted))
        .expect("kill should request stop");

    timeout(Duration::from_millis(50), &mut notified)
        .await
        .expect("running kill should wake in-flight turn");
}

#[tokio::test]
async fn aionrs_agent_kill_and_wait_waits_for_running_turn_terminal() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    agent.runtime.reset_for_new_turn(ConversationStatus::Running);

    let wait = agent.kill_and_wait(Some(AgentKillReason::ConversationDeleted));
    tokio::pin!(wait);
    assert!(
        timeout(Duration::from_millis(20), &mut wait).await.is_err(),
        "kill_and_wait must not return before a running turn reaches a terminal event"
    );

    agent.runtime.emit_finish(None);
    agent.turn_finished_notify.notify_waiters();

    timeout(Duration::from_millis(50), &mut wait)
        .await
        .expect("kill_and_wait should return after terminal notification");
}

#[tokio::test]
async fn aionrs_agent_kill_idle_turn_does_not_leave_stale_stop_signal() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();

    agent
        .kill(Some(AgentKillReason::ConversationDeleted))
        .expect("idle kill should be harmless");

    assert_no_stop_signal(&agent).await;
}

#[tokio::test]
async fn aionrs_agent_confirmations_initially_empty() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert!(agent.get_confirmations().is_empty());
}

#[tokio::test]
async fn aionrs_agent_get_slash_commands_does_not_wait_for_engine_lock() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();

    let _engine_guard = agent.engine.lock().await;
    let commands = timeout(Duration::from_millis(50), agent.get_slash_commands())
        .await
        .expect("slash command metadata should not wait for an active engine run")
        .unwrap();

    assert!(!commands.is_empty());
}

#[tokio::test]
async fn aionrs_agent_check_approval_returns_false_by_default() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert!(!agent.check_approval("any_action", None));
}

#[tokio::test]
async fn stop_only_signals_in_flight_run() {
    let agent = AionrsAgentManager::new("conv-stop".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    let mut rx = agent.subscribe();

    agent.cancel().await.unwrap();

    assert_eq!(agent.status(), Some(ConversationStatus::Pending));
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    assert_no_stop_signal(&agent).await;
}

#[tokio::test]
async fn runtime_can_emit_error_and_finish() {
    let agent = AionrsAgentManager::new("conv-err".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    let mut rx = agent.subscribe();

    agent.runtime.emit_error("test error");
    // emit_error sets status to Finished, so emit_finish is a no-op here.
    // We emit directly for the Finish broadcast path test:
    agent
        .runtime
        .emit(AgentStreamEvent::Finish(FinishEventData { session_id: None }));

    match rx.try_recv().unwrap() {
        AgentStreamEvent::Error(data) => assert_eq!(data.message, "test error"),
        other => panic!("Expected Error, got {:?}", other),
    }
    match rx.try_recv().unwrap() {
        AgentStreamEvent::Finish(_) => {}
        other => panic!("Expected Finish, got {:?}", other),
    }
}

#[test]
fn build_aionrs_config_sets_max_sessions_retention_override() {
    let cfg = make_test_config();
    let config = build_aionrs_config("/tmp/test-workspace", &cfg).unwrap();
    assert!(
        config.session.max_sessions >= 10_000,
        "max_sessions must be at least 10,000 to prevent LRU session eviction, was {}",
        config.session.max_sessions
    );
}

#[test]
fn build_aionrs_config_uses_db_override_when_present() {
    let mut cfg = make_test_config();
    cfg.compat_overrides.context_window = Some(128_000);
    let config = build_aionrs_config("/tmp/test-workspace", &cfg).unwrap();
    assert_eq!(config.compact.context_window, 128_000);
    assert_eq!(
        config.compact_context_window_source,
        CompactContextWindowSource::Explicit
    );
}

#[test]
fn build_aionrs_config_clamps_out_of_range_db_overrides() {
    let mut cfg = make_test_config();
    cfg.compat_overrides.context_window = Some(500); // below MIN_CONTEXT_WINDOW (1,000)
    let config = build_aionrs_config("/tmp/test-workspace", &cfg).unwrap();
    assert_eq!(config.compact.context_window, 1_000);
    assert_eq!(
        config.compact_context_window_source,
        CompactContextWindowSource::Explicit
    );

    let mut cfg_high = make_test_config();
    cfg_high.compat_overrides.context_window = Some(50_000_000); // above MAX_CONTEXT_WINDOW (10,000,000)
    let config_high = build_aionrs_config("/tmp/test-workspace", &cfg_high).unwrap();
    assert_eq!(config_high.compact.context_window, 10_000_000);
    assert_eq!(
        config_high.compact_context_window_source,
        CompactContextWindowSource::Explicit
    );
}

#[test]
fn build_aionrs_config_preserves_catalog_or_default_when_no_override() {
    let cfg = make_test_config(); // compat_overrides.context_window is None
    let config = build_aionrs_config("/tmp/test-workspace", &cfg).unwrap();
    // For claude-sonnet-4-20250514 with provider anthropic, upstream model catalog resolves 200,000
    assert_eq!(config.compact.context_window, 200_000);
    assert_eq!(
        config.compact_context_window_source,
        CompactContextWindowSource::ModelCatalog
    );
}

#[test]
fn build_aionrs_config_falls_back_to_default_for_unknown_model_without_override() {
    let mut cfg = make_test_config();
    cfg.model = "completely-unknown-custom-model-xyz".into();
    let config = build_aionrs_config("/tmp/test-workspace", &cfg).unwrap();
    assert_eq!(config.compact.context_window, 200_000);
    assert_eq!(
        config.compact_context_window_source,
        CompactContextWindowSource::Default
    );
}

#[test]
fn build_aionrs_config_resolves_prefix_stripped_heuristics_for_router_models() {
    // ag/gemini-3.8-flash-high -> 1,048,576
    let mut cfg_gemini = make_test_config();
    cfg_gemini.provider = "openai".into();
    cfg_gemini.model = "ag/gemini-3.8-flash-high".into();
    let config_gemini = build_aionrs_config("/tmp/test-workspace", &cfg_gemini).unwrap();
    assert_eq!(config_gemini.compact.context_window, 1_048_576);
    assert_eq!(
        config_gemini.compact_context_window_source,
        CompactContextWindowSource::ModelCatalog
    );

    // cx/gpt-5.6-sol -> 372,000
    let mut cfg_sol = make_test_config();
    cfg_sol.provider = "openai".into();
    cfg_sol.model = "cx/gpt-5.6-sol".into();
    let config_sol = build_aionrs_config("/tmp/test-workspace", &cfg_sol).unwrap();
    assert_eq!(config_sol.compact.context_window, 372_000);
    assert_eq!(
        config_sol.compact_context_window_source,
        CompactContextWindowSource::ModelCatalog
    );

    // cx/gpt-5.6-terra -> 272,000
    let mut cfg_terra = make_test_config();
    cfg_terra.provider = "openai".into();
    cfg_terra.model = "cx/gpt-5.6-terra".into();
    let config_terra = build_aionrs_config("/tmp/test-workspace", &cfg_terra).unwrap();
    assert_eq!(config_terra.compact.context_window, 272_000);
    assert_eq!(
        config_terra.compact_context_window_source,
        CompactContextWindowSource::ModelCatalog
    );

    // kr/claude-sonnet-5 -> 1,000,000
    let mut cfg_claude5 = make_test_config();
    cfg_claude5.provider = "openai".into();
    cfg_claude5.model = "kr/claude-sonnet-5".into();
    let config_claude5 = build_aionrs_config("/tmp/test-workspace", &cfg_claude5).unwrap();
    assert_eq!(config_claude5.compact.context_window, 1_000_000);
    assert_eq!(
        config_claude5.compact_context_window_source,
        CompactContextWindowSource::ModelCatalog
    );
}
