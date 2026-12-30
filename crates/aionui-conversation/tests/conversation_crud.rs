use std::sync::Arc;

use aionui_ai_agent::{AgentError, IWorkerTaskManager};
use aionui_api_types::{
    CreateConversationRequest, ListConversationsQuery, UpdateConversationRequest, WebSocketMessage,
};
use aionui_common::{AgentKillReason, AgentType, ConversationSource, ConversationStatus, TimestampMs};
use aionui_conversation::skill_resolver::SkillResolver;
use aionui_conversation::{ConversationError, ConversationService};
use aionui_db::{SqliteConversationRepository, init_database_memory};
use aionui_realtime::EventBroadcaster;
use serde_json::json;
use std::sync::Mutex;

// ── Test infrastructure ────────────────────────────────────────────

struct TestBroadcaster {
    events: Mutex<Vec<WebSocketMessage<serde_json::Value>>>,
}

impl TestBroadcaster {
    fn new() -> Self {
        Self {
            events: Mutex::new(vec![]),
        }
    }

    fn take_events(&self) -> Vec<WebSocketMessage<serde_json::Value>> {
        std::mem::take(&mut self.events.lock().unwrap())
    }
}

impl EventBroadcaster for TestBroadcaster {
    fn broadcast(&self, event: WebSocketMessage<serde_json::Value>) {
        self.events.lock().unwrap().push(event);
    }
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

/// A held agent turn: send succeeds and is observable, but no terminal event
/// arrives until the test explicitly cancels it. This is not a CLI emulator.
struct HeldSendAgent {
    id: String,
    events: tokio::sync::broadcast::Sender<aionui_ai_agent::protocol::events::AgentStreamEvent>,
    sent: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl aionui_ai_agent::agent_task::IAgentTask for HeldSendAgent {
    fn agent_type(&self) -> AgentType {
        AgentType::Acp
    }
    fn conversation_id(&self) -> &str {
        &self.id
    }
    fn workspace(&self) -> &str {
        "/tmp"
    }
    fn status(&self) -> Option<ConversationStatus> {
        Some(ConversationStatus::Finished)
    }
    fn last_activity_at(&self) -> TimestampMs {
        aionui_common::now_ms()
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<aionui_ai_agent::protocol::events::AgentStreamEvent> {
        self.events.subscribe()
    }
    async fn send_message(
        &self,
        _: aionui_ai_agent::types::SendMessageData,
    ) -> Result<(), aionui_ai_agent::protocol::send_error::AgentSendError> {
        self.sent.notify_one();
        Ok(())
    }
    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill(&self, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
}
impl aionui_ai_agent::agent_task::IMockAgent for HeldSendAgent {}

struct HeldSendManager(aionui_ai_agent::AgentInstance);

#[async_trait::async_trait]
impl IWorkerTaskManager for HeldSendManager {
    fn get_task(&self, _: &str) -> Option<aionui_ai_agent::AgentInstance> {
        Some(self.0.clone())
    }
    async fn get_or_build_task(
        &self,
        _: &str,
        _: aionui_ai_agent::types::BuildTaskOptions,
    ) -> Result<aionui_ai_agent::AgentInstance, AgentError> {
        Ok(self.0.clone())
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
        1
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        vec![]
    }
}

/// Suggestion-only tests must never enter agent construction or execution.
struct SuggestionExecutionTrap;

#[async_trait::async_trait]
impl IWorkerTaskManager for SuggestionExecutionTrap {
    fn get_task(&self, _: &str) -> Option<aionui_ai_agent::AgentInstance> {
        None
    }
    async fn get_or_build_task(
        &self,
        _: &str,
        _: aionui_ai_agent::types::BuildTaskOptions,
    ) -> Result<aionui_ai_agent::AgentInstance, AgentError> {
        panic!("suggestions must not build or execute an ACP agent")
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

struct EmptySkillResolver;

#[async_trait::async_trait]
impl SkillResolver for EmptySkillResolver {
    async fn auto_inject_names(&self) -> Vec<String> {
        Vec::new()
    }

    async fn resolve_skills(&self, _names: &[String]) -> Vec<aionui_extension::ResolvedAgentSkill> {
        Vec::new()
    }
}

async fn setup() -> (ConversationService, Arc<TestBroadcaster>, Arc<dyn IWorkerTaskManager>) {
    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let broadcaster = Arc::new(TestBroadcaster::new());
    let agent_metadata_repo: Arc<dyn aionui_db::IAgentMetadataRepository> =
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone()));
    let acp_session_repo: Arc<dyn aionui_db::IAcpSessionRepository> =
        Arc::new(aionui_db::SqliteAcpSessionRepository::new(db.pool().clone()));
    let task_mgr: Arc<dyn IWorkerTaskManager> = Arc::new(NoopTaskManager);
    let svc = ConversationService::new(
        std::env::temp_dir(),
        broadcaster.clone(),
        Arc::new(EmptySkillResolver),
        task_mgr.clone(),
        repo,
        agent_metadata_repo,
        acp_session_repo,
    );
    (svc, broadcaster, task_mgr)
}

const USER_ID: &str = "system_default_user";

fn ensure_test_workspace_path() -> String {
    let workspace = std::env::temp_dir().join("aionui-conversation-crud-test-project");
    std::fs::create_dir_all(&workspace).unwrap();
    workspace.to_string_lossy().to_string()
}

fn make_create_req() -> CreateConversationRequest {
    let workspace = ensure_test_workspace_path();
    serde_json::from_value(json!({
        "type": "acp",
        "extra": { "workspace": workspace }
    }))
    .unwrap()
}

#[tokio::test]
async fn suggestions_refresh_route_requires_valid_csrf_and_returns_typed_stale_conflict() {
    use axum::{
        Extension,
        body::Body,
        http::{Request, StatusCode},
        middleware,
    };
    use tower::ServiceExt;
    let (svc, _, task_manager) = setup().await;
    let conversation = svc.create(USER_ID, make_create_req()).await.unwrap();
    let app = aionui_conversation::conversation_routes(aionui_conversation::ConversationRouterState {
        service: svc,
        task_manager,
        active_leases: Arc::new(aionui_ai_agent::ActiveLeaseRegistry::new()),
    })
    .layer(Extension(aionui_auth::CurrentUser::local_default()))
    .layer(middleware::from_fn_with_state(
        Arc::new(aionui_auth::CookieConfig {
            secure: false,
            same_site: "Lax",
        }),
        aionui_auth::csrf_middleware,
    ));
    let uri = format!("/api/conversations/{}/suggestions/refresh", conversation.id);
    let body = json!({"epoch":"old","source_message_id":"m","source_revision":"r","generation":1}).to_string();
    let no_csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(&uri)
                .header("content-type", "application/json")
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);
    let stale = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("cookie", "aionui-csrf-token=valid")
                .header("x-csrf-token", "valid")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(stale.into_body(), 4096).await.unwrap();
    assert!(String::from_utf8(bytes.to_vec()).unwrap().contains("SUGGESTIONS_STALE"));
}

#[tokio::test]
async fn suggestions_skip_finished_success_tips_but_not_error_or_new_user_boundaries() {
    use aionui_db::IConversationRepository;
    for boundary in [
        "success",
        "error",
        "warning",
        "user",
        "tool",
        "hidden-success",
        "streaming-success",
    ] {
        let db = init_database_memory().await.unwrap();
        let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        let svc = ConversationService::new(
            std::env::temp_dir(),
            Arc::new(TestBroadcaster::new()),
            Arc::new(EmptySkillResolver),
            Arc::new(SuggestionExecutionTrap),
            repo.clone(),
            Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone())),
            Arc::new(aionui_db::SqliteAcpSessionRepository::new(db.pool().clone())),
        );
        let conv = svc.create(USER_ID, make_create_req()).await.unwrap();
        let answer = aionui_db::models::MessageRow {
            id: "answer-before-tip".into(),
            conversation_id: conv.id.clone(),
            msg_id: None,
            r#type: "text".into(),
            content: json!({"content":"Useful finished answer"}).to_string(),
            position: Some("left".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: 1,
            backend_turn_id: Some("turn-original".into()),
        };
        repo.insert_message(USER_ID, &answer).await.unwrap();
        let before = svc.read_suggestions(USER_ID, &conv.id).await.unwrap();
        let tip = aionui_db::models::MessageRow {
            id: "trailing-boundary".into(), conversation_id: conv.id.clone(), msg_id: None,
            r#type: if boundary == "user" { "text" } else if boundary == "tool" { "tool_call" } else { "tips" }.into(),
            content: json!({"content":"Cache full miss: TtlExpiry", "type": if boundary == "error" || boundary == "warning" { boundary } else { "success" }}).to_string(),
            position: Some(if boundary == "user" { "right" } else { "left" }.into()),
            status: Some(if boundary == "streaming-success" { "work" } else { "finish" }.into()),
            hidden: boundary == "hidden-success", created_at: 2, backend_turn_id: Some("turn-original".into()),
        };
        repo.insert_message(USER_ID, &tip).await.unwrap();
        let after = svc.read_suggestions(USER_ID, &conv.id).await.unwrap();
        assert_eq!(after.eligible, boundary == "success", "boundary: {boundary}");
        if boundary == "success" {
            assert_eq!(after.source_message_id, before.source_message_id);
            assert_eq!(after.generation, before.generation);
        }
    }
}

#[tokio::test]
async fn acp_suggestions_without_saved_model_fail_safely_without_agent_execution() {
    // Isolate this user's real process-wide Refresh budget from other tests.
    const USER_ID: &str = "acp-suggestion-test-owner";
    use aionui_api_types::{RefreshConversationSuggestionsRequest, SuggestionOutcome, SuggestionProvenance};
    use aionui_db::IConversationRepository;
    let db = init_database_memory().await.unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, created_at, updated_at) VALUES (?, ?, 'fixture', 1, 1)",
    )
    .bind(USER_ID)
    .bind(USER_ID)
    .execute(db.pool())
    .await
    .unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let broadcaster = Arc::new(TestBroadcaster::new());
    let svc = ConversationService::new(
        std::env::temp_dir(),
        broadcaster.clone(),
        Arc::new(EmptySkillResolver),
        Arc::new(SuggestionExecutionTrap),
        repo.clone(),
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone())),
        Arc::new(aionui_db::SqliteAcpSessionRepository::new(db.pool().clone())),
    );
    let conversation = svc.create(USER_ID, make_create_req()).await.unwrap();
    assert_eq!(conversation.r#type, AgentType::Acp);
    assert!(conversation.model.is_none());
    let row = aionui_db::models::MessageRow {
        id: "acp-finished-answer".into(),
        conversation_id: conversation.id.clone(),
        msg_id: None,
        r#type: "text".into(),
        content: json!({"content":"A finished ACP answer"}).to_string(),
        position: Some("left".into()),
        status: Some("finish".into()),
        hidden: false,
        created_at: 1,
        backend_turn_id: None,
    };
    repo.insert_message(USER_ID, &row).await.unwrap();
    let original = repo.get(USER_ID, &conversation.id).await.unwrap().unwrap();
    broadcaster.take_events();
    for _ in 0..2 {
        let current = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
        assert!(current.eligible);
        let result = svc
            .refresh_suggestions(
                USER_ID,
                &conversation.id,
                RefreshConversationSuggestionsRequest {
                    epoch: current.epoch,
                    source_message_id: current.source_message_id.unwrap(),
                    source_revision: current.source_revision.unwrap(),
                    generation: current.generation,
                },
            )
            .await
            .unwrap();
        assert_eq!(result.outcome, SuggestionOutcome::Failed);
        assert_eq!(result.provenance, SuggestionProvenance::Fallback);
        assert!(result.retry);
        assert!(!result.refreshing);
        assert!(result.choices.is_empty());
        assert!(svc.runtime_state().active_turn_id_for(&conversation.id).is_none());
        let after = repo.get(USER_ID, &conversation.id).await.unwrap().unwrap();
        assert_eq!(after.model, original.model);
        assert_eq!(after.extra, original.extra);
        assert_eq!(after.status, original.status);
        assert_eq!(after.updated_at, original.updated_at);
        assert_eq!(
            repo.list_all_messages(USER_ID, &conversation.id).await.unwrap(),
            vec![row.clone()]
        );
        let reopened = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
        assert_eq!(reopened.generation, result.generation);
        assert_eq!(reopened.outcome, SuggestionOutcome::Failed);
    }
    let events = broadcaster.take_events();
    assert_eq!(events.len(), 4);
    assert!(
        events
            .iter()
            .all(|event| event.name == "conversation.suggestion" && event.data["user_id"] == USER_ID)
    );
}

