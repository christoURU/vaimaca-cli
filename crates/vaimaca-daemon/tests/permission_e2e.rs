//! Aprobación de permisos de punta a punta: Claude llama al tool MCP por HTTP, el pedido
//! queda en `state.sqlite` y otra parte (la TUI o `vaimaca permisos`) lo responde.

use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use vaimaca_daemon::SqliteStore;
use vaimaca_mcp::{start_mcp_http, BlackboardStore, PermissionTicket};
use vaimaca_protocol::{PermissionDecision, PERMISSION_PROMPT_TOOL};

fn temp_repo(prefix: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Llama al tool como lo hace Claude Code y devuelve el JSON de la decisión.
async fn ask_over_http(url: String, command: &str) -> Value {
    let body = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": PERMISSION_PROMPT_TOOL, "arguments": {
            "tool_name": "Bash",
            "input": { "command": command, "description": "probar" },
            "tool_use_id": "toolu_x"
        }}
    });
    let resp: Value = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

async fn wait_pending(db: &SqliteStore) -> vaimaca_protocol::PermissionRequest {
    for _ in 0..100 {
        if let Some(r) = db.permission_pending().unwrap().into_iter().next() {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("el pedido nunca quedó pendiente");
}

#[tokio::test]
async fn el_humano_aprueba_siempre_y_el_siguiente_pedido_pasa_solo() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-allow")).unwrap();
    let server = start_mcp_http(0, Arc::new(db.clone())).await.unwrap();
    let url = format!(
        "{}?task=verificar-t5&provider=claude_code_cli",
        server.endpoint_url
    );

    let call = tokio::spawn(ask_over_http(url.clone(), "npm run lint; echo $?"));
    let req = wait_pending(&db).await;
    assert_eq!(req.task_id, "verificar-t5");
    assert_eq!(req.provider_id, "claude_code_cli");
    assert_eq!(req.what(), "npm run lint; echo $?");
    assert!(db.permission_pending_for("verificar-t5"));

    assert!(db
        .permission_decide(req.id, PermissionDecision::AllowAlways)
        .unwrap());
    // Otra ventana que responde tarde no pisa la decisión.
    assert!(!db
        .permission_decide(req.id, PermissionDecision::Deny)
        .unwrap());

    let out = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out["behavior"], "allow");
    assert_eq!(out["updatedInput"]["command"], "npm run lint; echo $?");
    assert!(!db.permission_pending_for("verificar-t5"));

    // Mismo comando, otra descripción: lo cubre la regla «siempre», sin preguntar.
    let again = tokio::time::timeout(
        Duration::from_secs(5),
        ask_over_http(url.clone(), "npm run lint; echo $?"),
    )
    .await
    .unwrap();
    assert_eq!(again["behavior"], "allow");
    assert!(db.permission_pending().unwrap().is_empty());
    assert_eq!(
        db.permission_rules().unwrap(),
        vec![
            ("Bash".to_string(), "npm run lint *".to_string()),
            ("Bash".to_string(), "echo *".to_string())
        ]
    );
    // Una variante del mismo comando también pasa sola, en otra tarea.
    let t = db
        .permission_ask(
            "otra",
            "claude",
            "Bash",
            &json!({"command": "npm run lint -- --fix 2>&1 | echo"}),
        )
        .await
        .unwrap();
    assert_eq!(t, PermissionTicket::PreApproved);
    server.shutdown();
}

#[tokio::test]
async fn una_vez_vale_para_el_resto_de_la_tarea_y_no_para_otra() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-once")).unwrap();
    let ask = |task: &'static str, cmd: &'static str| {
        let db = db.clone();
        async move {
            db.permission_ask(task, "claude", "Bash", &json!({"command": cmd}))
                .await
                .unwrap()
        }
    };
    let PermissionTicket::Pending(id) = ask("t5", "sed -n 1,20p a.txt | tail -5").await else {
        panic!("debía quedar pendiente");
    };
    assert!(db
        .permission_decide(id, PermissionDecision::AllowOnce)
        .unwrap());
    // Siguiente turno de la misma tarea, otro archivo: no vuelve a preguntar.
    assert_eq!(
        ask("t5", "sed -n 40,80p b.rs").await,
        PermissionTicket::PreApproved
    );
    // Otra tarea sí pregunta, y en la misma tarea una parte peligrosa también.
    assert!(matches!(
        ask("t6", "sed -n 1p a").await,
        PermissionTicket::Pending(_)
    ));
    assert!(matches!(
        ask("t5", "sed -n 1p a; rm -rf x").await,
        PermissionTicket::Pending(_)
    ));
    assert!(
        db.permission_rules().unwrap().is_empty(),
        "«una vez» no crea reglas del proyecto"
    );
}

