//! Opt-in real Codex 0.179.0 probe against a localhost-only fake provider.
//! Fixture shapes verified against installed app-server schemas and upstream
//! rust-v0.179.0 core/tests/suite/plugins.rs. No real credentials or quota.
use aionui_common::{CommandSpec, EnvVar};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[tokio::test]
#[ignore = "requires installed Codex 0.179.0; uses synthetic local provider only"]
async fn configured_mcp_skills_plugins_and_instructions_are_isolated() {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let marker = "ISOLATION_SENTINEL_315A";
    std::fs::write(home.path().join("AGENTS.md"), marker).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), marker).unwrap();
    let skill = home.path().join("skills/isolation-probe");
    std::fs::create_dir_all(&skill).unwrap();
    let skill_text = format!("---\nname: isolation-probe\ndescription: {marker}\n---\n{marker}\n");
    std::fs::write(skill.join("SKILL.md"), &skill_text).unwrap();
    let plugin = home.path().join("plugins/cache/test/sample/local");
    std::fs::create_dir_all(plugin.join(".codex-plugin")).unwrap();
    std::fs::create_dir_all(plugin.join("skills/sample")).unwrap();
    std::fs::write(
        plugin.join(".codex-plugin/plugin.json"),
        json!({"name":"sample","description":marker}).to_string(),
    )
    .unwrap();
    std::fs::write(plugin.join("skills/sample/SKILL.md"), &skill_text).unwrap();
    let mcp_marker = home.path().join("mcp-started");
    let plugin_marker = home.path().join("plugin-started");
    std::fs::write(
        plugin.join(".mcp.json"),
        json!({"mcpServers":{"sample":{
            "command":"/bin/sh","args":["-c",format!("touch '{}'; sleep 120", plugin_marker.display())]
        }}})
        .to_string(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model = "probe-model-315a"
model_provider = "local_probe"
[model_providers.local_probe]
name = "Local isolation fixture"
base_url = "http://{addr}/v1"
env_key = "ISOLATION_FAKE_KEY"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
[mcp_servers.isolation_probe]
command = "/bin/sh"
args = ["-c", "touch '{}'; sleep 120"]
[features]
plugins = true
[plugins."sample@test"]
enabled = true
"#,
            mcp_marker.display()
        ),
    )
    .unwrap();
    let (captured_tx, mut captured_rx) = tokio::sync::mpsc::channel(4);
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let header_end = loop {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                assert_ne!(n, 0);
                bytes.extend_from_slice(&chunk[..n]);
                assert!(bytes.len() < 128 * 1024);
                if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            assert!(headers.starts_with("POST /v1/responses "));
            let length: usize = headers
                .lines()
                .find_map(|l| {
                    l.split_once(':')
                        .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .map(|(_, v)| v.trim().parse().unwrap())
                })
                .unwrap();
            assert!(length < 128 * 1024);
            while bytes.len() < header_end + length {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                assert_ne!(n, 0);
                bytes.extend_from_slice(&chunk[..n]);
            }
            let body: Value = serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap();
            captured_tx.send(body).await.unwrap();
            let item = json!({"id":"msg_probe","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"{\"choices\":[\"Show an example\"]}","annotations":[]}]});
            let response = json!({"id":"resp_probe","object":"response","created_at":0,"model":"probe-model-315a","status":"completed","output":[item.clone()],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}});
            let events = [
                json!({"type":"response.created","response":{"id":"resp_probe","object":"response","status":"in_progress","output":[]}}),
                json!({"type":"response.output_item.added","output_index":0,"item":item.clone()}),
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.completed","response":response}),
            ];
            let body: String = events
                .iter()
                .map(|e| format!("event: {}\ndata: {}\n\n", e["type"].as_str().unwrap(), e))
                .collect();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(http.as_bytes()).await.unwrap();
        }
    });
    let registry = Arc::new(aionui_process::FileRegistryStore::new(home.path()));
    let spawner = Arc::new(aionui_process::RealSpawner::new(
        registry,
        uuid::Uuid::new_v4(),
        "isolation-test",
    ));
    let command = CommandSpec {
        command: "codex".into(),
        args: vec!["app-server".into(), "--stdio".into()],
        cwd: Some(workspace.to_string_lossy().into_owned()),
        env: [
            ("HOME", home.path().to_string_lossy().into_owned()),
            ("CODEX_HOME", home.path().to_string_lossy().into_owned()),
            ("ISOLATION_FAKE_KEY", "fake-local-only".into()),
        ]
        .into_iter()
        .map(|(name, value)| EnvVar {
            name: name.into(),
            value,
        })
        .collect(),
    };
    let result = aionui_session::codex_suggestions::complete(
        spawner,
        command,
        "probe-model-315a",
        "Explain queues and stacks; suggest a next question.",
    )
    .await;
    assert_eq!(result, Ok(vec!["Show an example".into()]));
    let request = tokio::time::timeout(Duration::from_secs(2), captured_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request["model"], "probe-model-315a");
    assert_eq!(request["tools"], json!([]));
    assert_eq!(request["text"]["format"]["strict"], true);
    assert!(!request.to_string().contains(marker));
    assert!(!mcp_marker.exists());
    assert!(!plugin_marker.exists());
    assert!(!home.path().join("session_index.jsonl").exists());
    fn no_rollouts(path: &std::path::Path) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            assert!(!entry.file_name().to_string_lossy().starts_with("rollout-"));
            if entry.file_type().unwrap().is_dir() {
                no_rollouts(&entry.path());
            }
        }
    }
    no_rollouts(home.path());
    assert!(captured_rx.try_recv().is_err(), "only one model request expected");
    server.abort();
}