#[tokio::test]
async fn suggestions_read_is_owner_scoped_model_free_and_does_not_write_messages() {
    use aionui_api_types::{RefreshConversationSuggestionsRequest, SuggestionOutcome};
    use aionui_db::IConversationRepository;
    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let broadcaster = Arc::new(TestBroadcaster::new());
    let runtime = Arc::new(aionui_conversation::runtime_state::ConversationRuntimeStateService::default());
    let svc = ConversationService::new(
        std::env::temp_dir(),
        broadcaster.clone(),
        Arc::new(EmptySkillResolver),
        Arc::new(NoopTaskManager),
        repo.clone(),
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone())),
        Arc::new(aionui_db::SqliteAcpSessionRepository::new(db.pool().clone())),
    )
    .with_runtime_state(runtime.clone());
    let conversation = svc.create(USER_ID, make_create_req()).await.unwrap();
    assert!(!svc.read_suggestions(USER_ID, &conversation.id).await.unwrap().eligible);
    assert!(matches!(
        svc.read_suggestions("other-owner", &conversation.id).await,
        Err(ConversationError::NotFound { .. })
    ));
    let row = aionui_db::models::MessageRow {
        id: "suggestion-source".into(),
        conversation_id: conversation.id.clone(),
        msg_id: None,
        r#type: "text".into(),
        content: json!({"content":"A completed answer"}).to_string(),
        position: Some("left".into()),
        status: Some("finish".into()),
        hidden: false,
        created_at: aionui_common::now_ms(),
        backend_turn_id: None,
    };
    repo.insert_message(USER_ID, &row).await.unwrap();
    let first = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
    assert!(first.eligible);
    assert_eq!(first.outcome, SuggestionOutcome::Unsupported);
    let claim = runtime.try_claim_turn(&conversation.id, "new-turn").unwrap();
    for _ in 0..2 {
        let suppressed = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
        assert!(!suppressed.eligible);
        assert!(suppressed.choices.is_empty());
        assert_eq!(suppressed.generation, first.generation);
    }
    drop(claim);
    // A runtime claim alone temporarily suppresses suggestions. Without an
    // accepted send or changed source, reads must not destroy the cached token.
    let reopened = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
    assert!(reopened.eligible);
    assert!(!reopened.cache_miss);
    assert_eq!(reopened.epoch, first.epoch);
    assert_eq!(reopened.generation, first.generation);
    assert_eq!(reopened.source_message_id, first.source_message_id);
    assert_eq!(reopened.source_revision, first.source_revision);
    assert_eq!(reopened.choices, first.choices);
    assert_eq!(
        svc.read_suggestions(USER_ID, &conversation.id)
            .await
            .unwrap()
            .generation,
        reopened.generation
    );
    let request = RefreshConversationSuggestionsRequest {
        epoch: reopened.epoch,
        source_message_id: reopened.source_message_id.unwrap(),
        source_revision: reopened.source_revision.unwrap(),
        generation: reopened.generation,
    };
    assert!(matches!(
        svc.refresh_suggestions("other-owner", &conversation.id, request.clone())
            .await,
        Err(ConversationError::NotFound { .. })
    ));
    // ACP fixture has no configured HTTP model: technical failure, not intentional none.
    let failed = svc
        .refresh_suggestions(USER_ID, &conversation.id, request)
        .await
        .unwrap();
    assert_eq!(failed.outcome, SuggestionOutcome::Failed);
    assert!(failed.retry);
    assert_eq!(
        repo.list_all_messages(USER_ID, &conversation.id).await.unwrap(),
        vec![row]
    );
    let event = broadcaster
        .take_events()
        .into_iter()
        .find(|event| event.name == "conversation.suggestion")
        .unwrap();
    assert_eq!(event.data["user_id"], USER_ID);
    assert_eq!(event.data["conversation_id"], conversation.id);
    // Deliver the actual feature event through the real user-scoped WS manager.
    let manager = aionui_realtime::WebSocketManager::new();
    let (owner_tx, mut owner_rx) = tokio::sync::mpsc::channel(4);
    let (other_tx, mut other_rx) = tokio::sync::mpsc::channel(4);
    manager.add_client_for_user(USER_ID.into(), "owner-token".into(), owner_tx);
    manager.add_client_for_user("other-owner".into(), "other-token".into(), other_tx);
    manager.broadcast(event);
    assert!(owner_rx.try_recv().is_ok());
    assert!(matches!(
        other_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let task_manager: Arc<dyn IWorkerTaskManager> = Arc::new(NoopTaskManager);
    // Even a rejected new submission must invalidate the captured Refresh token.
    let send: aionui_api_types::SendMessageRequest = serde_json::from_value(json!({"content":"New turn"})).unwrap();
    let _ = svc.send_message(USER_ID, &conversation.id, send, &task_manager).await;
    let after_send = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
    assert_ne!(after_send.generation, failed.generation);
    svc.delete(USER_ID, &conversation.id).await.unwrap();
    assert!(matches!(
        svc.read_suggestions(USER_ID, &conversation.id).await,
        Err(ConversationError::NotFound { .. })
    ));
}

#[tokio::test]
async fn suggestions_inflight_http_cannot_publish_after_delete() {
    assert_suggestions_inflight_invalidation("delete").await;
}

#[tokio::test]
async fn suggestions_inflight_http_cannot_publish_after_send_attempt() {
    assert_suggestions_inflight_invalidation("send").await;
}

#[tokio::test]
async fn suggestions_inflight_http_cannot_publish_for_superseded_answer() {
    assert_suggestions_inflight_invalidation("answer").await;
}

#[tokio::test]
async fn suggestions_inflight_http_cannot_publish_after_user_row() {
    assert_suggestions_inflight_invalidation("user").await;
}

#[tokio::test]
async fn suggestions_inflight_http_cannot_publish_after_revert() {
    assert_suggestions_inflight_invalidation("revert").await;
}

#[tokio::test]
async fn suggestions_inflight_http_cannot_publish_after_accepted_agent_send() {
    assert_suggestions_inflight_invalidation("accepted-send").await;
}

#[tokio::test]
async fn suggestions_http_success_publishes_and_reopens_without_message_writes() {
    assert_suggestions_inflight_invalidation("ready").await;
}

#[tokio::test]
async fn suggestions_http_explicit_none_reopens_without_fallback_or_message_writes() {
    assert_suggestions_inflight_invalidation("none").await;
}

async fn assert_suggestions_inflight_invalidation(change: &str) {
    use aionui_api_types::RefreshConversationSuggestionsRequest;
    use aionui_db::{ConversationRowUpdate, CreateProviderParams, IConversationRepository, IProviderRepository};
    use axum::{Json, Router, routing::post};
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let entered_handler = entered.clone();
    let release_handler = release.clone();
    let response_text = if change == "none" { "[]" } else { "[\"Late choice\"]" };
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let entered = entered_handler.clone();
            let release = release_handler.clone();
            async move {
                entered.notify_one();
                release.notified().await;
                Json(json!({"choices":[{"finish_reason":"stop","message":{"content":response_text}}]}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let provider_repo = Arc::new(aionui_db::SqliteProviderRepository::new(db.pool().clone()));
    let key = [9u8; 32];
    let encrypted = aionui_common::encrypt_string("fixture-key", &key).unwrap();
    provider_repo
        .create(CreateProviderParams {
            id: Some("p"),
            user_id: USER_ID,
            platform: "openai",
            name: "fixture",
            base_url: &base,
            api_key_encrypted: &encrypted,
            models: "[\"m\"]",
            enabled: true,
            capabilities: "[]",
            context_limit: None,
            model_protocols: None,
            model_enabled: None,
            model_health: None,
            model_settings: "{}",
            bedrock_config: None,
            is_full_url: false,
        })
        .await
        .unwrap();
    let broadcaster = Arc::new(TestBroadcaster::new());
    let svc = ConversationService::new(
        std::env::temp_dir(),
        broadcaster.clone(),
        Arc::new(EmptySkillResolver),
        Arc::new(NoopTaskManager),
        repo.clone(),
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone())),
        Arc::new(aionui_db::SqliteAcpSessionRepository::new(db.pool().clone())),
    )
    .with_suggestion_encryption_key(key);
    svc.with_provider_repo(provider_repo);
    // HTTP suggestion regressions exercise native Aion, not an ACP backend.
    let create = serde_json::from_value(json!({
        "type":"aionrs",
        "extra":{"workspace":ensure_test_workspace_path(),"backend":"aionrs"}
    }))
    .unwrap();
    let conversation = svc.create(USER_ID, create).await.unwrap();
    repo.update(
        USER_ID,
        &conversation.id,
        &ConversationRowUpdate {
            model: Some(Some(json!({"provider_id":"p","model":"m"}).to_string())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    repo.insert_message(
        USER_ID,
        &aionui_db::models::MessageRow {
            id: "race-answer".into(),
            conversation_id: conversation.id.clone(),
            msg_id: None,
            r#type: "text".into(),
            content: json!({"content":"Original answer"}).to_string(),
            position: Some("left".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: 1,
            backend_turn_id: None,
        },
    )
    .await
    .unwrap();
    let current = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
    let request = RefreshConversationSuggestionsRequest {
        epoch: current.epoch,
        source_message_id: current.source_message_id.unwrap(),
        source_revision: current.source_revision.unwrap(),
        generation: current.generation,
    };
    let worker = svc.clone();
    let id = conversation.id.clone();
    let pending = tokio::spawn(async move { worker.refresh_suggestions(USER_ID, &id, request).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    match change {
        "ready" | "none" => {}
        "delete" => svc.delete(USER_ID, &conversation.id).await.unwrap(),
        "revert" => {
            let result = svc
                .revert(
                    USER_ID,
                    &conversation.id,
                    aionui_api_types::RevertConversationRequest {
                        message_id: "race-answer".into(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(result.truncated_count, 1);
            assert!(
                repo.list_all_messages(USER_ID, &conversation.id)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        "accepted-send" => {
            let sent = Arc::new(tokio::sync::Notify::new());
            let agent = Arc::new(HeldSendAgent {
                id: conversation.id.clone(),
                events: tokio::sync::broadcast::channel(32).0,
                sent: sent.clone(),
            });
            let manager: Arc<dyn IWorkerTaskManager> =
                Arc::new(HeldSendManager(aionui_ai_agent::AgentInstance::Mock(agent)));
            let request = serde_json::from_value(json!({"content":"Accepted turn"})).unwrap();
            let accepted = svc
                .send_message(USER_ID, &conversation.id, request, &manager)
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), sent.notified())
                .await
                .unwrap();
            assert!(!accepted.msg_id.is_empty());
            assert!(!accepted.turn_id.is_empty());
            let messages = repo.list_all_messages(USER_ID, &conversation.id).await.unwrap();
            assert!(
                messages
                    .iter()
                    .any(|row| row.position.as_deref() == Some("right") && row.content.contains("Accepted turn"))
            );
            assert!(svc.runtime_state().active_turn_id_for(&conversation.id).is_some());
        }
        "send" => {
            let manager: Arc<dyn IWorkerTaskManager> = Arc::new(NoopTaskManager);
            let request = serde_json::from_value(json!({"content":"New turn"})).unwrap();
            // This fixture cannot start an agent. Even an attempted submission must
            // invalidate work already in flight without depending on source changes.
            let _ = svc.send_message(USER_ID, &conversation.id, request, &manager).await;
        }
        "answer" | "user" => {
            repo.insert_message(
                USER_ID,
                &aionui_db::models::MessageRow {
                    id: "new-source".into(),
                    conversation_id: conversation.id.clone(),
                    msg_id: None,
                    r#type: "text".into(),
                    content: json!({"content":"Newer text"}).to_string(),
                    position: Some(if change == "answer" { "left" } else { "right" }.into()),
                    status: Some("finish".into()),
                    hidden: false,
                    created_at: 2,
                    backend_turn_id: None,
                },
            )
            .await
            .unwrap();
        }
        _ => unreachable!(),
    }
    release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap();
    if change == "ready" || change == "none" {
        use aionui_api_types::{SuggestionOutcome, SuggestionProvenance};
        let published = result.unwrap();
        assert_eq!(
            published.outcome,
            if change == "ready" {
                SuggestionOutcome::Ready
            } else {
                SuggestionOutcome::None
            }
        );
        assert_eq!(published.provenance, SuggestionProvenance::Model);
        assert!(!published.refreshing);
        assert!(!published.retry);
        assert_eq!(
            published.choices,
            if change == "ready" {
                vec!["Late choice".to_owned()]
            } else {
                vec![]
            }
        );
        let reopened = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
        assert_eq!(reopened.generation, published.generation);
        assert_eq!(reopened.outcome, published.outcome);
        assert_eq!(reopened.choices, published.choices);
        let messages = repo.list_all_messages(USER_ID, &conversation.id).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "race-answer");
        let events = broadcaster.take_events();
        let suggestions: Vec<_> = events
            .iter()
            .filter(|event| event.name == "conversation.suggestion")
            .collect();
        assert_eq!(suggestions.len(), 2);
        assert_eq!(suggestions[0].data["refreshing"], true);
        assert_eq!(suggestions[1].data["user_id"], USER_ID);
        assert_eq!(suggestions[1].data["generation"], published.generation);
        server.abort();
        return;
    }
    if change == "delete" {
        assert!(matches!(result, Err(ConversationError::NotFound { .. })));
    } else {
        assert!(matches!(result, Err(ConversationError::Busy { ref reason }) if reason == "SUGGESTIONS_STALE"));
        let latest = svc.read_suggestions(USER_ID, &conversation.id).await.unwrap();
        assert!(!latest.refreshing);
        assert!(latest.choices.is_empty());
        if change == "answer" {
            assert_eq!(latest.source_message_id.as_deref(), Some("new-source"));
        } else if change == "user" {
            assert!(!latest.eligible);
        }
    }
    assert!(
        !broadcaster
            .take_events()
            .iter()
            .any(|event| event.name == "conversation.suggestion" && event.data["refreshing"] != true)
    );
    server.abort();
}

// ── T1: Create conversation ────────────────────────────────────────

#[tokio::test]
async fn t1_1_create_with_defaults() {
    let (svc, broadcaster, _task_mgr) = setup().await;
    let workspace = ensure_test_workspace_path();

    let resp = svc.create(USER_ID, make_create_req()).await.unwrap();

    assert!(!resp.id.is_empty());
    assert_eq!(resp.r#type, AgentType::Acp);
    assert_eq!(resp.status, ConversationStatus::Pending);
    assert_eq!(resp.source, Some(ConversationSource::Aionui));
    assert!(!resp.pinned);
    assert!(resp.pinned_at.is_none());
    assert_eq!(resp.extra["workspace"], workspace);
    assert!(resp.created_at > 0);
    assert_eq!(resp.created_at, resp.modified_at);

    // Non-aionrs: top-level model is None.
    assert!(resp.model.is_none(), "ACP response should not carry top-level model");

    // WebSocket event
    let events = broadcaster.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].name, "conversation.listChanged");
    assert_eq!(events[0].data["action"], "created");
    assert_eq!(events[0].data["conversation_id"], resp.id);
    assert_eq!(events[0].data["source"], "aionui");
}

#[tokio::test]
async fn t1_2_create_each_agent_type() {
    let (svc, _, _task_mgr) = setup().await;

    let types = vec![("acp", AgentType::Acp), ("aionrs", AgentType::Aionrs)];

    for (type_str, expected_type) in types {
        let body = if type_str == "aionrs" {
            json!({
                "type": type_str,
                "model": { "provider_id": "p1", "model": "m1" },
                "extra": {}
            })
        } else {
            json!({
                "type": type_str,
                "extra": {}
            })
        };
        let req: CreateConversationRequest = serde_json::from_value(body).unwrap();
        let resp = svc.create(USER_ID, req).await.unwrap();
        assert_eq!(resp.r#type, expected_type, "Type mismatch for {type_str}");
        if type_str == "aionrs" {
            assert!(resp.model.is_some(), "aionrs should keep top-level model");
        } else {
            assert!(resp.model.is_none(), "{type_str} should have no top-level model");
        }
    }

    for type_str in ["openclaw-gateway", "nanobot", "remote", "gemini"] {
        let req: CreateConversationRequest = serde_json::from_value(json!({
            "type": type_str,
            "extra": {}
        }))
        .unwrap();
        let err = svc.create(USER_ID, req).await.unwrap_err();
        match err {
            ConversationError::BadRequest { reason } => {
                assert!(
                    reason.contains("no longer supported"),
                    "unexpected error for {type_str}: {reason}"
                );
            }
            other => panic!("expected BadRequest for {type_str}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn t1_3_create_with_optional_fields() {
    let (svc, _, _task_mgr) = setup().await;
    let workspace = ensure_test_workspace_path();

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "name": "Custom Name",
        "source": "telegram",
        "channel_chat_id": "user:123",
        "extra": { "workspace": workspace }
    }))
    .unwrap();
    let resp = svc.create(USER_ID, req).await.unwrap();

    assert_eq!(resp.name, "Custom Name");
    assert_eq!(resp.source, Some(ConversationSource::Telegram));
    assert_eq!(resp.channel_chat_id.as_deref(), Some("user:123"));
}

#[tokio::test]
async fn create_ignores_extra_user_id() {
    let (svc, _, _task_mgr) = setup().await;
    let workspace = ensure_test_workspace_path();

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "extra": { "workspace": workspace, "user_id": "forged-other-user" }
    }))
    .unwrap();
    let resp = svc.create(USER_ID, req).await.unwrap();

    assert!(
        !resp.extra.as_object().unwrap().contains_key("user_id"),
        "create must not persist client-supplied extra.user_id; got {:?}",
        resp.extra
    );
}

// ── T2: List conversations ─────────────────────────────────────────

#[tokio::test]
async fn t2_1_list_empty() {
    let (svc, _, _task_mgr) = setup().await;
    let result = svc.list(USER_ID, ListConversationsQuery::default()).await.unwrap();
    assert!(result.items.is_empty());
    assert_eq!(result.total, 0);
    assert!(!result.has_more);
}

#[tokio::test]
async fn t2_2_list_basic() {
    let (svc, _, _task_mgr) = setup().await;
    for _ in 0..3 {
        svc.create(USER_ID, make_create_req()).await.unwrap();
    }

    let result = svc.list(USER_ID, ListConversationsQuery::default()).await.unwrap();
    assert_eq!(result.items.len(), 3);
    assert_eq!(result.total, 3);
}

#[tokio::test]
async fn t2_3_cursor_pagination() {
    let (svc, _, _task_mgr) = setup().await;
    for _ in 0..5 {
        svc.create(USER_ID, make_create_req()).await.unwrap();
    }

    // First page: limit=2
    let query = ListConversationsQuery {
        limit: Some(2),
        ..Default::default()
    };
    let page1 = svc.list(USER_ID, query).await.unwrap();
    assert_eq!(page1.items.len(), 2);
    assert!(page1.has_more);
    assert_eq!(page1.total, 5);

    // Second page: cursor = last ID from page 1
    let cursor = page1.items.last().unwrap().id.clone();
    let query2 = ListConversationsQuery {
        cursor: Some(cursor),
        limit: Some(2),
        ..Default::default()
    };
    let page2 = svc.list(USER_ID, query2).await.unwrap();
    assert_eq!(page2.items.len(), 2);
    assert!(page2.has_more);

    // Third page
    let cursor2 = page2.items.last().unwrap().id.clone();
    let query3 = ListConversationsQuery {
        cursor: Some(cursor2),
        limit: Some(2),
        ..Default::default()
    };
    let page3 = svc.list(USER_ID, query3).await.unwrap();
    assert_eq!(page3.items.len(), 1);
    assert!(!page3.has_more);

    // No overlap between pages
    let all_ids: Vec<String> = page1
        .items
        .iter()
        .chain(page2.items.iter())
        .chain(page3.items.iter())
        .map(|c| c.id.clone())
        .collect();
    let unique: std::collections::HashSet<&String> = all_ids.iter().collect();
    assert_eq!(all_ids.len(), unique.len());
}

#[tokio::test]
async fn t2_4_source_filter() {
    let (svc, _, _task_mgr) = setup().await;

    // 2 aionui + 1 telegram
    svc.create(USER_ID, make_create_req()).await.unwrap();
    svc.create(USER_ID, make_create_req()).await.unwrap();

    let telegram_req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "source": "telegram",
        "extra": {}
    }))
    .unwrap();
    svc.create(USER_ID, telegram_req).await.unwrap();

    let query = ListConversationsQuery {
        source: Some("telegram".into()),
        ..Default::default()
    };
    let result = svc.list(USER_ID, query).await.unwrap();
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].source, Some(ConversationSource::Telegram));
}

#[tokio::test]
async fn t2_5_pinned_filter() {
    let (svc, _, task_mgr) = setup().await;

    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();
    svc.create(USER_ID, make_create_req()).await.unwrap();

    // Pin one
    let pin_req: UpdateConversationRequest = serde_json::from_value(json!({ "pinned": true })).unwrap();
    svc.update(USER_ID, &conv.id, pin_req, &task_mgr).await.unwrap();

    let query = ListConversationsQuery {
        pinned: Some(true),
        ..Default::default()
    };
    let result = svc.list(USER_ID, query).await.unwrap();
    assert_eq!(result.items.len(), 1);
    assert!(result.items[0].pinned);
}

// ── T3: Get single conversation ────────────────────────────────────

#[tokio::test]
async fn t3_1_get_existing() {
    let (svc, _, _task_mgr) = setup().await;
    let created = svc.create(USER_ID, make_create_req()).await.unwrap();

    let fetched = svc.get(USER_ID, &created.id).await.unwrap();
    assert_eq!(fetched.id, created.id);
    assert_eq!(fetched.r#type, created.r#type);
    assert_eq!(fetched.name, created.name);
    assert_eq!(fetched.status, created.status);
}

#[tokio::test]
async fn t3_2_get_not_found() {
    let (svc, _, _task_mgr) = setup().await;
    let err = svc.get(USER_ID, "non-existent-uuid").await.unwrap_err();
    assert!(matches!(err, ConversationError::NotFound { .. }));
}

// ── T4: Update conversation ────────────────────────────────────────

#[tokio::test]
async fn t4_1_update_name() {
    let (svc, broadcaster, task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();
    broadcaster.take_events();

    let req: UpdateConversationRequest = serde_json::from_value(json!({ "name": "New Name" })).unwrap();
    let updated = svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap();

    assert_eq!(updated.name, "New Name");
    assert!(updated.modified_at >= conv.modified_at);

    let events = broadcaster.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data["action"], "updated");
}

#[tokio::test]
async fn t4_2_pin_conversation() {
    let (svc, _, task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();

    let req: UpdateConversationRequest = serde_json::from_value(json!({ "pinned": true })).unwrap();
    let updated = svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap();

    assert!(updated.pinned);
    assert!(updated.pinned_at.is_some());
}

#[tokio::test]
async fn t4_3_unpin_clears_pinned_at() {
    let (svc, _, task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();

    // Pin
    let pin: UpdateConversationRequest = serde_json::from_value(json!({ "pinned": true })).unwrap();
    let pinned = svc.update(USER_ID, &conv.id, pin, &task_mgr).await.unwrap();
    assert!(pinned.pinned_at.is_some());

    // Unpin
    let unpin: UpdateConversationRequest = serde_json::from_value(json!({ "pinned": false })).unwrap();
    let unpinned = svc.update(USER_ID, &conv.id, unpin, &task_mgr).await.unwrap();
    assert!(!unpinned.pinned);
    assert!(unpinned.pinned_at.is_none());
}

#[tokio::test]
async fn t4_4_extra_merge_preserves_existing_keys() {
    let (svc, _, task_mgr) = setup().await;
    let dir = std::env::temp_dir().join("aionui-conversation-crud-extra-merge");
    let old_workspace = dir.join("old-workspace");
    let new_workspace = dir.join("new-workspace");
    std::fs::create_dir_all(&old_workspace).unwrap();
    std::fs::create_dir_all(&new_workspace).unwrap();

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "extra": { "workspace": old_workspace.to_string_lossy(), "contextFileName": "ctx.md" }
    }))
    .unwrap();
    let conv = svc.create(USER_ID, req).await.unwrap();

    // Update only workspace
    let update_req: UpdateConversationRequest =
        serde_json::from_value(json!({ "extra": { "workspace": new_workspace.to_string_lossy() } })).unwrap();
    let updated = svc.update(USER_ID, &conv.id, update_req, &task_mgr).await.unwrap();

    assert_eq!(updated.extra["workspace"], new_workspace.to_string_lossy().to_string());
    assert_eq!(updated.extra["contextFileName"], "ctx.md");
}

#[tokio::test]
async fn update_ignores_extra_user_id() {
    let (svc, _, task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();

    let req: UpdateConversationRequest = serde_json::from_value(json!({
        "extra": { "user_id": "forged-other-user", "display_density": "compact" }
    }))
    .unwrap();
    let updated = svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap();

    assert!(
        !updated.extra.as_object().unwrap().contains_key("user_id"),
        "update must not persist client-supplied extra.user_id; got {:?}",
        updated.extra
    );
    assert_eq!(updated.extra["display_density"], "compact");
}

#[tokio::test]
async fn t4_5_update_model() {
    let (svc, _, task_mgr) = setup().await;

    // Top-level model updates are only valid on aionrs conversations
    // (Task 8 enforces the aionrs-only rule in update).
    let create_req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "aionrs",
        "model": { "provider_id": "p1", "model": "m1" },
        "extra": {}
    }))
    .unwrap();
    let conv = svc.create(USER_ID, create_req).await.unwrap();

    let req: UpdateConversationRequest = serde_json::from_value(json!({
        "model": { "provider_id": "p2", "model": "new-model" }
    }))
    .unwrap();
    let updated = svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap();

    let model = updated.model.unwrap();
    assert_eq!(model.provider_id, "p2");
    assert_eq!(model.model, "new-model");
}

