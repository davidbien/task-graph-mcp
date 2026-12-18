//! Integration tests for the `wait_for_events` long-poll tool.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use task_graph_mcp::config::workflows::WorkflowsConfig;
use task_graph_mcp::config::{
    AppConfig, AttachmentsConfig, AutoAdvanceConfig, DependenciesConfig, FeedbackConfig, IdsConfig,
    PhasesConfig, Prompts, ServerPaths, StatesConfig, TagsConfig,
};
use task_graph_mcp::db::Database;
use task_graph_mcp::format::OutputFormat;
use task_graph_mcp::logging::Logger;
use task_graph_mcp::paths::PathMapper;
use task_graph_mcp::tools::{ToolContext, ToolHandler};
use tokio::sync::Notify;

fn make_handler() -> (Arc<Database>, Arc<Notify>, Arc<ToolHandler>, ToolContext) {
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
        .with_event_notify(Arc::clone(&notify)),
    );
    let ctx = ToolContext::new(Logger::new());
    (db, notify, handler, ctx)
}

async fn call_json(handler: &ToolHandler, ctx: &ToolContext, name: &str, args: Value) -> Value {
    let res = handler
        .call_tool(name, args, ctx)
        .await
        .unwrap_or_else(|e| panic!("tool {} failed: {}", name, e));
    serde_json::from_str(&res.into_string()).expect("valid json response")
}

#[tokio::test]
async fn timeout_zero_returns_empty_with_current_cursor() {
    let (_db, _notify, handler, ctx) = make_handler();

    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t1", "title": "Initial task" }),
    )
    .await;

    // Omit since_id -> starts from current max, immediate drain returns empty.
    let res = call_json(&handler, &ctx, "wait_for_events", json!({ "timeout_s": 0 })).await;
    assert_eq!(res["timed_out"], true);
    assert_eq!(res["events"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn catch_up_filters_states_and_includes_commit_and_reason() {
    let (db, _notify, handler, ctx) = make_handler();

    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w2" })).await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t1", "title": "One" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t2", "title": "Two" }),
    )
    .await;

    let start_cursor = db.get_max_sequence_id().unwrap();

    call_json(
        &handler,
        &ctx,
        "claim",
        json!({ "worker_id": "w1", "task": "t1" }),
    )
    .await;
    db.add_attachment(
        "t1",
        "commit".to_string(),
        "head".to_string(),
        "abc123456789deadbeef".to_string(),
        None,
        None,
    )
    .unwrap();
    call_json(
        &handler,
        &ctx,
        "update",
        json!({
            "worker_id": "w1",
            "task": "t1",
            "status": "completed",
            "reason": "all tests green"
        }),
    )
    .await;

    call_json(
        &handler,
        &ctx,
        "claim",
        json!({ "worker_id": "w2", "task": "t2" }),
    )
    .await;

    // Default states = ["completed", "failed", "consult"], so "working" claims are skipped.
    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start_cursor, "timeout_s": 0 }),
    )
    .await;
    assert_eq!(res["timed_out"], false);
    let events = res["events"].as_array().unwrap();
    assert_eq!(
        events.len(),
        1,
        "expected only t1 completed, got {:?}",
        events
    );
    let line = events[0].as_str().unwrap();
    assert!(line.contains("t1 completed by w1"), "line={}", line);
    assert!(line.contains("commit abc123456789"), "line={}", line);
    assert!(line.contains("all tests green"), "line={}", line);

    // Next drain with returned cursor returns nothing.
    let next_cursor = res["cursor"].as_i64().unwrap();
    let res2 = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": next_cursor, "timeout_s": 0 }),
    )
    .await;
    assert_eq!(res2["timed_out"], true);

    // Wildcard + worker_ids filter returns only w2's claim.
    let res_all = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({
            "since_id": start_cursor,
            "timeout_s": 0,
            "states": ["*"],
            "worker_ids": ["w2"]
        }),
    )
    .await;
    let w2_events = res_all["events"].as_array().unwrap();
    assert_eq!(w2_events.len(), 1, "got {:?}", w2_events);
    assert!(w2_events[0].as_str().unwrap().contains("t2 working by w2"));
}