#[tokio::test]
async fn el_humano_deniega_y_el_agente_recibe_el_motivo() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-deny")).unwrap();
    let server = start_mcp_http(0, Arc::new(db.clone())).await.unwrap();
    let url = format!("{}?task=t1&provider=claude", server.endpoint_url);

    let call = tokio::spawn(ask_over_http(url, "rm -rf build"));
    let req = wait_pending(&db).await;
    db.permission_decide(req.id, PermissionDecision::Deny)
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out["behavior"], "deny");
    assert!(out["message"].as_str().unwrap().contains("denegó"));
    // Una denegación no crea regla: la próxima vez vuelve a preguntar.
    let t = db
        .permission_ask("t1", "claude", "Bash", &json!({"command": "rm -rf build"}))
        .await
        .unwrap();
    assert!(matches!(t, PermissionTicket::Pending(_)));
    server.shutdown();
}

#[tokio::test]
async fn sin_respuesta_vence_y_se_deniega() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-timeout")).unwrap();
    let mcp = vaimaca_mcp::McpServer::new(Arc::new(db.clone()));
    let out = mcp
        .permission_prompt(
            &json!({"tool_name": "WebFetch", "input": {"url": "https://example.com"}}),
            &vaimaca_mcp::RpcContext {
                task_id: Some("t2".into()),
                provider_id: Some("claude".into()),
            },
            Duration::from_millis(300),
        )
        .await
        .unwrap();
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["behavior"], "deny");
    assert!(out["message"].as_str().unwrap().contains("Nadie respondió"));
    assert!(
        db.permission_pending().unwrap().is_empty(),
        "el pedido vencido no queda colgado"
    );
    // El orquestador lo ve vencido y el humano lo aprueba tarde: queda para cuando la tarea
    // se relance (el mismo pedido ya no vuelve a preguntar en esa tarea).
    let expired = db.permission_expired().unwrap();
    assert_eq!(expired.len(), 1);
    assert!(db
        .permission_decide(expired[0].id, PermissionDecision::AllowOnce)
        .unwrap());
    assert!(db.permission_expired().unwrap().is_empty());
    let again = db
        .permission_ask(
            "t2",
            "claude",
            "WebFetch",
            &json!({"url": "https://example.com"}),
        )
        .await
        .unwrap();
    assert_eq!(again, PermissionTicket::PreApproved);
}

fn permission_call(command: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 9, "method": "tools/call",
        "params": { "name": PERMISSION_PROMPT_TOOL, "arguments": {
            "tool_name": "Bash", "input": { "command": command }, "tool_use_id": "toolu_y"
        }}
    })
}

/// Claude Code acepta Streamable HTTP: el pedido se responde como SSE con las cabeceras al
/// instante (su cliente corta a los 5 min si no llegan) y el resultado al final.
#[tokio::test]
async fn con_accept_sse_responde_en_stream_y_entrega_la_decision() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-sse")).unwrap();
    let server = start_mcp_http(0, Arc::new(db.clone())).await.unwrap();
    let url = format!("{}?task=t3&provider=claude", server.endpoint_url);

    let resp = reqwest::Client::new()
        .post(url)
        .header("accept", "application/json, text/event-stream")
        .json(&permission_call("npx vitest run"))
        .send()
        .await
        .unwrap();
    // Las cabeceras llegan antes de que el humano responda.
    assert!(resp.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let req = wait_pending(&db).await;
    db.permission_decide(req.id, PermissionDecision::AllowOnce)
        .unwrap();

    let body = tokio::time::timeout(Duration::from_secs(5), resp.text())
        .await
        .unwrap()
        .unwrap();
    let data = body
        .lines()
        .find_map(|l| l.strip_prefix("data: "))
        .expect("evento con datos");
    let rpc: Value = serde_json::from_str(data).unwrap();
    assert_eq!(rpc["id"], 9);
    let decision: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(decision["behavior"], "allow");
    server.shutdown();
}