#[tokio::test]
async fn t4_6_update_not_found() {
    let (svc, _, task_mgr) = setup().await;
    let req: UpdateConversationRequest = serde_json::from_value(json!({ "name": "x" })).unwrap();
    let err = svc.update(USER_ID, "non-existent", req, &task_mgr).await.unwrap_err();
    assert!(matches!(err, ConversationError::NotFound { .. }));
}

// ── T5: Delete conversation ────────────────────────────────────────

#[tokio::test]
async fn t5_1_delete_conversation() {
    let (svc, broadcaster, _task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();
    broadcaster.take_events();

    svc.delete(USER_ID, &conv.id).await.unwrap();

    // Verify gone
    let err = svc.get(USER_ID, &conv.id).await.unwrap_err();
    assert!(matches!(err, ConversationError::NotFound { .. }));

    // Verify broadcast
    let events = broadcaster.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data["action"], "deleted");
    assert_eq!(events[0].data["conversation_id"], conv.id);
}

#[tokio::test]
async fn t5_2_delete_then_get_returns_404() {
    let (svc, _, _task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();

    svc.delete(USER_ID, &conv.id).await.unwrap();
    let err = svc.get(USER_ID, &conv.id).await.unwrap_err();
    assert!(matches!(err, ConversationError::NotFound { .. }));
}

#[tokio::test]
async fn t5_3_delete_not_found() {
    let (svc, _, _task_mgr) = setup().await;
    let err = svc.delete(USER_ID, "non-existent").await.unwrap_err();
    assert!(matches!(err, ConversationError::NotFound { .. }));
}

// ── T11: WebSocket event verification ──────────────────────────────

#[tokio::test]
async fn t11_1_create_broadcasts_created() {
    let (svc, broadcaster, _task_mgr) = setup().await;
    let resp = svc.create(USER_ID, make_create_req()).await.unwrap();

    let events = broadcaster.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].name, "conversation.listChanged");
    assert_eq!(events[0].data["action"], "created");
    assert_eq!(events[0].data["conversation_id"], resp.id);
}