#[tokio::test]
async fn wakes_immediately_on_notify() {
    let (db, notify, handler, ctx) = make_handler();

    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t1", "title": "Async" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "claim",
        json!({ "worker_id": "w1", "task": "t1" }),
    )
    .await;

    let start_cursor = db.get_max_sequence_id().unwrap();
    let h_spawn = Arc::clone(&handler);
    let n_spawn = Arc::clone(&notify);

    let start = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let ctx_spawn = ToolContext::new(Logger::new());
        call_json(
            &h_spawn,
            &ctx_spawn,
            "update",
            json!({ "worker_id": "w1", "task": "t1", "status": "failed", "reason": "boom" }),
        )
        .await;
        n_spawn.notify_waiters();
    });

    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start_cursor, "timeout_s": 10 }),
    )
    .await;
    let elapsed = start.elapsed();

    assert_eq!(res["timed_out"], false);
    assert!(
        elapsed < Duration::from_secs(2),
        "expected prompt wakeup via Notify, took {:?}",
        elapsed
    );
    let line = res["events"][0].as_str().unwrap();
    assert!(line.contains("t1 failed by w1"), "line={}", line);
    assert!(line.contains("boom"), "line={}", line);
}

#[tokio::test]
async fn reports_stale_worker_release() {
    let (db, _notify, handler, ctx) = make_handler();

    call_json(&handler, &ctx, "connect", json!({ "worker_id": "ghost" })).await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t-stale", "title": "Stuck" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "claim",
        json!({ "worker_id": "ghost", "task": "t-stale" }),
    )
    .await;

    // Backdate ghost's heartbeat to 10 minutes ago.
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE workers SET last_heartbeat = last_heartbeat - 600000 WHERE id = 'ghost'",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    let start_cursor = db.get_max_sequence_id().unwrap();
    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({
            "since_id": start_cursor,
            "timeout_s": 0,
            "include_stale": true,
            "stale_timeout_s": 60
        }),
    )
    .await;

    assert_eq!(res["timed_out"], false, "res={}", res);
    let line = res["events"][0].as_str().unwrap();
    assert!(
        line.contains("t-stale stale_release (was ghost)"),
        "line={}",
        line
    );
}

#[tokio::test]
async fn reports_idle_stale_worker_without_tasks() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "idle-ghost" }),
    )
    .await;
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE workers SET last_heartbeat = last_heartbeat - 600000 WHERE id = 'idle-ghost'",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "timeout_s": 0, "include_stale": true, "stale_timeout_s": 60 }),
    )
    .await;
    assert_eq!(res["timed_out"], false, "res={}", res);
    assert_eq!(res["events"][0], "worker idle-ghost went stale");
}

#[tokio::test]
async fn wakes_on_directive_and_respects_include_directives() {
    use task_graph_mcp::db::directives::DirectiveInput;

    let (db, notify, handler, ctx) = make_handler();
    let db_spawn = Arc::clone(&db);
    let n_spawn = Arc::clone(&notify);

    let start = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        db_spawn
            .set_directive(&DirectiveInput {
                target: "*".into(),
                pool: "antigravity_gemini".into(),
                action: "STAND_DOWN".into(),
                reason: Some("quota empty".into()),
                until: None,
                switch_to: None,
            })
            .unwrap();
        n_spawn.notify_waiters();
    });

    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_directive_id": 0, "timeout_s": 10 }),
    )
    .await;
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(res["timed_out"], false, "res={}", res);
    let line = res["events"][0].as_str().unwrap();
    assert!(line.contains("directive STAND_DOWN"), "line={}", line);
    assert!(line.contains("antigravity_gemini"), "line={}", line);
    let dir_cursor = res["directive_cursor"].as_i64().unwrap();
    assert!(dir_cursor >= 1);

    // With include_directives: false, even since_directive_id=0 skips directives.
    let res_off = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_directive_id": 0, "include_directives": false, "timeout_s": 0 }),
    )
    .await;
    assert_eq!(res_off["timed_out"], true, "res_off={}", res_off);
}

/// T3 ( 2026-12-17 ): dealing a task to a seat never woke that seat's own wait. A seat's wait ( `worker_ids`,
/// default states ) now wakes on a task assigned to it; a wait with no seats ( the coordinator's `--all` ) does not.
#[tokio::test]
async fn seat_wait_wakes_on_a_task_dealt_to_it_and_all_wait_does_not() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "orc" })).await;
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "seat1" })).await;
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "seat2" })).await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t1", "title": "One" }),
    )
    .await;
    let start = db.get_max_sequence_id().unwrap();
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "orc", "task": "t1", "assignee": "seat1" }),
    )
    .await;

    let wait = |ids: Option<Vec<&str>>| {
        let mut args = json!({ "since_id": start, "timeout_s": 0 });
        if let Some(ids) = ids {
            args["worker_ids"] = json!(ids);
        }
        call_json(&handler, &ctx, "wait_for_events", args)
    };
    let mine = wait(Some(vec!["seat1"])).await;
    let ev = mine["events"].as_array().unwrap();
    assert_eq!(ev.len(), 1, "seat1 should wake on its deal: {:?}", ev);
    assert!(ev[0].as_str().unwrap().contains("t1 assigned"), "{:?}", ev);

    let other = wait(Some(vec!["seat2"])).await;
    assert_eq!(
        other["timed_out"], true,
        "another seat is not woken: {:?}",
        other
    );
    let all = wait(None).await;
    assert_eq!(
        all["timed_out"], true,
        "the coordinator's own deal does not wake it: {:?}",
        all
    );
}

