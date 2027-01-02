//! Integration tests for V010 shared-worktree hot-hot AI swaps and pre-deploy security fixes.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use task_graph_mcp::config::workflows::WorkflowsConfig;
use task_graph_mcp::config::{
    AppConfig, AttachmentsConfig, AutoAdvanceConfig, DependenciesConfig, FeedbackConfig, IdsConfig,
    PhasesConfig, Prompts, ServerPaths, StatesConfig, TagsConfig,
};
use task_graph_mcp::db::Database;
use task_graph_mcp::db::directives::DirectiveInput;
use task_graph_mcp::format::OutputFormat;
use task_graph_mcp::logging::Logger;
use task_graph_mcp::paths::PathMapper;
use task_graph_mcp::tools::{ToolContext, ToolHandler, worker};
use tokio::sync::Notify;

fn make_env() -> (Arc<Database>, Arc<Notify>, Arc<ToolHandler>, ToolContext) {
    let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
    let notify = Arc::new(Notify::new());
    let server_paths = Arc::new(ServerPaths {
        db_path: PathBuf::from(":memory:"),
        media_dir: PathBuf::from("test-media"),
        log_dir: PathBuf::from("test-logs"),
        config_path: None,
    });
    let config = AppConfig::new(
        Arc::new(StatesConfig::default()),
        Arc::new(PhasesConfig::default()),
        Arc::new(DependenciesConfig::default()),
        Arc::new(AutoAdvanceConfig::default()),
        Arc::new(AttachmentsConfig::default()),
        Arc::new(TagsConfig::default()),
        Arc::new(IdsConfig::default()),
        Arc::new(WorkflowsConfig::default()),
        Arc::new(FeedbackConfig::default()),
    );
    let handler = Arc::new(
        ToolHandler::new(
            Arc::clone(&db),
            PathBuf::from("test-media"),
            PathBuf::from("test-skills"),
            server_paths,
            Arc::new(Prompts::default()),
            config,
            OutputFormat::Json,
            50,
            Arc::new(PathMapper::default()),
        )
        .with_event_notify(Arc::clone(&notify))
        .with_http_mode(true),
    );
    (db, notify, handler, ToolContext::new(Logger::new()))
}