#[tokio::test]
async fn t11_2_update_broadcasts_updated() {
    let (svc, broadcaster, task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();
    broadcaster.take_events();

    let req: UpdateConversationRequest = serde_json::from_value(json!({ "name": "x" })).unwrap();
    svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap();

    let events = broadcaster.take_events();
    assert_eq!(events[0].data["action"], "updated");
}

#[tokio::test]
async fn t11_3_delete_broadcasts_deleted() {
    let (svc, broadcaster, _task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();
    broadcaster.take_events();

    svc.delete(USER_ID, &conv.id).await.unwrap();

    let events = broadcaster.take_events();
    assert_eq!(events[0].data["action"], "deleted");
}

// ── T12: Boundary scenarios ────────────────────────────────────────

#[tokio::test]
async fn t12_1_long_name() {
    let (svc, _, _task_mgr) = setup().await;
    let long_name = "x".repeat(1000);

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "name": long_name,
        "extra": {}
    }))
    .unwrap();
    let resp = svc.create(USER_ID, req).await.unwrap();
    assert_eq!(resp.name.len(), 1000);
}

#[tokio::test]
async fn t12_2_large_extra_json() {
    let (svc, _, _task_mgr) = setup().await;
    let workspace = ensure_test_workspace_path();

    let large_extra = json!({
        "workspace": workspace,
        "nested": {
            "deep": {
                "array": [1, 2, 3, 4, 5],
                "object": { "key": "value" }
            }
        },
        "list": (0..100).collect::<Vec<_>>()
    });

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "extra": large_extra
    }))
    .unwrap();
    let resp = svc.create(USER_ID, req).await.unwrap();

    assert_eq!(resp.extra["workspace"], workspace);
    assert_eq!(resp.extra["nested"]["deep"]["array"][2], 3);
}