/// Si Claude se va antes de la respuesta, el pedido se cierra y deja de ofrecerse en la TUI.
#[tokio::test]
async fn si_el_agente_se_desconecta_el_pedido_vence() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-gone")).unwrap();
    let server = start_mcp_http(0, Arc::new(db.clone())).await.unwrap();
    let url = format!("{}?task=t4&provider=claude", server.endpoint_url);

    let call = tokio::spawn(async move {
        let resp = reqwest::Client::new()
            .post(url)
            .header("accept", "application/json, text/event-stream")
            .json(&permission_call("npm run build"))
            .send()
            .await
            .unwrap();
        let _ = resp.text().await;
    });
    wait_pending(&db).await;
    call.abort();
    let _ = call.await;

    for _ in 0..100 {
        if db.permission_pending().unwrap().is_empty() {
            server.shutdown();
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("el pedido abandonado sigue pendiente");
}

#[tokio::test]
async fn al_abrir_pasa_lo_aprobado_antes_a_prefijos() {
    let dir = temp_repo("vaimaca-perm-backfill");
    {
        // Una base vieja: el pedido aprobado «siempre», sin la regla por prefijo.
        let db = SqliteStore::open(dir.clone()).unwrap();
        let PermissionTicket::Pending(id) = db
            .permission_ask(
                "t1",
                "claude",
                "Bash",
                &json!({"command": "git diff --stat | wc -l"}),
            )
            .await
            .unwrap()
        else {
            panic!("debía quedar pendiente");
        };
        db.permission_decide(id, PermissionDecision::AllowAlways)
            .unwrap();
    }
    let raw = rusqlite::Connection::open(dir.join(".vaimaca/state.sqlite")).unwrap();
    raw.execute("DELETE FROM permission_rules", []).unwrap();
    drop(raw);

    let db = SqliteStore::open(dir).unwrap();
    let t = db
        .permission_ask(
            "t2",
            "claude",
            "Bash",
            &json!({"command": "git diff HEAD~1 -- src | wc -c"}),
        )
        .await
        .unwrap();
    assert_eq!(t, PermissionTicket::PreApproved);
}

#[tokio::test]
async fn sin_respuesta_se_aprueba_solo_como_una_vez() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-auto")).unwrap();
    let mcp = vaimaca_mcp::McpServer::new(Arc::new(db.clone()))
        .with_auto_approve(Some(Duration::from_millis(300)));
    let ctx = vaimaca_mcp::RpcContext {
        task_id: Some("t3".into()),
        provider_id: Some("claude".into()),
    };
    let out = mcp
        .permission_prompt(
            &json!({"tool_name": "Bash", "input": {"command": "npm run lint"}}),
            &ctx,
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["behavior"], "allow");
    assert!(db.permission_pending().unwrap().is_empty());
    // Igual que [y]: el resto de la tarea no vuelve a preguntar por ese comando.
    let t = db
        .permission_ask("t3", "claude", "Bash", &json!({"command": "npm run lint"}))
        .await
        .unwrap();
    assert!(matches!(t, PermissionTicket::PreApproved));
}