#[tokio::test]
async fn hot_hot_swap_gemini_to_claude_and_back_is_atomic_and_fenced() {
    let (db, notify, handler, ctx) = make_env();

    handler
        .call_tool(
            "create",
            json!({ "id": "t-hot", "title": "Implement parser", "description": "Zero-copy" }),
            &ctx,
        )
        .await
        .unwrap();
    handler
        .call_tool("create", json!({ "id": "t-extra", "title": "Extra" }), &ctx)
        .await
        .unwrap();

    // 1. Gemini seat binds to shared worktree first -> becomes active holder (epoch 1).
    let r_gem = worker::call_tool(
        &handler,
        "my_task",
        json!({
            "worker_id": "neon2-box",
            "worktree": "buildbox:/home/user/dv/slot2",
            "pool": "antigravity_gemini",
            "task_id": "t-hot"
        }),
    )
    .unwrap();
    assert_eq!(r_gem["task"]["id"], "t-hot");
    assert_eq!(r_gem["task"]["status"], "working");

    // Gemini marks a file using its absolute host path -> normalized to repo-relative "src/parser.rs".
    let mark_res = worker::call_tool(
        &handler,
        "files",
        json!({
            "worker_id": "neon2-box",
            "action": "mark",
            "paths": ["/home/user/dv/slot2/src/parser.rs"],
            "task_id": "t-hot"
        }),
    )
    .unwrap();
    assert_eq!(mark_res["marked"], json!(["src/parser.rs"]));

    // 2. Claude seat binds to the SAME worktree -> automatically parked on standby.
    let r_claude_parked = worker::call_tool(
        &handler,
        "my_task",
        json!({
            "worker_id": "opus2-box",
            "worktree": "buildbox:/home/user/dv/slot2",
            "pool": "claude"
        }),
    )
    .unwrap();
    assert!(r_claude_parked["task"].is_null());
    assert_eq!(r_claude_parked["worktree_status"], "standby");
    assert_eq!(r_claude_parked["active_holder"], "neon2-box");

    // Standby Claude seat is fenced out from mutating tasks or files!
    let fenced_err = worker::call_tool(
        &handler,
        "report",
        json!({ "worker_id": "opus2-box", "task_id": "t-hot", "thought": "sneaky" }),
    )
    .unwrap_err();
    assert!(
        fenced_err.to_string().contains("leased to 'neon2-box'"),
        "err={}",
        fenced_err
    );

    // 3. Coordinator hammers hot-swap to pool="claude" (zero negotiation).
    let start_wev = db.get_max_worker_event_id().unwrap();
    let swap_req = handler
        .call_tool_sync(
            "swap_worktree",
            json!({
                "worktree": "buildbox:/home/user/dv/slot2",
                "to_pool": "claude",
                "reason": "antigravity_gemini WIND_DOWN"
            }),
        )
        .unwrap();
    let swap_json: Value = serde_json::from_str(&swap_req.into_string()).unwrap();
    assert_eq!(swap_json["state"], "requested");
    assert_eq!(swap_json["handoff"]["to_worker_id"], "opus2-box");

    // Outgoing Gemini seat immediately sees piggybacked `handoff_requested` and cannot claim new tasks.
    let claim_blocked = worker::call_tool(
        &handler,
        "my_task",
        json!({ "worker_id": "neon2-box", "task_id": "t-extra" }),
    )
    .unwrap_err();
    let err_str = format!("{:?}", claim_blocked);
    assert!(err_str.contains("handoff"), "err={}", err_str);

    // 4. Standby Claude seat waits on wait_for_events(worker_ids=["opus2-box"]) while Gemini says "I'm ready for handoff".
    let handler_wait = Arc::clone(&handler);
    let wait_handle = tokio::spawn(async move {
        let wctx = ToolContext::new(Logger::new());
        let res = handler_wait
            .call_tool(
                "wait_for_events",
                json!({
                    "since_worker_event_id": start_wev + 1,
                    "worker_ids": ["opus2-box"],
                    "timeout_s": 5
                }),
                &wctx,
            )
            .await
            .unwrap();
        serde_json::from_str::<Value>(&res.into_string()).unwrap()
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let yield_res = worker::call_tool(
        &handler,
        "report",
        json!({
            "worker_id": "neon2-box",
            "task_id": "t-hot",
            "thought": "yielding cleanly",
            "summary": "Tokenizer done, 2 tests left in src/parser.rs",
            "commit": "cafebabe1234",
            "handoff_ready": true,
            "dirty_files": ["src/parser.rs"],
            "next_step": "Finish EOF test and cargo test"
        }),
    )
    .unwrap();
    notify.notify_waiters();

    assert_eq!(yield_res["handoff_completed"]["to_worker"], "opus2-box");
    assert_eq!(yield_res["handoff_completed"]["lease_epoch"], 2);

    let wake_json = wait_handle.await.unwrap();
    assert_eq!(wake_json["timed_out"], false, "wake={}", wake_json);
    assert!(
        wake_json["events"][0]
            .as_str()
            .unwrap()
            .contains("handoff_ready"),
        "events={:?}",
        wake_json["events"]
    );

    // 5. Late zombie call from Gemini is now hard-fenced out at epoch 2!
    let zombie = worker::call_tool(
        &handler,
        "files",
        json!({ "worker_id": "neon2-box", "action": "mark", "paths": ["src/other.rs"] }),
    );
    assert!(zombie.is_err());

    // 6. Claude calls `my_task` -> atomically assumes the handoff, owns `t-hot` AND the file mark!
    let assumed = worker::call_tool(&handler, "my_task", json!({ "worker_id": "opus2-box" }))
        .expect("claude my_task");
    assert_eq!(assumed["task"]["id"], "t-hot");
    assert_eq!(assumed["task"]["status"], "working");
    assert_eq!(assumed["handoff"]["from_worker"], "neon2-box");
    assert_eq!(assumed["handoff"]["lease_epoch"], 2);
    assert_eq!(assumed["handoff"]["unclean"], false);
    assert_eq!(assumed["handoff"]["dirty_files"], json!(["src/parser.rs"]));
    assert_eq!(
        assumed["handoff"]["next_step"],
        "Finish EOF test and cargo test"
    );

    let marks = db
        .get_file_locks(None, Some("opus2-box"), None)
        .expect("locks");
    assert_eq!(marks.len(), 1);
    assert!(marks.contains_key("src/parser.rs"));

    // 7. Force-swap back to Gemini when Claude hits hard quota wall (force=true -> unclean=true).
    handler
        .call_tool_sync(
            "swap_worktree",
            json!({
                "from_worker": "opus2-box",
                "to_pool": "antigravity_gemini",
                "reason": "Claude 429 quota wall",
                "force": true
            }),
        )
        .unwrap();

    let gem_back = worker::call_tool(&handler, "my_task", json!({ "worker_id": "neon2-box" }))
        .expect("gemini back");
    assert_eq!(gem_back["task"]["id"], "t-hot");
    assert_eq!(gem_back["handoff"]["unclean"], true);
    assert_eq!(gem_back["handoff"]["lease_epoch"], 3);
    assert!(
        gem_back["handoff"]["must_verify_disk"]
            .as_str()
            .unwrap()
            .contains("UNCLEAN FORCED SWAP")
    );
}

#[tokio::test]
async fn worktree_pinned_task_not_stolen_by_other_machine_after_stale_eviction() {
    let (db, _notify, handler, ctx) = make_env();

    handler
        .call_tool(
            "create",
            json!({ "id": "t-pinned", "title": "Local dirty tree task" }),
            &ctx,
        )
        .await
        .unwrap();

    // Seat A on buildbox claims `t-pinned`, and Seat B is standby on buildbox.
    worker::call_tool(
        &handler,
        "my_task",
        json!({
            "worker_id": "gem-buildbox",
            "worktree": "buildbox:/srv/dv/slot1",
            "pool": "antigravity_gemini",
            "task_id": "t-pinned"
        }),
    )
    .unwrap();
    worker::call_tool(
        &handler,
        "my_task",
        json!({
            "worker_id": "claude-buildbox",
            "worktree": "buildbox:/srv/dv/slot1",
            "pool": "claude"
        }),
    )
    .unwrap();

    // Seat A crashes and goes stale (10m ago); standby Seat B is ALSO idle for 10m.
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE workers SET last_heartbeat = last_heartbeat - 600000 WHERE id IN ('gem-buildbox', 'claude-buildbox')",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let summary = db.cleanup_stale_workers(60, "pending").unwrap();
    assert_eq!(summary.workers_evicted, 1);
    assert_eq!(summary.tasks_released, 1);
    assert!(
        db.get_worker("claude-buildbox").unwrap().is_some(),
        "parked standby seat must NOT be evicted when idle"
    );

    // Remote Mac worker calling claim_ready MUST NOT steal buildbox's worktree-pinned task!
    let mac_res = worker::call_tool(
        &handler,
        "my_task",
        json!({
            "worker_id": "mac-worker",
            "worktree": "macbox:/Volumes/ext/dv/slot1",
            "claim_ready": true
        }),
    )
    .unwrap();
    assert!(
        mac_res["task"].is_null(),
        "remote machine must not claim pinned task: {}",
        mac_res
    );

    // Promote standby seat on the SAME worktree and verify it CAN claim `t-pinned`!
    handler
        .call_tool_sync(
            "swap_worktree",
            json!({
                "worktree": "buildbox:/srv/dv/slot1",
                "to_worker": "claude-buildbox",
                "force": true
            }),
        )
        .unwrap();
    let local_res = worker::call_tool(
        &handler,
        "my_task",
        json!({ "worker_id": "claude-buildbox", "claim_ready": true }),
    )
    .unwrap();
    assert_eq!(local_res["task"]["id"], "t-pinned");
}

#[tokio::test]
async fn security_and_audit_regressions_covered() {
    let (db, _notify, handler, ctx) = make_env();

    // 1. Path traversal in custom task ID is rejected.
    let bad_create = handler
        .call_tool("create", json!({ "id": "../escape", "title": "Bad" }), &ctx)
        .await;
    assert!(bad_create.is_err());

    // 2. attach(store_as_file=true) on non-existent traversal task_id fails BEFORE touching disk,
    // and external host file oracle over HTTP is blocked.
    let tmp = tempfile::tempdir().unwrap();
    let outside_secret = tmp.path().join("secret.txt");
    std::fs::write(&outside_secret, "topsecret").unwrap();
    let attach_oracle = handler.call_tool_sync(
        "attach",
        json!({
            "task": "nonexistent",
            "type": "note",
            "file": outside_secret.to_string_lossy()
        }),
    );
    assert!(attach_oracle.is_err());
    assert!(
        attach_oracle
            .unwrap_err()
            .to_string()
            .contains("disabled over HTTP")
    );

    // 3. query blocks pragma_database_list via SQLite authorizer and handles non-ASCII invalid SQL without panicking.
    let pragma_attempt = handler.call_tool_sync(
        "query",
        json!({ "sql": "SELECT * FROM pragma_database_list" }),
    );
    assert!(
        pragma_attempt.is_err(),
        "pragma_database_list must be denied"
    );

    let unicode_bad_sql =
        handler.call_tool_sync("query", json!({ "sql": "🔥🔥🔥🔥🔥🔥🔥🔥🔥🔥 SELECT 1" }));
    assert!(unicode_bad_sql.is_err());

    // 4. Directives: escalating WIND_DOWN -> STAND_DOWN replaces WIND_DOWN, and sync_directives([]) emits CLEARED event.
    let d_wind = db
        .set_directive(&DirectiveInput {
            target: "*".into(),
            pool: "claude".into(),
            action: "WIND_DOWN".into(),
            reason: None,
            until: None,
            switch_to: None,
        })
        .unwrap()
        .unwrap();
    let _d_stand = db
        .set_directive(&DirectiveInput {
            target: "*".into(),
            pool: "claude".into(),
            action: "STAND_DOWN".into(),
            reason: None,
            until: None,
            switch_to: None,
        })
        .unwrap()
        .unwrap();
    let active_claude = db.list_directives(None, Some("claude"), false).unwrap();
    assert_eq!(active_claude.len(), 1);
    assert_eq!(active_claude[0].action, "STAND_DOWN");

    let cursor_before_clear = db.get_max_directive_id().unwrap();
    assert!(cursor_before_clear > d_wind.id);
    // A coordinator's directives are cleared by the coordinator, never by the poller's sync ( V023 ).
    db.set_directive(&DirectiveInput {
        target: "*".into(),
        pool: "claude".into(),
        action: "CLEAR".into(),
        reason: None,
        until: None,
        switch_to: None,
    })
    .unwrap();

    let clear_events = handler
        .call_tool(
            "wait_for_events",
            json!({ "since_directive_id": cursor_before_clear, "timeout_s": 0 }),
            &ctx,
        )
        .await
        .unwrap();
    let clear_json: Value = serde_json::from_str(&clear_events.into_string()).unwrap();
    assert_eq!(clear_json["timed_out"], false, "clear_json={}", clear_json);
    assert!(
        clear_json["events"][0]
            .as_str()
            .unwrap()
            .contains("directive CLEARED pool=claude")
    );

    // 5. wait_for_events(stale_timeout_s=0) clamps to >= 30s and does NOT evict live workers!
    handler
        .call_tool("connect", json!({ "worker_id": "live-worker" }), &ctx)
        .await
        .unwrap();
    let _ = handler
        .call_tool(
            "wait_for_events",
            json!({ "timeout_s": 0, "stale_timeout_s": 0 }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        db.get_worker("live-worker").unwrap().is_some(),
        "live worker must not be evicted by stale_timeout_s=0"
    );

    // 6. Read-only connection progress_handler aborts an unbounded recursive CTE cleanly.
    let start = std::time::Instant::now();
    let runaway = db.with_readonly_conn(Duration::from_millis(50), |conn| {
        let mut stmt = conn.prepare(
            "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT COUNT(*) FROM r",
        )?;
        let _c: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(())
    });
    assert!(runaway.is_err(), "infinite CTE must be interrupted");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "progress_handler interrupt took {:?}",
        start.elapsed()
    );

    // 7. connect(force=true) preserves worktree binding, pool, active lease, and claimed task.
    handler
        .call_tool(
            "bind_worktree",
            json!({
                "worker_id": "neon-seat",
                "worktree": "buildbox:/srv/dv/force-test",
                "pool": "antigravity_gemini",
                "model_kind": "neon"
            }),
            &ctx,
        )
        .await
        .unwrap();
    let created = handler
        .call_tool(
            "create",
            json!({ "title": "Keep me across reconnect" }),
            &ctx,
        )
        .await
        .unwrap();
    let created_val = match created {
        task_graph_mcp::format::ToolResult::Json(v) => v,
        task_graph_mcp::format::ToolResult::Raw(s) => serde_json::from_str(&s).unwrap(),
    };
    let tid = created_val["id"].as_str().unwrap().to_string();
    handler
        .call_tool(
            "claim",
            json!({ "worker_id": "neon-seat", "task": tid }),
            &ctx,
        )
        .await
        .unwrap();
    handler
        .call_tool(
            "connect",
            json!({ "worker_id": "neon-seat", "force": true }),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(
        db.get_worker_pool("neon-seat").unwrap().as_deref(),
        Some("antigravity_gemini")
    );
    let wts = db.list_worktrees(None, None).unwrap();
    let wt = wts
        .iter()
        .find(|w| w.id == "buildbox:/srv/dv/force-test")
        .expect("worktree must exist");
    assert_eq!(wt.active_worker_id.as_deref(), Some("neon-seat"));
    let task = db.get_task(&tid).unwrap().unwrap();
    assert_eq!(task.worker_id.as_deref(), Some("neon-seat"));
}

/// Dashboard workers page: model, effort and workspace come back apart from tags, with each seat's lease role.
#[tokio::test]
async fn worker_info_reports_model_effort_and_workspace() {
    let (db, _notify, handler, ctx) = make_env();

    handler
        .call_tool(
            "bind_worktree",
            json!({ "worker_id": "neon9-alpha", "worktree": "buildbox:/srv/dv/t9", "pool": "antigravity_gemini", "model_kind": "neon", "effort": "high" }),
            &ctx,
        )
        .await
        .unwrap();
    handler
        .call_tool(
            "bind_worktree",
            json!({ "worker_id": "worker9-alpha", "worktree": "buildbox:/srv/dv/t9", "pool": "claude" }),
            &ctx,
        )
        .await
        .unwrap();
    handler
        .call_tool(
            "connect",
            json!({ "worker_id": "orc9-alpha", "model": "opus", "effort": "medium" }),
            &ctx,
        )
        .await
        .unwrap();
    // Reconnecting with force keeps the binding; a later effort replaces the old one.
    handler
        .call_tool(
            "connect",
            json!({ "worker_id": "worker9-alpha", "force": true, "model": "opus", "effort": "xhigh" }),
            &ctx,
        )
        .await
        .unwrap();

    let states = StatesConfig::default();
    let infos = db.list_workers_info(&states).unwrap();
    let get = |id: &str| infos.iter().find(|w| w.id == id).unwrap().clone();

    let neon = get("neon9-alpha");
    assert_eq!(neon.model_kind.as_deref(), Some("neon"));
    assert_eq!(neon.effort.as_deref(), Some("high"));
    assert_eq!(neon.worktree_id.as_deref(), Some("buildbox:/srv/dv/t9"));
    assert_eq!(neon.lease_role.as_deref(), Some("active"));

    let claude = get("worker9-alpha");
    assert_eq!(claude.model_kind.as_deref(), Some("opus"));
    assert_eq!(claude.effort.as_deref(), Some("xhigh"));
    assert_eq!(claude.worktree_id.as_deref(), Some("buildbox:/srv/dv/t9"));
    assert_eq!(claude.lease_role.as_deref(), Some("standby"));

    let orc = get("orc9-alpha");
    assert_eq!(orc.model_kind.as_deref(), Some("opus"));
    assert_eq!(orc.effort.as_deref(), Some("medium"));
    assert_eq!(orc.worktree_id, None);
    assert_eq!(orc.lease_role, None);
    assert!(
        orc.tags.is_empty(),
        "model and effort must not leak into tags"
    );
}

/// Notices to "coordinators" reach the seats tagged coordinator, and no others.
#[tokio::test]
async fn notice_to_coordinators_reaches_coordinator_tagged_seats_only() {
    let (db, _notify, handler, ctx) = make_env();
    for (id, tags) in [
        ("orc8-alpha", json!(["coordinator"])),
        ("worker8-alpha", json!(["claude"])),
    ] {
        handler
            .call_tool("connect", json!({ "worker_id": id, "tags": tags }), &ctx)
            .await
            .unwrap();
    }
    let sent = db
        .post_notice(
            &["coordinators".to_string(), "nobody".to_string()],
            &[],
            "ai-memory",
            "ai_memory changed: abc1234",
        )
        .unwrap();
    let to: Vec<&str> = sent.iter().map(|(_, w)| w.as_str()).collect();
    assert_eq!(to, vec!["orc8-alpha"]);
}

/// The notices a seat's wait would see: `notice` worker events addressed to it.
fn jv(r: task_graph_mcp::format::ToolResult) -> serde_json::Value {
    match r {
        task_graph_mcp::format::ToolResult::Json(v) => v,
        task_graph_mcp::format::ToolResult::Raw(s) => serde_json::from_str(&s).unwrap(),
    }
}

fn notices_for(db: &Database, seat: &str) -> Vec<String> {
    db.get_worker_events_since(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.event_type == "notice" && e.worker_id == seat)
        .map(|e| e.details.unwrap_or_default())
        .collect()
}

/// H1: a held notice to a working seat waits until the update that ends its task, and goes out exactly once.
#[tokio::test]
async fn held_notice_waits_for_working_seat_and_goes_once() {
    let (db, _notify, handler, ctx) = make_env();
    handler
        .call_tool("connect", json!({ "worker_id": "worker8-alpha" }), &ctx)
        .await
        .unwrap();
    handler
        .call_tool("create", json!({ "id": "t-h1", "title": "Work" }), &ctx)
        .await
        .unwrap();
    handler
        .call_tool(
            "update",
            json!({ "worker_id": "worker8-alpha", "task": "t-h1", "status": "working" }),
            &ctx,
        )
        .await
        .unwrap();

    let (sent, held) = db
        .post_notice_held(
            &["worker8-alpha".to_string()],
            &[],
            "orc8",
            "read note: pass",
            true,
        )
        .unwrap();
    assert!(
        sent.is_empty(),
        "a held notice is not sent to a working seat"
    );
    assert_eq!(held, vec!["worker8-alpha"]);
    assert!(
        notices_for(&db, "worker8-alpha").is_empty(),
        "its wait sees nothing yet"
    );

    let r = jv(handler
        .call_tool(
            "update",
            json!({ "worker_id": "worker8-alpha", "task": "t-h1", "status": "completed" }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(
        r["notices"][0]["text"], "read note: pass",
        "completion carries it: {}",
        r
    );
    assert_eq!(r["notices"][0]["from"], "orc8");
    assert_eq!(
        notices_for(&db, "worker8-alpha"),
        vec!["read note: pass"],
        "its wait sees it once"
    );

    // Delivered once: nothing more on a reconnect or a second release.
    let c = jv(handler
        .call_tool(
            "connect",
            json!({ "worker_id": "worker8-alpha", "force": true }),
            &ctx,
        )
        .await
        .unwrap());
    assert!(c.get("notices").is_none(), "no second delivery: {}", c);
    assert!(db.release_held_notices("worker8-alpha").unwrap().is_empty());
    assert_eq!(notices_for(&db, "worker8-alpha").len(), 1);
}

/// H1: without hold a notice to a working seat goes at once, as before; with hold an idle seat gets it at once.
#[tokio::test]
async fn unheld_notice_to_working_seat_goes_at_once() {
    let (db, _notify, handler, ctx) = make_env();
    for id in ["worker8-alpha", "worker9-alpha"] {
        handler
            .call_tool("connect", json!({ "worker_id": id }), &ctx)
            .await
            .unwrap();
    }
    handler
        .call_tool("create", json!({ "id": "t-h1b", "title": "Work" }), &ctx)
        .await
        .unwrap();
    handler
        .call_tool(
            "update",
            json!({ "worker_id": "worker8-alpha", "task": "t-h1b", "status": "working" }),
            &ctx,
        )
        .await
        .unwrap();

    let sent = db
        .post_notice(&["worker8-alpha".to_string()], &[], "orc8", "now")
        .unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(notices_for(&db, "worker8-alpha"), vec!["now"]);

    let (sent, held) = db
        .post_notice_held(&["worker9-alpha".to_string()], &[], "orc8", "idle", true)
        .unwrap();
    assert_eq!(sent.len(), 1, "an idle seat gets a held notice at once");
    assert!(held.is_empty());
    assert_eq!(notices_for(&db, "worker9-alpha"), vec!["idle"]);
}

/// H1: a seat dealt a task holds it; if the task is taken off it, its next connect delivers the held notice.
#[tokio::test]
async fn held_notice_delivered_on_connect() {
    let (db, _notify, handler, ctx) = make_env();
    for id in ["orc8", "worker8-alpha"] {
        handler
            .call_tool("connect", json!({ "worker_id": id }), &ctx)
            .await
            .unwrap();
    }
    handler
        .call_tool("create", json!({ "id": "t-h1c", "title": "Work" }), &ctx)
        .await
        .unwrap();
    handler
        .call_tool(
            "update",
            json!({ "worker_id": "orc8", "task": "t-h1c", "assignee": "worker8-alpha" }),
            &ctx,
        )
        .await
        .unwrap();
    let (_, held) = db
        .post_notice_held(&["worker8-alpha".to_string()], &[], "orc8", "later", true)
        .unwrap();
    assert_eq!(held, vec!["worker8-alpha"], "an assigned seat holds a task");

    // Still dealt: connect does not deliver.
    let c = jv(handler
        .call_tool(
            "connect",
            json!({ "worker_id": "worker8-alpha", "force": true }),
            &ctx,
        )
        .await
        .unwrap());
    assert!(c.get("notices").is_none(), "{}", c);

    // The coordinator takes the task back; the seat's next connect delivers.
    handler
        .call_tool(
            "update",
            json!({ "worker_id": "orc8", "task": "t-h1c", "status": "pending", "force": true }),
            &ctx,
        )
        .await
        .unwrap();
    let c = jv(handler
        .call_tool(
            "connect",
            json!({ "worker_id": "worker8-alpha", "force": true }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(c["notices"][0]["text"], "later", "{}", c);
    assert_eq!(notices_for(&db, "worker8-alpha"), vec!["later"]);
}

/// Q2: a queue of tasks dealt to one seat starts in order - a dealt task is refused while its blocker is open, and
/// the update that finishes a task names the seat's next free one.
#[tokio::test]
async fn dealt_queue_respects_blocks_and_names_next() {
    let (db, _notify, handler, ctx) = make_env();
    for id in ["orc8", "worker8-alpha"] {
        handler
            .call_tool("connect", json!({ "worker_id": id }), &ctx)
            .await
            .unwrap();
    }
    for id in ["q-a", "q-b", "q-c"] {
        handler
            .call_tool(
                "create",
                json!({ "id": id, "title": format!("Item {id}") }),
                &ctx,
            )
            .await
            .unwrap();
    }
    let deps = DependenciesConfig::default();
    db.add_dependency("q-a", "q-b", "blocks", &deps).unwrap();
    db.add_dependency("q-b", "q-c", "blocks", &deps).unwrap();

    // Deal A first, then B and C with force ( their blockers are open, as a queue's are ).
    for (id, force) in [("q-a", false), ("q-b", true), ("q-c", true)] {
        handler
            .call_tool(
                "update",
                json!({ "worker_id": "orc8", "task": id, "assignee": "worker8-alpha", "force": force }),
                &ctx,
            )
            .await
            .unwrap();
    }

    let start = |id: &'static str| {
        let handler = Arc::clone(&handler);
        let ctx = ctx.clone();
        async move {
            handler
                .call_tool(
                    "update",
                    json!({ "worker_id": "worker8-alpha", "task": id, "status": "working" }),
                    &ctx,
                )
                .await
        }
    };

    let err = start("q-b").await.expect_err("B is blocked by A");
    assert!(
        err.to_string().contains("q-a"),
        "names the blocker: {}",
        err
    );

    start("q-a").await.unwrap();
    let r = jv(handler
        .call_tool(
            "update",
            json!({ "worker_id": "worker8-alpha", "task": "q-a", "status": "completed" }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(r["next"]["id"], "q-b", "{}", r);
    // The seat that finished A is told in the reply, not by a notice.
    assert!(notices_for(&db, "worker8-alpha").is_empty());

    start("q-b").await.unwrap();
    assert!(start("q-c").await.is_err(), "C waits on B");
}

/// Q2: when another seat's task frees a dealt task, the dealt seat's wait is told.
#[tokio::test]
async fn freed_dealt_task_wakes_its_seat() {
    let (db, _notify, handler, ctx) = make_env();
    for id in ["orc8", "worker8-alpha", "worker9-alpha"] {
        handler
            .call_tool("connect", json!({ "worker_id": id }), &ctx)
            .await
            .unwrap();
    }
    for id in ["f-x", "f-t"] {
        handler
            .call_tool(
                "create",
                json!({ "id": id, "title": format!("Item {id}") }),
                &ctx,
            )
            .await
            .unwrap();
    }
    db.add_dependency("f-x", "f-t", "blocks", &DependenciesConfig::default())
        .unwrap();
    handler
        .call_tool(
            "update",
            json!({ "worker_id": "orc8", "task": "f-t", "assignee": "worker8-alpha", "force": true }),
            &ctx,
        )
        .await
        .unwrap();
    for status in ["working", "completed"] {
        handler
            .call_tool(
                "update",
                json!({ "worker_id": "worker9-alpha", "task": "f-x", "status": status }),
                &ctx,
            )
            .await
            .unwrap();
    }
    let n = notices_for(&db, "worker8-alpha");
    assert_eq!(n.len(), 1, "{:?}", n);
    assert!(n[0].starts_with("next: f-t is free to start"), "{:?}", n);
    assert!(notices_for(&db, "worker9-alpha").is_empty());
}

/// list_tasks with several statuses lists every one of them, not just the first ( 2026-12-18: an assigned task
/// was missing from status=["pending","assigned","working"] ).
#[tokio::test]
async fn list_tasks_with_several_statuses_lists_all() {
    let (_db, _notify, handler, ctx) = make_env();
    for id in ["orc8", "worker8-alpha"] {
        handler
            .call_tool("connect", json!({ "worker_id": id }), &ctx)
            .await
            .unwrap();
    }
    for id in ["s-pending", "s-assigned"] {
        handler
            .call_tool("create", json!({ "id": id, "title": id }), &ctx)
            .await
            .unwrap();
    }
    handler
        .call_tool(
            "update",
            json!({ "worker_id": "orc8", "task": "s-assigned", "assignee": "worker8-alpha" }),
            &ctx,
        )
        .await
        .unwrap();
    let r = handler
        .call_tool(
            "list_tasks",
            json!({ "status": ["pending", "assigned", "working"], "format": "json" }),
            &ctx,
        )
        .await
        .unwrap();
    let text = match r {
        task_graph_mcp::format::ToolResult::Json(v) => v.to_string(),
        task_graph_mcp::format::ToolResult::Raw(s) => s,
    };
    assert!(text.contains("s-pending"), "{}", text);
    assert!(text.contains("s-assigned"), "{}", text);
}

fn text_of(r: task_graph_mcp::format::ToolResult) -> String {
    match r {
        task_graph_mcp::format::ToolResult::Json(v) => v.to_string(),
        task_graph_mcp::format::ToolResult::Raw(s) => s,
    }
}

/// G1: a reader files a graded finding; a regrade changes only what it gives and keeps the history; the chart
/// lists it by project and class.
#[tokio::test]
async fn finding_filed_regraded_and_charted() {
    let (db, _notify, handler, ctx) = make_env();
    let r = jv(handler
        .call_tool(
            "create",
            json!({ "id": "F1", "title": "Parser drops a field", "worker_id": "carbon1-alpha",
                    "grade": { "project": "alpha", "class": "soon", "set": "carbon", "effort": "medium",
                               "estimate_ms": 1_800_000, "sanitizer": "asan", "version": " v1.0.x " } }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(r["graded"]["set"], "fable/carbon", "{}", r);
    handler
        .call_tool(
            "create",
            json!({ "id": "F2", "title": "Beta UI nit", "grade": { "project": "beta_ui", "class": "nit" } }),
            &ctx,
        )
        .await
        .unwrap();

    // The coordinator regrades F1: class and set change, the rest carries over.
    handler
        .call_tool(
            "grade",
            json!({ "worker_id": "orc8", "task": "F1", "class": "release", "set": "opus/neon",
                    "reason": "owner: it ships wrong output", "waits_on": "owner" }),
            &ctx,
        )
        .await
        .unwrap();
    let g = db.current_grade("F1").unwrap().unwrap();
    assert_eq!(g.class.as_deref(), Some("release"));
    assert_eq!(g.grade_set.as_deref(), Some("opus/neon"));
    assert_eq!(g.effort.as_deref(), Some("medium"), "carried over");
    assert_eq!(g.sanitizer.as_deref(), Some("asan"), "carried over");
    assert_eq!(
        g.version.as_deref(),
        Some("v1.0.x"),
        "trimmed, carried over"
    );
    assert_eq!(g.graded_by, "orc8");
    let h = db.grade_history("F1").unwrap();
    assert_eq!(h.len(), 2);
    assert_eq!(h[0].class.as_deref(), Some("soon"));
    assert_eq!(h[0].graded_by, "carbon1-alpha");

    let chart = text_of(
        handler
            .call_tool("findings", json!({ "project": "alpha" }), &ctx)
            .await
            .unwrap(),
    );
    assert!(chart.contains("| F1 | Parser drops a field | release | v1.0.x | Opus / Neon | medium | 30m | asan | pending | owner |"), "{}", chart);
    assert!(!chart.contains("F2"), "{}", chart);
    assert!(chart.contains("Opus / Neon: 1 medium"), "{}", chart);

    // A project lists its sub-projects; a class filter narrows.
    let beta = text_of(
        handler
            .call_tool("findings", json!({ "project": "beta" }), &ctx)
            .await
            .unwrap(),
    );
    assert!(beta.contains("F2"), "{}", beta);
    let nits = text_of(
        handler
            .call_tool("findings", json!({ "class": "nit" }), &ctx)
            .await
            .unwrap(),
    );
    assert!(nits.contains("F2") && !nits.contains("| F1 |"), "{}", nits);

    // A version filter narrows; "-" lists findings with none.
    let v1 = text_of(
        handler
            .call_tool("findings", json!({ "version": "v1.0.x" }), &ctx)
            .await
            .unwrap(),
    );
    assert!(v1.contains("| F1 |") && !v1.contains("F2"), "{}", v1);
    let none = text_of(
        handler
            .call_tool("findings", json!({ "version": ["-"] }), &ctx)
            .await
            .unwrap(),
    );
    assert!(none.contains("F2") && !none.contains("| F1 |"), "{}", none);

    // A bad class is refused, and create makes no task with a bad grade.
    assert!(
        handler
            .call_tool(
                "grade",
                json!({ "worker_id": "orc8", "task": "F1", "class": "urgent" }),
                &ctx
            )
            .await
            .is_err()
    );
    assert!(
        handler
            .call_tool(
                "create",
                json!({ "id": "F3", "title": "x", "grade": { "effort": "huge" } }),
                &ctx
            )
            .await
            .is_err()
    );
    assert!(db.get_task("F3").unwrap().is_none());
}

/// G2: dealing a graded task to a seat of another set, or below its effort, warns but deals.
#[tokio::test]
async fn dealing_off_grade_warns() {
    let (_db, _notify, handler, ctx) = make_env();
    for (id, model, effort) in [
        ("orc8", "opus", "medium"),
        ("carbon1-x", "carbon", "low"),
        ("worker8-alpha", "opus", "high"),
    ] {
        handler
            .call_tool(
                "connect",
                json!({ "worker_id": id, "model": model, "effort": effort }),
                &ctx,
            )
            .await
            .unwrap();
    }
    for id in ["G-a", "G-b"] {
        handler
            .call_tool(
                "create",
                json!({ "id": id, "title": id, "grade": { "class": "soon", "set": "opus/neon", "effort": "high" } }),
                &ctx,
            )
            .await
            .unwrap();
    }
    let r = jv(handler
        .call_tool(
            "update",
            json!({ "worker_id": "orc8", "task": "G-a", "assignee": "carbon1-x" }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(r["status"], "assigned", "dealt anyway: {}", r);
    let w = r["grade_warnings"].to_string();
    assert!(
        w.contains("graded Opus / Neon but carbon1-x runs Fable / Carbon"),
        "{}",
        w
    );
    assert!(
        w.contains("graded high effort but carbon1-x runs at low"),
        "{}",
        w
    );

    let r = jv(handler
        .call_tool(
            "update",
            json!({ "worker_id": "orc8", "task": "G-b", "assignee": "worker8-alpha" }),
            &ctx,
        )
        .await
        .unwrap());
    assert!(r.get("grade_warnings").is_none(), "{}", r);
}

/// G1: a finding is never deleted, nor a parent holding one; closed findings stay, by date, and reopen.
#[tokio::test]
async fn findings_never_deleted_closed_by_date_and_reopened() {
    let (db, _notify, handler, ctx) = make_env();
    handler
        .call_tool("connect", json!({ "worker_id": "worker8-alpha" }), &ctx)
        .await
        .unwrap();
    handler
        .call_tool("create", json!({ "id": "P", "title": "Parent" }), &ctx)
        .await
        .unwrap();
    handler
        .call_tool(
            "create",
            json!({ "id": "D1", "title": "A regression", "parent": "P",
                    "grade": { "project": "task", "class": "release" } }),
            &ctx,
        )
        .await
        .unwrap();
    for (task, cascade) in [("D1", false), ("P", true)] {
        let err = handler
            .call_tool(
                "delete",
                json!({ "worker_id": "worker8-alpha", "task": task, "cascade": cascade, "force": true, "obliterate": true }),
                &ctx,
            )
            .await
            .expect_err("findings are never deleted");
        assert!(err.to_string().contains("never deleted"), "{}", err);
    }
    assert!(db.get_task("D1").unwrap().is_some());

    for status in ["working", "completed"] {
        handler
            .call_tool(
                "update",
                json!({ "worker_id": "worker8-alpha", "task": "D1", "status": status }),
                &ctx,
            )
            .await
            .unwrap();
    }
    let open = text_of(
        handler
            .call_tool("findings", json!({ "project": "task" }), &ctx)
            .await
            .unwrap(),
    );
    assert!(!open.contains("| D1 |"), "{}", open);
    let today = text_of(
        handler
            .call_tool(
                "findings",
                json!({ "project": "task", "closed_since": "today" }),
                &ctx,
            )
            .await
            .unwrap(),
    );
    assert!(
        today.contains("| D1 |") && today.contains("completed"),
        "{}",
        today
    );
    let yesterday = text_of(
        handler
            .call_tool(
                "findings",
                json!({ "project": "task", "closed_until": "yesterday" }),
                &ctx,
            )
            .await
            .unwrap(),
    );
    assert!(!yesterday.contains("| D1 |"), "{}", yesterday);

    // Reopened as a regression: open again, its grade kept.
    handler
        .call_tool(
            "update",
            json!({ "worker_id": "worker8-alpha", "task": "D1", "status": "pending", "reason": "regressed" }),
            &ctx,
        )
        .await
        .unwrap();
    let open = text_of(
        handler
            .call_tool("findings", json!({ "project": "task" }), &ctx)
            .await
            .unwrap(),
    );
    assert!(open.contains("| D1 | A regression | release |"), "{}", open);
}

/// N1: a scheduled notice goes out once at its time, as an ordinary notice; before then its seat sees nothing.
#[tokio::test]
async fn scheduled_notice_goes_once_at_its_time() {
    let (db, _notify, handler, ctx) = make_env();
    for id in ["orc8", "orc-alpha"] {
        handler
            .call_tool("connect", json!({ "worker_id": id }), &ctx)
            .await
            .unwrap();
    }
    let r = jv(handler
        .call_tool(
            "schedule_notice",
            json!({ "worker_id": "orc8", "to": "orc-alpha", "text": "03:00: start the ASan run", "at": "+90m" }),
            &ctx,
        )
        .await
        .unwrap());
    let id = r["scheduled"]["id"].as_i64().expect("an id");
    assert_eq!(r["scheduled"]["status"], "scheduled");
    let due = r["scheduled"]["due_at"].as_i64().unwrap();

    // Not yet due: nothing goes out.
    assert!(db.fire_due_notices(due - 1).unwrap().is_empty());
    assert!(notices_for(&db, "orc-alpha").is_empty());

    // Due: it goes once, from the seat that scheduled it.
    let fired = db.fire_due_notices(due + 1).unwrap();
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].sent_to, vec!["orc-alpha"]);
    assert!(!fired[0].late);
    assert_eq!(
        notices_for(&db, "orc-alpha"),
        vec!["03:00: start the ASan run"]
    );
    assert!(db.fire_due_notices(due + 60_000).unwrap().is_empty());
    assert_eq!(notices_for(&db, "orc-alpha").len(), 1);

    let n = db.get_scheduled_notice(id).unwrap().unwrap();
    assert_eq!(n.status, "sent");
    assert_eq!(n.sent_count, 1);
    assert_eq!(n.last_sent_to, Some(vec!["orc-alpha".to_string()]));

    // It is listed with all=true only; it cannot be cancelled once sent.
    let l = jv(handler
        .call_tool("scheduled_notices", json!({}), &ctx)
        .await
        .unwrap());
    assert_eq!(l["count"], 0);
    let l = jv(handler
        .call_tool("scheduled_notices", json!({ "all": true }), &ctx)
        .await
        .unwrap());
    assert_eq!(l["count"], 1);
    assert!(db.cancel_scheduled_notice(id).is_err());
}

/// N1: a daily notice goes out and moves to the same time next day; a cancelled one never goes; one due long
/// ago ( the server was down ) goes once, marked late.
#[tokio::test]
async fn scheduled_notice_daily_cancel_and_late() {
    let (db, _notify, handler, ctx) = make_env();
    handler
        .call_tool("connect", json!({ "worker_id": "orc-alpha" }), &ctx)
        .await
        .unwrap();
    let t0 = 1_800_000_000_000_i64;
    let to = vec!["orc-alpha".to_string()];

    let daily = db
        .schedule_notice(&to, &[], "orc8", "nightly", false, t0, Some("daily"))
        .unwrap();
    let fired = db.fire_due_notices(t0 + 1000).unwrap();
    assert_eq!(fired.len(), 1);
    let d = db.get_scheduled_notice(daily.id).unwrap().unwrap();
    assert_eq!(d.status, "scheduled", "a daily notice stays scheduled");
    assert_eq!(d.sent_count, 1);
    let step = d.due_at - t0;
    assert!(
        (23 * 3_600_000..=25 * 3_600_000).contains(&step),
        "next day, same local time: {} ms",
        step
    );
    db.cancel_scheduled_notice(daily.id).unwrap();
    assert!(db.fire_due_notices(d.due_at + 1000).unwrap().is_empty());
    assert_eq!(notices_for(&db, "orc-alpha"), vec!["nightly"]);

    let late = db
        .schedule_notice(&to, &[], "orc8", "wake", false, t0, None)
        .unwrap();
    let fired = db.fire_due_notices(t0 + 3_600_000).unwrap();
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].id, late.id);
    assert!(fired[0].late);
    let texts = notices_for(&db, "orc-alpha");
    assert!(
        texts[1].starts_with("wake ( due ")
            && texts[1].ends_with("sent late: the server was down )"),
        "{:?}",
        texts
    );

    // A past time is refused when scheduling through the tool.
    let err = handler
        .call_tool(
            "schedule_notice",
            json!({ "worker_id": "orc8", "to": "orc-alpha", "text": "x", "at": "2020-01-01 03:00" }),
            &ctx,
        )
        .await;
    assert!(
        err.is_err() || jv(err.unwrap()).to_string().contains("past"),
        "a past time is refused"
    );
}

/// F1: the owner's dashboard edits pin each edited field and record history graded_by "owner"; a session's grade leaves
/// pinned fields unchanged and names them while applying unpinned fields; unpinning lets sessions grade again.
#[tokio::test]
async fn finding_pins_stick_for_sessions_and_release_on_unpin() {
    let (db, _notify, handler, ctx) = make_env();
    handler
        .call_tool(
            "create",
            json!({
                "id": "FP1",
                "title": "Pin test finding",
                "worker_id": "carbon1-alpha",
                "grade": {
                    "project": "alpha",
                    "class": "soon",
                    "set": "opus/neon",
                    "effort": "medium",
                    "sanitizer": "asan"
                }
            }),
            &ctx,
        )
        .await
        .unwrap();

    // Dashboard edit sets class -> release and clears sanitizer -> "" (not set); both pin independently,
    // and a grading history row graded_by "owner" is recorded.
    let edited = db
        .grade_task_from_dashboard(
            "FP1",
            "owner",
            &task_graph_mcp::db::grades::GradeInput {
                class: Some("release".into()),
                sanitizer: Some(String::new()),
                ..Default::default()
            },
            &[],
        )
        .unwrap();
    assert_eq!(edited.grade.class.as_deref(), Some("release"));
    assert_eq!(edited.grade.sanitizer, None);
    assert_eq!(edited.grade.grade_set.as_deref(), Some("opus/neon"));
    assert_eq!(edited.grade.effort.as_deref(), Some("medium"));
    assert_eq!(edited.grade.graded_by, "owner");
    assert_eq!(edited.pinned, vec!["class", "sanitizer"]);

    let history = db.grade_history("FP1").unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].graded_by, "owner");
    assert_eq!(history[1].class.as_deref(), Some("release"));
    assert_eq!(history[1].sanitizer, None);

    // JSON findings output carries the pinned list.
    let listed = jv(handler
        .call_tool(
            "findings",
            json!({ "project": "alpha", "format": "json" }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(
        listed["findings"][0]["pinned"],
        json!(["class", "sanitizer"]),
        "{}",
        listed
    );

    // Session grades all four fields: pinned fields (class, sanitizer) are left alone and named in the reply,
    // while unpinned fields (set, effort) apply.
    let res = jv(handler
        .call_tool(
            "grade",
            json!({
                "worker_id": "orc8",
                "task": "FP1",
                "class": "nit",
                "set": "fable/carbon",
                "effort": "high",
                "sanitizer": "ubsan"
            }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(res["graded"]["class"], "release", "{}", res);
    assert!(res["graded"].get("sanitizer").is_none(), "{}", res);
    assert_eq!(res["graded"]["set"], "fable/carbon", "{}", res);
    assert_eq!(res["graded"]["effort"], "high", "{}", res);
    let pinned_notes = res["pinned"].as_array().expect("pinned notes");
    assert_eq!(pinned_notes.len(), 2, "{}", res);
    assert_eq!(
        pinned_notes[0],
        "class pinned by the owner ( release ), not changed"
    );
    assert_eq!(
        pinned_notes[1],
        "sanitizer pinned by the owner ( - ), not changed"
    );
    let history_after_partial = db.grade_history("FP1").unwrap();
    assert_eq!(history_after_partial.len(), 3);

    // Session attempting to change ONLY a pinned field leaves the grade and history untouched.
    let blocked = jv(handler
        .call_tool(
            "grade",
            json!({ "worker_id": "orc8", "task": "FP1", "class": "later" }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(blocked["graded"]["class"], "release", "{}", blocked);
    assert_eq!(
        blocked["pinned"],
        json!(["class pinned by the owner ( release ), not changed"])
    );
    assert_eq!(db.grade_history("FP1").unwrap().len(), 3);

    // Passing the same value as the pinned value is not a change, so no pinned notice.
    let same = jv(handler
        .call_tool(
            "grade",
            json!({ "worker_id": "orc8", "task": "FP1", "class": "release" }),
            &ctx,
        )
        .await
        .unwrap());
    assert!(same.get("pinned").is_none(), "{}", same);

    // Unpinning `class` from the dashboard releases only `class`; sessions can change `class` again,
    // while `sanitizer` stays pinned.
    let unpinned = db
        .grade_task_from_dashboard("FP1", "owner", &Default::default(), &["class".to_string()])
        .unwrap();
    assert_eq!(unpinned.pinned, vec!["sanitizer"]);

    let after_unpin = jv(handler
        .call_tool(
            "grade",
            json!({
                "worker_id": "orc8",
                "task": "FP1",
                "class": "soon",
                "sanitizer": "asan"
            }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(after_unpin["graded"]["class"], "soon", "{}", after_unpin);
    assert!(
        after_unpin["graded"].get("sanitizer").is_none(),
        "{}",
        after_unpin
    );
    assert_eq!(
        after_unpin["pinned"],
        json!(["sanitizer pinned by the owner ( - ), not changed"])
    );

    // Invalid grade values and unknown pin fields are rejected.
    assert!(
        db.grade_task_from_dashboard(
            "FP1",
            "owner",
            &task_graph_mcp::db::grades::GradeInput {
                class: Some("urgent".into()),
                ..Default::default()
            },
            &[],
        )
        .is_err()
    );
    assert!(
        db.grade_task_from_dashboard("FP1", "owner", &Default::default(), &["project".into()])
            .is_err()
    );
}

/// F2: project parts join with an underscore, never a dash; findings(project=...) matches `<p>_*` only;
/// V017 rewrites existing dashed project rows ( current and history ).
#[tokio::test]
async fn project_parts_require_underscore_and_v017_rewrites_dashes() {
    let (db, _notify, handler, ctx) = make_env();

    // Dashed project is refused on create ( naming the underscore form ) and makes no task.
    let err = handler
        .call_tool(
            "create",
            json!({
                "id": "FD-BAD",
                "title": "Bad dashed project",
                "grade": { "project": "alpha-docket", "class": "soon" }
            }),
            &ctx,
        )
        .await
        .expect_err("dashed project must be refused");
    assert_eq!(
        err.to_string(),
        "project 'alpha-docket' has a dash; join a part with an underscore: alpha_docket"
    );
    assert!(db.get_task("FD-BAD").unwrap().is_none());

    // Valid underscore sub-project and base project are accepted.
    handler
        .call_tool(
            "create",
            json!({
                "id": "FD-BASE",
                "title": "Base alpha finding",
                "grade": { "project": "alpha", "class": "release" }
            }),
            &ctx,
        )
        .await
        .unwrap();
    handler
        .call_tool(
            "create",
            json!({
                "id": "FD-SUB",
                "title": "Docket finding",
                "grade": { "project": "alpha_docket", "class": "soon" }
            }),
            &ctx,
        )
        .await
        .unwrap();

    // Dashed project is also refused on `grade` and dashboard grading.
    let err = handler
        .call_tool(
            "grade",
            json!({ "worker_id": "orc8", "task": "FD-BASE", "project": "alpha-ios" }),
            &ctx,
        )
        .await
        .expect_err("grade must refuse dashed project");
    assert!(
        err.to_string()
            .contains("project 'alpha-ios' has a dash; join a part with an underscore: alpha_ios"),
        "{}",
        err
    );
    let err = db
        .grade_task_from_dashboard(
            "FD-BASE",
            "owner",
            &task_graph_mcp::db::grades::GradeInput {
                project: Some("alpha-docket".into()),
                ..Default::default()
            },
            &[],
        )
        .expect_err("dashboard grade must refuse dashed project");
    assert!(
        err.to_string().contains(
            "project 'alpha-docket' has a dash; join a part with an underscore: alpha_docket"
        ),
        "{}",
        err
    );

    // Insert a legacy dashed finding (with two history rows) directly into SQLite to verify matching and V017.
    handler
        .call_tool(
            "create",
            json!({ "id": "FD-LEGACY", "title": "Legacy dashed row" }),
            &ctx,
        )
        .await
        .unwrap();
    db.with_conn(|conn| {
        let now = task_graph_mcp::db::now_ms();
        conn.execute(
            "INSERT INTO task_grades (task_id, project, class, graded_by, graded_at)
             VALUES ('FD-LEGACY', 'alpha-ios-v1', 'nit', 'reader', ?1)",
            rusqlite::params![now - 1000],
        )?;
        conn.execute(
            "INSERT INTO task_grades (task_id, project, class, graded_by, graded_at)
             VALUES ('FD-LEGACY', 'alpha-docket', 'soon', 'orc', ?1)",
            rusqlite::params![now],
        )?;
        Ok(())
    })
    .unwrap();

    // findings(project="alpha") lists alpha and alpha_docket, NOT the dashed row.
    let listed = jv(handler
        .call_tool(
            "findings",
            json!({ "project": "alpha", "format": "json" }),
            &ctx,
        )
        .await
        .unwrap());
    let ids: Vec<&str> = listed["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["task_id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"FD-BASE"), "{:?}", ids);
    assert!(ids.contains(&"FD-SUB"), "{:?}", ids);
    assert!(!ids.contains(&"FD-LEGACY"), "{:?}", ids);

    // Verify V017 is registered in migrations and rewrites dashed current + history rows to underscores.
    let has_v17: bool = db
        .with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM refinery_schema_history WHERE version = 17",
                [],
                |r| r.get(0),
            )?;
            Ok(count == 1)
        })
        .unwrap();
    assert!(has_v17, "V017 must be applied by open_in_memory");

    db.with_conn(|conn| {
        conn.execute_batch(include_str!("../migrations/V017__project_underscores.sql"))?;
        Ok(())
    })
    .unwrap();

    let hist = db.grade_history("FD-LEGACY").unwrap();
    assert_eq!(hist.len(), 2);
    assert_eq!(hist[0].project.as_deref(), Some("alpha_ios_v1"));
    assert_eq!(hist[1].project.as_deref(), Some("alpha_docket"));

    // Now findings(project="alpha") includes the migrated row too.
    let after = jv(handler
        .call_tool(
            "findings",
            json!({ "project": "alpha", "format": "json" }),
            &ctx,
        )
        .await
        .unwrap());
    let ids_after: Vec<&str> = after["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["task_id"].as_str().unwrap())
        .collect();
    assert!(ids_after.contains(&"FD-LEGACY"), "{:?}", ids_after);
}

/// Q-swap-message: a graceful swap's reply says "switching ... requested" ( not "switched" );
/// a forced swap says "switched".
#[tokio::test]
async fn graceful_swap_reply_says_requested_not_switched() {
    let (_db, _notify, handler, ctx) = make_env();

    for (wid, pool) in [("gem-q", "antigravity_gemini"), ("opus-q", "claude")] {
        handler
            .call_tool(
                "bind_worktree",
                json!({
                    "worker_id": wid,
                    "worktree": "buildbox:/srv/dv/q-slot",
                    "pool": pool
                }),
                &ctx,
            )
            .await
            .unwrap();
    }

    // Graceful swap (force=false): only requests hand-off.
    let graceful = jv(handler
        .call_tool(
            "swap_worktree",
            json!({
                "worktree": "buildbox:/srv/dv/q-slot",
                "to_worker": "opus-q",
                "force": false,
                "reason": "quota"
            }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(graceful["state"], "requested", "{}", graceful);
    let msg = graceful["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("switching") && msg.contains("requested") && !msg.contains("switched"),
        "graceful swap must say requested, not switched: {}",
        graceful
    );

    // Forced swap (force=true): actually switches immediately.
    let forced = jv(handler
        .call_tool(
            "swap_worktree",
            json!({
                "worktree": "buildbox:/srv/dv/q-slot",
                "to_worker": "opus-q",
                "force": true,
                "reason": "exhausted"
            }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(forced["state"], "completed", "{}", forced);
    let fmsg = forced["message"].as_str().unwrap_or("");
    assert!(
        fmsg.contains("switched") && !fmsg.contains("requested"),
        "forced swap must say switched: {}",
        forced
    );
}

/// task-NOTICE-DROP-1: a notice to a seat with no workers row ( mid-clear, restarting, evicted ) is held, the sender
/// is told so, and it goes out when the seat registers again: by its wait or my_task, or by connect.
#[tokio::test]
async fn notice_to_unregistered_seat_is_held_until_it_registers() {
    let (db, _notify, handler, ctx) = make_env();
    let (sent, held) = db
        .post_notice_held(&["ghost8-task".to_string()], &[], "orc8", "hand-off", false)
        .unwrap();
    assert!(sent.is_empty());
    assert_eq!(held, vec!["ghost8-task ( not connected )"]);
    assert!(notices_for(&db, "ghost8-task").is_empty());

    // Its wait ( or my_task ) registers it: the notice goes out, once.
    db.ensure_worker_registered("ghost8-task", None).unwrap();
    assert_eq!(notices_for(&db, "ghost8-task"), vec!["hand-off"]);
    db.ensure_worker_registered("ghost8-task", None).unwrap();
    assert_eq!(notices_for(&db, "ghost8-task").len(), 1);

    // By connect: returned and sent to the wait, even when the seat holds a task.
    db.post_notice_held(
        &["ghost9-task".to_string()],
        &[],
        "orc8",
        "stand down",
        false,
    )
    .unwrap();
    let c = jv(handler
        .call_tool("connect", json!({ "worker_id": "ghost9-task" }), &ctx)
        .await
        .unwrap());
    assert_eq!(c["notices"][0]["text"], "stand down", "{}", c);
    assert_eq!(notices_for(&db, "ghost9-task"), vec!["stand down"]);

    // A registered seat still gets it at once; except still applies to an absent one.
    let (sent, held) = db
        .post_notice_held(
            &["ghost9-task".to_string(), "ghost7-task".to_string()],
            &["ghost7-task".to_string()],
            "orc8",
            "x",
            false,
        )
        .unwrap();
    assert_eq!(sent.len(), 1);
    assert!(held.is_empty());
}

/// V021 ( David, 2026-12-19 ): a seat dropped for want of a heartbeat is remembered; a wait still running under its
/// name registers it again with its tags, says so, and gets the notices held for it. A disconnect forgets it, and its
/// wait then says loudly that it is not connected; a name that never joined stays silent.
#[tokio::test]
async fn a_dropped_seat_is_brought_back_by_its_wait_with_its_tags() {
    use task_graph_mcp::db::agents::SeatRevival;
    let (db, _notify, handler, ctx) = make_env();
    handler
        .call_tool(
            "connect",
            json!({ "worker_id": "orc8-mem", "tags": ["coordinator"] }),
            &ctx,
        )
        .await
        .unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let summary = db.cleanup_stale_workers(0, "pending").unwrap();
    assert!(summary.evicted_worker_ids.contains(&"orc8-mem".to_string()));
    assert!(db.get_worker("orc8-mem").unwrap().is_none());
    let (_, held) = db
        .post_notice_held(&["orc8-mem".to_string()], &[], "orc8", "night run", false)
        .unwrap();
    assert_eq!(held, vec!["orc8-mem ( not connected )"]);
    // Held ten minutes: it still goes out, said late.
    db.with_conn(|c| {
        c.execute(
            "UPDATE held_notices SET created_at = created_at - 600000 WHERE worker_id = 'orc8-mem'",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    let w = jv(handler
        .call_tool(
            "wait_for_events",
            json!({ "timeout_s": 1, "heartbeat_worker": "orc8-mem", "since_worker_event_id": 0 }),
            &ctx,
        )
        .await
        .unwrap());
    let lines = w["events"].to_string();
    assert!(lines.contains("[seat] orc8-mem had been dropped"), "{}", w);
    assert!(lines.contains("1 notice(s) held"), "{}", w);
    let back = db
        .get_worker("orc8-mem")
        .unwrap()
        .expect("registered again");
    assert_eq!(back.tags, vec!["coordinator".to_string()]);
    let got = notices_for(&db, "orc8-mem");
    assert_eq!(got.len(), 1);
    assert!(
        got[0].starts_with("night run ( sent ")
            && got[0].contains("held 10 min: you were not connected"),
        "{:?}",
        got
    );
    assert_eq!(db.revive_seat("orc8-mem").unwrap(), SeatRevival::Live);

    // Dropped again and back by my_task's registration, not a wait: its tags are kept there too.
    std::thread::sleep(Duration::from_millis(5));
    db.cleanup_stale_workers(0, "pending").unwrap();
    assert!(db.get_worker("orc8-mem").unwrap().is_none());
    db.ensure_worker_registered("orc8-mem", None).unwrap();
    assert_eq!(
        db.get_worker("orc8-mem").unwrap().unwrap().tags,
        vec!["coordinator".to_string()]
    );

    // A disconnect is meant: forgotten, and the wait says it must connect.
    handler
        .call_tool("disconnect", json!({ "worker_id": "orc8-mem" }), &ctx)
        .await
        .unwrap();
    assert_eq!(db.revive_seat("orc8-mem").unwrap(), SeatRevival::Unknown);
    let w = jv(handler
        .call_tool(
            "wait_for_events",
            json!({ "timeout_s": 1, "heartbeat_worker": "orc8-mem" }),
            &ctx,
        )
        .await
        .unwrap());
    assert!(
        w["events"]
            .to_string()
            .contains("orc8-mem is NOT CONNECTED"),
        "{}",
        w
    );

    // By connect too: a notice held ten minutes for the seat arrives said late.
    db.post_notice_held(&["orc8-mem".to_string()], &[], "orc8", "second run", false)
        .unwrap();
    db.with_conn(|c| {
        c.execute(
            "UPDATE held_notices SET created_at = created_at - 600000
             WHERE worker_id = 'orc8-mem' AND delivered_at IS NULL",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let c = jv(handler
        .call_tool("connect", json!({ "worker_id": "orc8-mem" }), &ctx)
        .await
        .unwrap());
    let t = c["notices"][0]["text"].as_str().unwrap_or("");
    assert!(
        t.starts_with("second run ( sent ") && t.contains("held 10 min: you were not connected"),
        "{}",
        c
    );

    // A name that never joined: nothing said.
    let w = jv(handler
        .call_tool(
            "wait_for_events",
            json!({ "timeout_s": 1, "heartbeat_worker": "never8-seat" }),
            &ctx,
        )
        .await
        .unwrap());
    assert!(!w["events"].to_string().contains("[seat]"), "{}", w);
}

/// A link a seat sent which its session no longer has is set right, whoever else is listed.
#[tokio::test]
async fn a_stale_claude_link_is_set_right() {
    let (db, _notify, handler, ctx) = make_env();
    let link = |n: &str| format!("https://claude.ai/code/session_{n}");
    let args = json!({ "worker_id": "opus8-qa", "remote_url": link("old") });
    handler.call_tool("connect", args, &ctx).await.unwrap();
    let live = std::collections::HashMap::from([
        ("opus8-qa".to_string(), link("new")),
        ("no seat".to_string(), link("other")),
    ]);
    use task_graph_mcp::remote_links::correct_links;
    assert_eq!(correct_links(&db, &live), vec!["opus8-qa".to_string()]);
    assert_eq!(db.worker_remote_urls().unwrap()["opus8-qa"], link("new"));
    assert!(correct_links(&db, &live).is_empty());
}

/// task-SEAT-QUESTION-1: a question on a seat's screen goes to its project's coordinators by notice and to the owner's
/// phone, with its link, once a question; again only when it shows another, or asks again after an answer.
#[tokio::test]
async fn a_question_on_a_seats_screen_reaches_its_coordinator_and_the_phone_once() {
    let (db, _notify, handler, ctx) = make_env();
    for (seat, tags) in [
        ("orc8-qa", json!(["coordinator"])),
        ("orc8-other", json!(["coordinator"])),
        ("neon8-qa", json!([])),
    ] {
        handler
            .call_tool("connect", json!({ "worker_id": seat, "tags": tags }), &ctx)
            .await
            .unwrap();
    }
    let sent = std::sync::Mutex::new(Vec::<(String, String, Option<String>)>::new());
    let ntfy = |t: &str, b: &str, c: Option<&str>| {
        sent.lock()
            .unwrap()
            .push((t.to_string(), b.to_string(), c.map(String::from)));
    };
    let link = "https://antigravity.google.com/r/abc-v2";
    let links = std::collections::HashMap::from([("neon8-qa".to_string(), link.to_string())]);
    let mut seen = std::collections::HashMap::new();
    let ask = |q: &str| std::collections::HashMap::from([("neon8-qa".to_string(), q.to_string())]);
    use task_graph_mcp::remote_links::alert_new_questions;

    let a = alert_new_questions(
        &db,
        &mut seen,
        &ask("Run this command? ls -la"),
        &links,
        "box",
        false,
        &ntfy,
    );
    assert_eq!(a.alerted.len(), 1);
    assert_eq!(a.alerted[0].2, vec!["orc8-qa".to_string()]);
    {
        let s = sent.lock().unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].0, "neon8-qa asks: Run this command? ls -la");
        assert!(s[0].1.contains(link), "{}", s[0].1);
        assert_eq!(s[0].2.as_deref(), Some(link));
    }
    let to_orc = notices_for(&db, "orc8-qa");
    assert_eq!(to_orc.len(), 1);
    assert!(to_orc[0].contains("Run this command? ls -la") && to_orc[0].contains(link));
    assert!(notices_for(&db, "orc8-other").is_empty());

    // A tmux session which is no seat: nobody is told.
    let probe = std::collections::HashMap::from([("probe".to_string(), "Go on?".to_string())]);
    let mut none_seen = std::collections::HashMap::new();
    let a = alert_new_questions(&db, &mut none_seen, &probe, &links, "box", false, &ntfy);
    assert!(a.alerted.is_empty() && sent.lock().unwrap().len() == 1);

    // The same question still shown: nothing more.
    let a = alert_new_questions(
        &db,
        &mut seen,
        &ask("Run this command? ls -la"),
        &links,
        "box",
        false,
        &ntfy,
    );
    assert!(a.alerted.is_empty());
    // Another question: told again.
    alert_new_questions(
        &db,
        &mut seen,
        &ask("Should the color be red or blue?"),
        &links,
        "box",
        false,
        &ntfy,
    );
    // Answered ( the screen asks nothing ), then the first question again: told again.
    let none = std::collections::HashMap::new();
    assert!(
        alert_new_questions(&db, &mut seen, &none, &links, "box", false, &ntfy)
            .alerted
            .is_empty()
    );
    alert_new_questions(
        &db,
        &mut seen,
        &ask("Run this command? ls -la"),
        &links,
        "box",
        false,
        &ntfy,
    );
    assert_eq!(sent.lock().unwrap().len(), 3);
    assert_eq!(notices_for(&db, "orc8-qa").len(), 3);

    // The phone kept for coordinators: a worker's question goes to its coordinator alone, a coordinator's rings.
    let mut seen = std::collections::HashMap::new();
    let both = std::collections::HashMap::from([
        ("neon8-qa".to_string(), "Sign in?".to_string()),
        ("orc8-qa".to_string(), "Allow it?".to_string()),
    ]);
    alert_new_questions(&db, &mut seen, &both, &links, "box", true, &ntfy);
    let s = sent.lock().unwrap();
    assert_eq!(s.len(), 4, "{s:?}");
    assert_eq!(s[3].0, "orc8-qa asks: Allow it?");
    assert_eq!(notices_for(&db, "orc8-qa").len(), 4);
}

/// task-SEAT-QUESTION-1: a seat on the full profile asks through task-graph too: `ask` attaches the question and
/// records the event a coordinator's wait wakes on.
#[tokio::test]
async fn ask_is_offered_on_the_full_profile() {
    let (db, _notify, handler, ctx) = make_env();
    assert!(handler.get_tools().iter().any(|t| t.name == "ask"));
    handler
        .call_tool("connect", json!({ "worker_id": "opus8-qa" }), &ctx)
        .await
        .unwrap();
    let t = jv(handler
        .call_tool(
            "create",
            json!({ "worker_id": "opus8-qa", "id": "qa-ask-1", "title": "x" }),
            &ctx,
        )
        .await
        .unwrap());
    let id = t["id"].as_str().unwrap_or("qa-ask-1").to_string();
    handler
        .call_tool(
            "claim",
            json!({ "worker_id": "opus8-qa", "task": id }),
            &ctx,
        )
        .await
        .unwrap();
    let r = jv(handler
        .call_tool(
            "ask",
            json!({ "worker_id": "opus8-qa", "task_id": id, "question": "Which table: workers or seats?" }),
            &ctx,
        )
        .await
        .unwrap());
    assert_eq!(r["ok"], true, "{}", r);
    let evs = db.get_sequence_events_since(0, 1000).unwrap_or_default();
    assert!(
        evs.iter()
            .any(|e| e.reason.as_deref() == Some("question: Which table: workers or seats?")),
        "no question event"
    );
}

/// `needs_supervisor` with no phone set up: the coordinator is told that nobody was reached, and so is the seat.
#[tokio::test]
async fn a_question_for_the_supervisor_which_reached_no_phone_says_so() {
    let (db, _notify, handler, ctx) = make_env();
    let seat = "sol8-qa";
    for (tool, args) in [
        ("connect", json!({ "worker_id": seat })),
        (
            "create",
            json!({ "worker_id": seat, "id": "qa-ask-3", "title": "x" }),
        ),
        ("claim", json!({ "worker_id": seat, "task": "qa-ask-3" })),
    ] {
        handler.call_tool(tool, args, &ctx).await.unwrap();
    }
    // By its old name too, which seats started on 2026-12-24 use.
    for (name, old) in [("needs_supervisor", false), ("needs_david", true)] {
        let mut args = json!({ "worker_id": seat, "task_id": "qa-ask-3", "question": "Sign in" });
        args[name] = json!(true);
        let r = jv(handler.call_tool("ask", args, &ctx).await.unwrap());
        assert_eq!(r["on_supervisors_phone"], false, "{r}");
        assert_eq!(r.get("on_davids_phone").is_some(), old, "{r}");
    }
    let evs = db.get_sequence_events_since(0, 1000).unwrap();
    assert!(evs.iter().any(|e| e.reason.as_deref().is_some_and(|r| {
        r.starts_with("question: ") && r.contains("NOT reached") && r.ends_with("Sign in")
    })));
}

/// A question wakes the coordinator whatever `status` the seat names with it: the one the task already has changes
/// nothing ( carbon1-linux-invalid, 2026-12-22: twenty questions attached, nobody told ), another is not watched.
#[tokio::test]
async fn a_question_wakes_the_coordinator_whatever_status_it_names() {
    let (db, _notify, handler, ctx) = make_env();
    for (tool, args) in [
        ("connect", json!({ "worker_id": "carbon8-qa" })),
        (
            "create",
            json!({ "worker_id": "carbon8-qa", "id": "qa-ask-2", "title": "x" }),
        ),
        (
            "claim",
            json!({ "worker_id": "carbon8-qa", "task": "qa-ask-2" }),
        ),
    ] {
        handler.call_tool(tool, args, &ctx).await.unwrap();
    }
    // Unchanged, moved to a state no wait watches, and moved to none ( the default ).
    for (n, status) in [Some("working"), Some("pending"), None].iter().enumerate() {
        let since = db
            .get_sequence_events_since(0, 1000)
            .unwrap()
            .last()
            .map_or(0, |e| e.id);
        let question = format!("question number {n}");
        let mut args =
            json!({ "worker_id": "carbon8-qa", "task_id": "qa-ask-2", "question": question });
        if let Some(s) = status {
            args["status"] = json!(s);
        }
        handler.call_tool("ask", args, &ctx).await.unwrap();
        let woke = jv(handler
            .call_tool(
                "wait_for_events",
                json!({ "since_id": since, "timeout_s": 0, "include_stale": false }),
                &ctx,
            )
            .await
            .unwrap());
        assert!(
            woke["events"].to_string().contains(&question),
            "status {status:?} woke nobody: {woke}"
        );
    }
}

#[tokio::test]
async fn a_seat_standing_by_takes_the_tree_once_its_holder_has_left() {
    let (db, _notify, handler, ctx) = make_env();
    let bind = |seat: &str| json!({ "worker_id": seat, "worktree": "box:/srv/t1" });
    for (tool, args) in [
        ("bind_worktree", bind("old-1")),
        ("bind_worktree", bind("new-1")),
        ("create", json!({ "id": "t-1", "title": "Dealt" })),
        (
            "update",
            json!({ "worker_id": "orc-a", "task": "t-1", "assignee": "new-1" }),
        ),
    ] {
        handler.call_tool(tool, args, &ctx).await.unwrap();
    }
    let mine = || async {
        worker::call_tool(&handler, "my_task", json!({ "worker_id": "new-1" })).unwrap()
    };
    let held = mine().await;
    assert_eq!(held["worktree_status"], "standby", "{held}");
    assert_eq!(held["active_holder"], "old-1", "{held}");

    db.unregister_worker("old-1", "pending").unwrap();
    let got = mine().await;
    assert_eq!(got["task"]["id"], "t-1", "{got}");
    assert!(db.check_worker_write_fence("new-1").is_ok());
    // Another seat bound to it now stands by as before.
    handler
        .call_tool("bind_worktree", bind("third-1"), &ctx)
        .await
        .unwrap();
    assert!(db.check_worker_write_fence("third-1").is_err());
}