#[tokio::test]
async fn t12_3_concurrent_creates() {
    let (svc, _, _task_mgr) = setup().await;

    let mut handles = vec![];
    for _ in 0..10 {
        let svc = svc.clone();
        handles.push(tokio::spawn(async move {
            svc.create(USER_ID, make_create_req()).await.unwrap()
        }));
    }

    let mut ids = vec![];
    for handle in handles {
        let resp = handle.await.unwrap();
        ids.push(resp.id);
    }

    // All IDs unique
    let unique: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(ids.len(), unique.len());
}

// ── Full lifecycle ─────────────────────────────────────────────────

#[tokio::test]
async fn full_lifecycle_create_get_update_delete() {
    let (svc, broadcaster, task_mgr) = setup().await;
    let updated_workspace = std::env::temp_dir().join("aionui-conversation-crud-updated-workspace");
    std::fs::create_dir_all(&updated_workspace).unwrap();

    // Create
    let created = svc.create(USER_ID, make_create_req()).await.unwrap();
    assert_eq!(created.status, ConversationStatus::Pending);

    // Get
    let fetched = svc.get(USER_ID, &created.id).await.unwrap();
    assert_eq!(fetched.id, created.id);

    // Update
    let update_req: UpdateConversationRequest = serde_json::from_value(json!({
        "name": "Updated",
        "pinned": true,
        "extra": { "workspace": updated_workspace.to_string_lossy() }
    }))
    .unwrap();
    let updated = svc.update(USER_ID, &created.id, update_req, &task_mgr).await.unwrap();
    assert_eq!(updated.name, "Updated");
    assert!(updated.pinned);
    assert_eq!(
        updated.extra["workspace"],
        updated_workspace.to_string_lossy().to_string()
    );

    // Delete
    svc.delete(USER_ID, &created.id).await.unwrap();
    assert!(svc.get(USER_ID, &created.id).await.is_err());

    // Verify all events: created + updated + deleted
    let events = broadcaster.take_events();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].data["action"], "created");
    assert_eq!(events[1].data["action"], "updated");
    assert_eq!(events[2].data["action"], "deleted");
}