#[tokio::test]
async fn completion_wake_line_keeps_multiline_note_and_marks_truncation() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t-multi", "title": "Multi" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "claim",
        json!({ "worker_id": "w1", "task": "t-multi" }),
    )
    .await;

    let start = db.get_max_sequence_id().unwrap();
    call_json(
        &handler,
        &ctx,
        "update",
        json!({
            "worker_id": "w1",
            "task": "t-multi",
            "status": "completed",
            "reason": "date: today\nuname -n: host1"
        }),
    )
    .await;

    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start, "timeout_s": 0 }),
    )
    .await;
    let line = res["events"][0].as_str().unwrap();
    assert!(
        line.contains("date: today"),
        "missing first line: {:?}",
        line
    );
    assert!(
        line.contains("uname -n: host1"),
        "missing second line: {:?}",
        line
    );

    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t-long", "title": "Long" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "claim",
        json!({ "worker_id": "w1", "task": "t-long" }),
    )
    .await;
    let start2 = db.get_max_sequence_id().unwrap();
    let long_note = "x".repeat(3000);
    call_json(
        &handler,
        &ctx,
        "update",
        json!({
            "worker_id": "w1",
            "task": "t-long",
            "status": "completed",
            "reason": long_note
        }),
    )
    .await;
    let res2 = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start2, "timeout_s": 0 }),
    )
    .await;
    let line2 = res2["events"][0].as_str().unwrap();
    assert!(
        line2.len() < 3000,
        "expected truncation, len={}",
        line2.len()
    );
    assert!(
        line2.contains("truncated"),
        "expected explicit truncation marker: {:?}",
        &line2[line2.len().saturating_sub(80)..]
    );
}

#[tokio::test]
async fn get_and_task_history_show_completion_note() {
    let (_db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t-note", "title": "Note" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "claim",
        json!({ "worker_id": "w1", "task": "t-note" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "update",
        json!({
            "worker_id": "w1",
            "task": "t-note",
            "status": "completed",
            "reason": "date: today\nuname -n: host1"
        }),
    )
    .await;

    let got_json = call_json(
        &handler,
        &ctx,
        "get",
        json!({ "task": "t-note", "format": "json" }),
    )
    .await;
    assert_eq!(
        got_json["completion_note"].as_str(),
        Some("date: today\nuname -n: host1"),
        "get json missing completion_note: {}",
        got_json
    );

    let got_md = handler
        .call_tool(
            "get",
            json!({ "task": "t-note", "format": "markdown" }),
            &ctx,
        )
        .await
        .unwrap()
        .into_string();
    assert!(got_md.contains("date: today"), "get md: {}", got_md);
    assert!(got_md.contains("uname -n: host1"), "get md: {}", got_md);

    let hist_md = handler
        .call_tool(
            "task_history",
            json!({ "task": "t-note", "format": "markdown" }),
            &ctx,
        )
        .await
        .unwrap()
        .into_string();
    assert!(
        hist_md.contains("date: today"),
        "task_history md: {}",
        hist_md
    );
    assert!(
        hist_md.contains("uname -n: host1"),
        "task_history md: {}",
        hist_md
    );
}

#[tokio::test]
async fn completed_row_in_history_and_dashboard_names_worker() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "id": "t-agent", "title": "Agent" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "claim",
        json!({ "worker_id": "w1", "task": "t-agent" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "update",
        json!({
            "worker_id": "w1",
            "task": "t-agent",
            "status": "completed",
            "reason": "done"
        }),
    )
    .await;

    let hist = db.get_task_state_history("t-agent").unwrap();
    let completed = hist
        .iter()
        .rev()
        .find(|e| e.status.as_deref() == Some("completed"))
        .expect("completed row must exist");
    assert_eq!(completed.worker_id.as_deref(), Some("w1"));

    let hist_md = handler
        .call_tool(
            "task_history",
            json!({ "task": "t-agent", "format": "markdown" }),
            &ctx,
        )
        .await
        .unwrap()
        .into_string();
    let completed_line = hist_md
        .lines()
        .find(|l| l.contains("| completed |"))
        .expect("completed row in markdown");
    assert!(
        completed_line.contains("| w1 |"),
        "completed row missing agent: {}",
        completed_line
    );
}
