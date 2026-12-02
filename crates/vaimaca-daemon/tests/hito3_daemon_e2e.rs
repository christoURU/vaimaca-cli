use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use vaimaca_adapters::{AgentAdapter, MockAdapter, TurnOutcome};
use vaimaca_daemon::{start_daemon_server, TaskRunner};
use vaimaca_protocol::{
    AgentRole, GuardrailsConfig, ProjectConfig, ProviderConfig, ProviderKind, RoutingConfig,
    RpcRequest, RpcResponse, VaimacaConfig,
};

fn unique_repo_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{nanos}"))
}

async fn init_temp_git_repo(prefix: &str) -> PathBuf {
    let repo = unique_repo_dir(prefix);
    tokio::fs::create_dir_all(&repo).await.unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "test@vaimaca.dev"],
        vec!["config", "user.name", "Vaimaca Test"],
    ] {
        let out = Command::new("git")
            .args(&args)
            .current_dir(&repo)
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
    }
    tokio::fs::write(repo.join("README.md"), "# daemon test\n")
        .await
        .unwrap();
    for args in [vec!["add", "."], vec!["commit", "-m", "init"]] {
        let out = Command::new("git")
            .args(&args)
            .current_dir(&repo)
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
    }
    repo
}

#[tokio::test]
async fn daemon_http_jsonrpc_and_mcp_full_lifecycle() {
    let repo = init_temp_git_repo("vaimaca-hito3-daemon").await;

    let mut providers = BTreeMap::new();
    providers.insert(
        "claude_pro".to_string(),
        ProviderConfig {
            kind: ProviderKind::ClaudeCodeCli,
            enabled: true,
            command: None,
            base_url: None,
            api_key_env: None,
            model: None,
            effort: None,
            roles: vec![AgentRole::Implementer],
            priority: 10,
            default_cooldown_minutes: 15,
            profile_dir: None,
            extra_args: vec![],
            env: BTreeMap::new(),
            ..Default::default()
        },
    );

    let cfg = VaimacaConfig {
        project: ProjectConfig {
            name: "daemon-e2e".into(),
            base_branch: "main".into(),
            verify_commands: vec!["test -f rpc_feature.txt".into()],
            require_human_merge_approval: true,
            env: Default::default(),
        },
        guardrails: GuardrailsConfig::default(),
        routing: RoutingConfig::default(),
        providers,
        worktree: Default::default(),
    };

    let mock = Arc::new(MockAdapter::with_actions(
        "claude_pro",
        ProviderKind::ClaudeCodeCli,
        vec![Box::new(|req| {
            assert!(req.mcp_endpoint.is_some());
            std::fs::write(req.worktree_path.join("rpc_feature.txt"), "via daemon\n").unwrap();
            Ok(TurnOutcome {
                summary: "created rpc_feature.txt".into(),
                raw_output: "ok".into(),
                input_tokens: Some(150),
                output_tokens: Some(40),
                completed_task: true,
            })
        })],
    ));

    let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
    adapters.insert("claude_pro".into(), mock);

    let runner = TaskRunner::with_adapters(cfg, &repo, adapters).unwrap();
    let daemon = start_daemon_server(0, runner, "main").await.unwrap();

    let client = reqwest::Client::new();

    // 1. GET /health
    let health: Value = client
        .get(format!("http://{}/health", daemon.addr))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["project"], "daemon-e2e");

    // 2. POST /mcp directly on the daemon port
    let mcp_resp: Value = client
        .post(&daemon.mcp_url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "vaimaca_board_post",
                "arguments": {
                    "key": "adr:daemon",
                    "content": "Control plane uses JSON-RPC + WS"
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mcp_resp["result"]["isError"], false);

    // 3. POST /rpc -> tasks.run
    let run_resp: RpcResponse = client
        .post(&daemon.rpc_url)
        .json(&RpcRequest::new(
            "req-1",
            "tasks.run",
            json!({
                "id": "rpc-task-1",
                "goal": "Create rpc_feature.txt",
                "role": "implementer"
            }),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(run_resp.error.is_none());
    assert_eq!(run_resp.result.unwrap()["task_id"], "rpc-task-1");

    // 4. Poll state.snapshot until task reaches AwaitingApproval
    let mut ready_for_merge = false;
    for _ in 0..40 {
        let snap_resp: RpcResponse = client
            .post(&daemon.rpc_url)
            .json(&RpcRequest::new("req-2", "state.snapshot", json!({})))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let snap = snap_resp.result.unwrap();
        if let Some(runs) = snap["runs"].as_array() {
            if runs.iter().any(|r| {
                r["task"]["spec"]["id"] == "rpc-task-1"
                    && r["task"]["status"] == "awaiting_approval"
            }) {
                assert_eq!(snap["board"].as_array().unwrap().len(), 1);
                ready_for_merge = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready_for_merge, "task should reach awaiting_approval");

    // 5. POST /rpc -> tasks.diff
    let diff_resp: RpcResponse = client
        .post(&daemon.rpc_url)
        .json(&RpcRequest::new(
            "req-3",
            "tasks.diff",
            json!({ "task_id": "rpc-task-1" }),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let diff = diff_resp.result.unwrap();
    assert!(diff["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f == "rpc_feature.txt"));

    // 6. POST /rpc -> tasks.merge (HITL approval)
    let merge_resp: RpcResponse = client
        .post(&daemon.rpc_url)
        .json(&RpcRequest::new(
            "req-4",
            "tasks.merge",
            json!({ "task_id": "rpc-task-1" }),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(merge_resp.error.is_none());
    assert!(repo.join("rpc_feature.txt").exists());

    daemon.shutdown();
    let _ = tokio::fs::remove_dir_all(&repo).await;
}