// ── Type-aware model rules ─────────────────────────────────────────

#[tokio::test]
async fn create_rejects_top_level_model_for_acp() {
    let (svc, _, _task_mgr) = setup().await;

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "model": { "provider_id": "p1", "model": "claude-sonnet-4-20250514" },
        "extra": {}
    }))
    .unwrap();

    let err = svc.create(USER_ID, req).await.unwrap_err();
    match err {
        ConversationError::BadRequest { reason: msg } => {
            assert!(msg.contains("model"), "error message should mention model: {msg}");
            assert!(msg.contains("extra"), "error message should mention extra: {msg}");
        }
        other => panic!("expected BadRequest, got {other:?}"),
    }
}

#[tokio::test]
async fn create_rejects_deprecated_remote_runtime() {
    let (svc, _, _task_mgr) = setup().await;

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "remote",
        "model": { "provider_id": "p1", "model": "m1" },
        "extra": {}
    }))
    .unwrap();

    let err = svc.create(USER_ID, req).await.unwrap_err();
    match err {
        ConversationError::BadRequest { reason } => {
            assert!(reason.contains("no longer supported"), "unexpected error: {reason}");
        }
        other => panic!("expected BadRequest, got {other:?}"),
    }
}

#[tokio::test]
async fn create_accepts_top_level_model_for_aionrs() {
    let (svc, _, _task_mgr) = setup().await;

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "aionrs",
        "model": { "provider_id": "p1", "model": "gpt-4o" },
        "extra": {}
    }))
    .unwrap();

    let resp = svc.create(USER_ID, req).await.unwrap();
    assert_eq!(resp.r#type, AgentType::Aionrs);
    let model = resp.model.expect("aionrs response should carry top-level model");
    assert_eq!(model.provider_id, "p1");
    assert_eq!(model.model, "gpt-4o");
}