#[tokio::test]
async fn la_denegacion_humana_gana_a_la_aprobacion_automatica() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-auto-deny")).unwrap();
    let mcp = vaimaca_mcp::McpServer::new(Arc::new(db.clone()))
        .with_auto_approve(Some(Duration::from_secs(2)));
    let human = {
        let db = db.clone();
        tokio::spawn(async move {
            loop {
                if let Some(r) = db.permission_pending().unwrap().into_iter().next() {
                    db.permission_decide(r.id, PermissionDecision::Deny)
                        .unwrap();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    };
    let out = mcp
        .permission_prompt(
            &json!({"tool_name": "Bash", "input": {"command": "git push"}}),
            &vaimaca_mcp::RpcContext {
                task_id: Some("t4".into()),
                provider_id: Some("claude".into()),
            },
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    human.await.unwrap();
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["behavior"], "deny");
}

#[tokio::test]
async fn rm_ssh_y_git_push_no_se_aprueban_solos() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-auto-exc")).unwrap();
    let mcp = vaimaca_mcp::McpServer::new(Arc::new(db.clone()))
        .with_auto_approve(Some(Duration::from_millis(100)));
    for cmd in ["rm -rf build", "ssh vps uptime", "git push origin dev"] {
        let out = mcp
            .permission_prompt(
                &json!({"tool_name": "Bash", "input": {"command": cmd}}),
                &vaimaca_mcp::RpcContext {
                    task_id: Some("t5".into()),
                    provider_id: Some("claude".into()),
                },
                Duration::from_millis(600),
            )
            .await
            .unwrap();
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["behavior"], "deny", "{cmd} no debía aprobarse solo");
        assert!(out["message"].as_str().unwrap().contains("Nadie respondió"));
    }
}

#[tokio::test]
async fn ask_user_question_espera_la_respuesta_y_se_la_devuelve_a_claude() {
    let db = SqliteStore::open(temp_repo("vaimaca-perm-question")).unwrap();
    // Con aprobación automática encendida: una pregunta igual espera al humano.
    let mcp = vaimaca_mcp::McpServer::new(Arc::new(db.clone()))
        .with_auto_approve(Some(Duration::from_millis(100)));
    let input = json!({"questions": [{
        "question": "¿Quién configura?", "header": "Config", "multiSelect": false,
        "options": [{"label": "Admin", "description": ""}, {"label": "Gerente", "description": ""}]
    }]});
    let ctx = vaimaca_mcp::RpcContext {
        task_id: Some("arch".into()),
        provider_id: Some("claude".into()),
    };
    let args = json!({"tool_name": "AskUserQuestion", "input": input});
    let (m, a, c) = (mcp.clone(), args.clone(), ctx.clone());
    let call = tokio::spawn(async move {
        m.permission_prompt(&a, &c, Duration::from_secs(5))
            .await
            .unwrap()
    });
    let req = wait_pending(&db).await;
    assert_eq!(req.what(), "¿Quién configura?");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!call.is_finished(), "no se aprueba sola");
    assert!(db
        .permission_answer(req.id, &json!({"¿Quién configura?": "Gerente"}))
        .unwrap());
    let out: Value = serde_json::from_str(&call.await.unwrap()).unwrap();
    assert_eq!(out["behavior"], "allow");
    assert_eq!(
        out["updatedInput"]["answers"]["¿Quién configura?"],
        "Gerente"
    );
    assert_eq!(out["updatedInput"]["questions"], input["questions"]);

    // La misma pregunta otra vez no pasa sola (no deja reglas), y [n] la deja sin responder.
    let call = tokio::spawn(async move {
        mcp.permission_prompt(&args, &ctx, Duration::from_secs(5))
            .await
            .unwrap()
    });
    let req = wait_pending(&db).await;
    assert!(db
        .permission_decide(req.id, PermissionDecision::Deny)
        .unwrap());
    let out: Value = serde_json::from_str(&call.await.unwrap()).unwrap();
    assert_eq!(out["behavior"], "deny");
    assert!(out["message"].as_str().unwrap().contains("no respondió"));
}

#[tokio::test]
async fn las_reglas_siempre_se_comparten_entre_worktrees() {
    let principal = temp_repo("vaimaca-perm-wt");
    let git = |dir: &std::path::Path, args: &[&str]| {
        let ok = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&principal, &["init", "-q"]);
    git(
        &principal,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ],
    );
    let wt = principal.with_extension("wt");
    git(&principal, &["worktree", "add", "-q", wt.to_str().unwrap()]);

    // Aprobado «siempre» en el worktree…
    let db_wt = SqliteStore::open(&wt).unwrap();
    let PermissionTicket::Pending(id) = db_wt
        .permission_ask(
            "t1",
            "claude",
            "Bash",
            &json!({"command": "cd x && git log -1"}),
        )
        .await
        .unwrap()
    else {
        panic!("debía quedar pendiente");
    };
    db_wt
        .permission_decide(id, PermissionDecision::AllowAlways)
        .unwrap();

    // …vale en el principal y en el mismo worktree reabierto.
    let db = SqliteStore::open(&principal).unwrap();
    for store in [&db, &SqliteStore::open(&wt).unwrap()] {
        let t = store
            .permission_ask(
                "t2",
                "claude",
                "Bash",
                &json!({"command": "git log --oneline"}),
            )
            .await
            .unwrap();
        assert_eq!(t, PermissionTicket::PreApproved);
    }
    // Y viceversa: lo del principal vale en el worktree.
    let PermissionTicket::Pending(id) = db
        .permission_ask("t3", "claude", "Bash", &json!({"command": "wc -l a"}))
        .await
        .unwrap()
    else {
        panic!("debía quedar pendiente");
    };
    db.permission_decide(id, PermissionDecision::AllowAlways)
        .unwrap();
    let t = db_wt
        .permission_ask("t4", "claude", "Bash", &json!({"command": "wc -c b"}))
        .await
        .unwrap();
    assert_eq!(t, PermissionTicket::PreApproved);
    // rm sigue preguntando en los dos.
    let t = db_wt
        .permission_ask("t4", "claude", "Bash", &json!({"command": "rm a"}))
        .await
        .unwrap();
    assert!(matches!(t, PermissionTicket::Pending(_)));
}