#[tokio::test]
async fn create_aionrs_strips_extra_model_field() {
    let (svc, _, _task_mgr) = setup().await;
    let workspace = ensure_test_workspace_path();

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "aionrs",
        "model": { "provider_id": "p1", "model": "gpt-4o" },
        "extra": {
            "workspace": workspace,
            "model": "bogus-from-legacy-client"
        }
    }))
    .unwrap();

    let resp = svc.create(USER_ID, req).await.unwrap();
    assert!(
        !resp.extra.as_object().unwrap().contains_key("model"),
        "aionrs create must strip extra.model to avoid dual source of truth; got {:?}",
        resp.extra
    );
    // Top-level model is still present and wins.
    assert_eq!(resp.model.unwrap().model, "gpt-4o");
}

#[tokio::test]
async fn update_rejects_top_level_model_for_acp() {
    let (svc, _, task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();

    let req: UpdateConversationRequest = serde_json::from_value(json!({
        "model": { "provider_id": "p1", "model": "claude-sonnet-4-20250514" }
    }))
    .unwrap();

    let err = svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap_err();
    assert!(
        matches!(err, ConversationError::BadRequest { .. }),
        "expected BadRequest, got {err:?}"
    );
}

#[tokio::test]
async fn update_accepts_top_level_model_for_aionrs() {
    let (svc, _, task_mgr) = setup().await;

    let create_req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "aionrs",
        "model": { "provider_id": "p1", "model": "gpt-4o" },
        "extra": {}
    }))
    .unwrap();
    let conv = svc.create(USER_ID, create_req).await.unwrap();

    let req: UpdateConversationRequest = serde_json::from_value(json!({
        "model": { "provider_id": "p1", "model": "gpt-4o-mini" }
    }))
    .unwrap();
    let updated = svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap();
    assert_eq!(updated.model.unwrap().model, "gpt-4o-mini");
}

#[tokio::test]
async fn complete_turn_skips_status_update_when_conversation_is_deleting() {
    let (svc, _, _task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();

    svc.runtime_state().mark_deleting(&conv.id);
    svc.complete_turn(USER_ID, &conv.id, "turn-1").await;

    let row = svc.conversation_repo().get(USER_ID, &conv.id).await.unwrap().unwrap();
    assert_eq!(row.status.as_deref(), Some("pending"));
}

#[tokio::test]
async fn update_rejects_acp_runtime_current_extra_fields() {
    let (svc, _, task_mgr) = setup().await;
    let conv = svc.create(USER_ID, make_create_req()).await.unwrap();

    let req: UpdateConversationRequest = serde_json::from_value(json!({
        "extra": {
            "current_model_id": "claude-opus-4",
            "current_mode_id": "bypassPermissions"
        }
    }))
    .unwrap();

    let err = svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap_err();
    assert!(
        matches!(err, ConversationError::BadRequest { .. }),
        "expected BadRequest, got {err:?}"
    );
}

#[tokio::test]
async fn update_aionrs_strips_extra_model_from_patch() {
    let (svc, _, task_mgr) = setup().await;

    let create_req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "aionrs",
        "model": { "provider_id": "p1", "model": "gpt-4o" },
        "extra": {}
    }))
    .unwrap();
    let conv = svc.create(USER_ID, create_req).await.unwrap();

    // Client mistakenly sends extra.model on an aionrs PATCH. It should be
    // silently stripped from the merged extra, not persisted.
    let req: UpdateConversationRequest = serde_json::from_value(json!({
        "extra": { "model": "legacy-value", "last_token_usage": { "total_tokens": 42 } }
    }))
    .unwrap();
    let updated = svc.update(USER_ID, &conv.id, req, &task_mgr).await.unwrap();

    assert!(
        !updated.extra.as_object().unwrap().contains_key("model"),
        "aionrs PATCH must strip extra.model; got {:?}",
        updated.extra
    );
    // Other extra keys from the patch are merged as usual.
    assert_eq!(updated.extra["last_token_usage"]["total_tokens"], 42);
    // Top-level model unchanged by the extra-only patch.
    assert_eq!(updated.model.unwrap().model, "gpt-4o");
}

#[tokio::test]
async fn create_acp_seeds_acp_session_runtime_from_extra() {
    use aionui_db::{SqliteAcpSessionRepository, init_database_memory};

    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(aionui_db::SqliteConversationRepository::new(db.pool().clone()));
    let broadcaster = Arc::new(TestBroadcaster::new());
    let agent_metadata_repo: Arc<dyn aionui_db::IAgentMetadataRepository> =
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone()));
    let acp_session_repo: Arc<dyn aionui_db::IAcpSessionRepository> =
        Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
    let task_mgr: Arc<dyn IWorkerTaskManager> = Arc::new(NoopTaskManager);
    let svc = aionui_conversation::ConversationService::new(
        std::env::temp_dir(),
        broadcaster.clone(),
        Arc::new(EmptySkillResolver),
        task_mgr,
        repo,
        agent_metadata_repo,
        acp_session_repo.clone(),
    );

    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "extra": {
            "backend": "claude",
            "current_mode_id": "bypassPermissions",
            "current_model_id": "claude-opus-4"
        }
    }))
    .unwrap();
    let conv = svc.create(USER_ID, req).await.unwrap();

    let runtime = acp_session_repo
        .load_runtime_state_for_user(USER_ID, &conv.id)
        .await
        .unwrap()
        .expect("acp_session runtime state should exist after create");
    assert_eq!(
        runtime.current_mode_id.as_deref(),
        Some("bypassPermissions"),
        "extra.current_mode_id must be seeded into acp_session on create"
    );
    assert_eq!(
        runtime.current_model_id.as_deref(),
        Some("claude-opus-4"),
        "extra.current_model_id must be seeded into acp_session on create"
    );
}

#[tokio::test]
async fn create_acp_skips_seed_when_extra_has_empty_runtime_fields() {
    use aionui_db::{SqliteAcpSessionRepository, init_database_memory};

    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(aionui_db::SqliteConversationRepository::new(db.pool().clone()));
    let broadcaster = Arc::new(TestBroadcaster::new());
    let agent_metadata_repo: Arc<dyn aionui_db::IAgentMetadataRepository> =
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone()));
    let acp_session_repo: Arc<dyn aionui_db::IAcpSessionRepository> =
        Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
    let task_mgr: Arc<dyn IWorkerTaskManager> = Arc::new(NoopTaskManager);
    let svc = aionui_conversation::ConversationService::new(
        std::env::temp_dir(),
        broadcaster.clone(),
        Arc::new(EmptySkillResolver),
        task_mgr,
        repo,
        agent_metadata_repo,
        acp_session_repo.clone(),
    );

    // Both fields present but empty — treated as absent, no save_runtime_state call.
    let req: CreateConversationRequest = serde_json::from_value(json!({
        "type": "acp",
        "extra": { "backend": "claude", "current_mode_id": "", "current_model_id": "" }
    }))
    .unwrap();
    let conv = svc.create(USER_ID, req).await.unwrap();

    let runtime = acp_session_repo
        .load_runtime_state_for_user(USER_ID, &conv.id)
        .await
        .unwrap();
    // Either `None` (no runtime key yet) or Some(default) — both mean "nothing seeded".
    assert!(
        runtime
            .as_ref()
            .is_none_or(|r| r.current_mode_id.is_none() && r.current_model_id.is_none()),
        "empty runtime fields should not produce a seed: got {runtime:?}"
    );
}
