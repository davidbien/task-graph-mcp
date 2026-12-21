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
    // task-NO-TRUNCATE-1: a report arrives whole, every character, never cut.
    assert!(
        line2.ends_with(long_note.trim()),
        "the report was cut: {:?}",
        &line2[line2.len().saturating_sub(80)..]
    );
    assert!(!line2.contains("truncated") && !line2.contains('\u{2026}'));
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

/// A `report` attached to a task already past `working` ( a late addendum ) wakes the coordinator's wait, as a
/// state change does ( David, 2026-12-20: invalid-APP-CLOUDTEST-MAC's second report woke no one ). The seat's own
/// wait is not woken by its own report; another attachment type wakes no one.
#[tokio::test]
async fn report_attachment_wakes_the_coordinator_not_the_seat() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "seat1" })).await;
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
        "update",
        json!({ "worker_id": "seat1", "task": "t1", "status": "working" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "seat1", "task": "t1", "status": "completed", "force": true }),
    )
    .await;
    let start = db.get_max_sequence_id().unwrap();

    call_json(
        &handler,
        &ctx,
        "attach",
        json!({ "agent": "seat1", "task": "t1", "type": "note", "content": "a note" }),
    )
    .await;
    let all = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start, "timeout_s": 0 }),
    )
    .await;
    assert_eq!(all["timed_out"], true, "a note wakes no one: {:?}", all);

    call_json(
        &handler,
        &ctx,
        "attach",
        json!({ "agent": "seat1", "task": "t1", "type": "report", "name": "addendum", "content": "more found" }),
    )
    .await;
    let all = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start, "timeout_s": 0 }),
    )
    .await;
    let ev = all["events"].as_array().unwrap();
    assert_eq!(ev.len(), 1, "the coordinator wakes once: {:?}", ev);
    let line = ev[0].as_str().unwrap();
    assert!(
        line.contains("t1 report attached: addendum by seat1"),
        "{}",
        line
    );

    let mine = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start, "timeout_s": 0, "worker_ids": ["seat1"] }),
    )
    .await;
    assert_eq!(
        mine["timed_out"], true,
        "the seat is not woken by its own report: {:?}",
        mine
    );
}

/// Cursors now, so a following wait sees only what happens after this call.
async fn cursors_now(handler: &ToolHandler, ctx: &ToolContext) -> Value {
    let res = call_json(handler, ctx, "wait_for_events", json!({ "timeout_s": 0 })).await;
    json!({
        "since_id": res["cursor"],
        "since_directive_id": res["directive_cursor"],
        "since_worker_event_id": res["worker_event_cursor"],
    })
}

/// An --all wait ( no worker_ids ) from `since`, draining at once, with extra args merged in.
async fn all_wait(handler: &ToolHandler, ctx: &ToolContext, since: &Value, extra: Value) -> Value {
    let mut args = since.clone();
    args["timeout_s"] = json!(0);
    args["include_stale"] = json!(false);
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    call_json(handler, ctx, "wait_for_events", args).await
}

fn joined_lines(res: &Value) -> Vec<String> {
    res["events"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|l| l.contains(" joined"))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn all_wait_hears_a_fresh_seat_join_once_with_its_profile() {
    let (_db, _notify, handler, ctx) = make_handler();
    let since = cursors_now(&handler, &ctx).await;
    call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "carbon1-x", "tags": ["code"], "model": "gemini-4-carbon", "effort": "high" }),
    )
    .await;

    let res = all_wait(&handler, &ctx, &since, json!({})).await;
    let joins = joined_lines(&res);
    assert_eq!(joins.len(), 1, "res={}", res);
    let line = &joins[0];
    assert!(line.starts_with("[J#"), "line={}", line);
    assert!(line.contains("worker carbon1-x joined"), "line={}", line);
    assert!(line.contains("model=gemini-4-carbon"), "line={}", line);
    assert!(line.contains("effort=high"), "line={}", line);
    assert!(line.contains("tags=code"), "line={}", line);
}

#[tokio::test]
async fn force_reconnect_of_a_live_seat_is_not_a_join() {
    let (_db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    let since = cursors_now(&handler, &ctx).await;
    call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "w1", "force": true }),
    )
    .await;

    let res = all_wait(&handler, &ctx, &since, json!({})).await;
    assert!(joined_lines(&res).is_empty(), "res={}", res);
    assert_eq!(res["timed_out"], true, "res={}", res);
}

#[tokio::test]
async fn reconnect_after_stale_eviction_is_a_join() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE workers SET last_heartbeat = last_heartbeat - 600000 WHERE id = 'w1'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    // This wait's stale check evicts w1 ( its row is deleted ).
    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "timeout_s": 0, "include_stale": true, "stale_timeout_s": 60 }),
    )
    .await;
    assert_eq!(res["events"][0], "worker w1 went stale", "res={}", res);

    let since = cursors_now(&handler, &ctx).await;
    call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "w1", "force": true }),
    )
    .await;
    let res = all_wait(&handler, &ctx, &since, json!({})).await;
    let joins = joined_lines(&res);
    assert_eq!(joins.len(), 1, "res={}", res);
    assert!(joins[0].contains("worker w1 joined"), "res={}", res);
}

/// A seat kept registered ( e.g. bound to its tree as standby, so never evicted ) that went down and
/// reconnects - as after a reboot - has joined.
#[tokio::test]
async fn force_reconnect_of_a_down_seat_is_a_join() {
    let (db, _notify, handler, ctx) = make_handler();
    // w1 holds the tree; w2 is its standby, which the stale check never evicts.
    for w in ["w1", "w2"] {
        call_json(&handler, &ctx, "connect", json!({ "worker_id": w })).await;
        call_json(
            &handler,
            &ctx,
            "bind_worktree",
            json!({ "worker_id": w, "worktree": "box:/src/a" }),
        )
        .await;
    }
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE workers SET last_heartbeat = last_heartbeat - 600000 WHERE id = 'w2'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let since = cursors_now(&handler, &ctx).await;
    assert!(
        db.get_worker("w2").unwrap().is_some(),
        "the standby seat must still be registered"
    );
    call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "w2", "force": true }),
    )
    .await;
    let res = all_wait(&handler, &ctx, &since, json!({})).await;
    let joins = joined_lines(&res);
    assert_eq!(joins.len(), 1, "res={}", res);
    assert!(joins[0].contains("worker w2 joined"), "res={}", res);
}

#[tokio::test]
async fn include_joins_false_hears_no_join() {
    let (_db, _notify, handler, ctx) = make_handler();
    let since = cursors_now(&handler, &ctx).await;
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;

    let res = all_wait(&handler, &ctx, &since, json!({ "include_joins": false })).await;
    assert!(joined_lines(&res).is_empty(), "res={}", res);
    assert_eq!(res["timed_out"], true, "res={}", res);
}

#[tokio::test]
async fn a_seat_never_hears_its_own_join() {
    let (_db, _notify, handler, ctx) = make_handler();
    let since = cursors_now(&handler, &ctx).await;
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;

    // The seat's own wait ( worker_ids ) gets no joins.
    let res = all_wait(&handler, &ctx, &since, json!({ "worker_ids": ["w1"] })).await;
    assert!(joined_lines(&res).is_empty(), "res={}", res);
    // An --all wait made as w1 ( seat / heartbeat_worker ) does not hear w1 join.
    let res = all_wait(&handler, &ctx, &since, json!({ "seat": "w1" })).await;
    assert!(joined_lines(&res).is_empty(), "res={}", res);
    let res = all_wait(&handler, &ctx, &since, json!({ "heartbeat_worker": "w1" })).await;
    assert!(joined_lines(&res).is_empty(), "res={}", res);
    // Another seat's --all wait does.
    let res = all_wait(&handler, &ctx, &since, json!({ "seat": "coord" })).await;
    assert_eq!(joined_lines(&res).len(), 1, "res={}", res);
}

#[tokio::test]
async fn bind_after_connect_adds_no_second_join_and_a_bind_only_seat_joins_with_its_tree() {
    let (_db, _notify, handler, ctx) = make_handler();
    let since = cursors_now(&handler, &ctx).await;
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    call_json(
        &handler,
        &ctx,
        "bind_worktree",
        json!({ "worker_id": "w1", "worktree": "box:/src/a", "project": "proj" }),
    )
    .await;
    // A seat first seen by its bind joins once, with its tree and project.
    call_json(
        &handler,
        &ctx,
        "bind_worktree",
        json!({ "worker_id": "w2", "worktree": "box:/src/a", "model_kind": "opus", "pool": "claude" }),
    )
    .await;

    let res = all_wait(&handler, &ctx, &since, json!({})).await;
    let joins = joined_lines(&res);
    assert_eq!(joins.len(), 2, "res={}", res);
    assert!(joins[0].contains("worker w1 joined"), "res={}", res);
    assert!(!joins[0].contains("worktree="), "res={}", res);
    assert!(joins[1].contains("worker w2 joined"), "res={}", res);
    assert!(joins[1].contains("model=opus"), "res={}", res);
    assert!(joins[1].contains("worktree=box:/src/a"), "res={}", res);
    assert!(joins[1].contains("project=proj"), "res={}", res);
}

/// task-REASSIGN-1: moving an `assigned` task to another seat ( assigned -> assigned ) must
/// write an event in the new seat's name, or its wait never wakes.
#[tokio::test]
async fn reassigning_an_assigned_task_wakes_the_new_seat() {
    let (db, _notify, handler, ctx) = make_handler();
    for w in ["orc", "seatA", "seatB"] {
        call_json(&handler, &ctx, "connect", json!({ "worker_id": w })).await;
    }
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
        "update",
        json!({ "worker_id": "orc", "task": "t1", "assignee": "seatA" }),
    )
    .await;
    let start = db.get_max_sequence_id().unwrap();
    let moved = call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "orc", "task": "t1", "assignee": "seatB", "force": true }),
    )
    .await;
    assert_eq!(moved["worker_id"], "seatB", "moved={}", moved);

    let b = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start, "timeout_s": 0, "worker_ids": ["seatB"] }),
    )
    .await;
    let ev = b["events"].as_array().unwrap();
    assert_eq!(ev.len(), 1, "seatB should wake on the reassignment: {}", b);
    assert!(ev[0].as_str().unwrap().contains("t1 assigned"), "{}", b);

    let a = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start, "timeout_s": 0, "worker_ids": ["seatA"] }),
    )
    .await;
    assert_eq!(a["timed_out"], true, "seatA is not woken: {}", a);

    // Re-dealing to the same seat is not a move: no new event.
    let again = db.get_max_sequence_id().unwrap();
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "orc", "task": "t1", "assignee": "seatB", "force": true }),
    )
    .await;
    assert_eq!(db.get_max_sequence_id().unwrap(), again);
}

/// task-REASSIGN-1: a forced reconnect that gives no tags keeps the seat's stored tags
/// ( a Gemini seat reconnecting bare dropped out of list_agents(tags=[...]) ).
#[tokio::test]
async fn force_reconnect_without_tags_keeps_stored_tags() {
    let (_db, _notify, handler, ctx) = make_handler();
    call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "w1", "tags": ["worker", "invalid"] }),
    )
    .await;
    let re = call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "w1", "force": true }),
    )
    .await;
    assert_eq!(re["tags"], json!(["worker", "invalid"]), "re={}", re);

    // Tags given on a reconnect still replace the stored ones, [] included.
    let re2 = call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "w1", "force": true, "tags": ["worker"] }),
    )
    .await;
    assert_eq!(re2["tags"], json!(["worker"]), "re2={}", re2);
    let re3 = call_json(
        &handler,
        &ctx,
        "connect",
        json!({ "worker_id": "w1", "force": true, "tags": [] }),
    )
    .await;
    assert_eq!(re3["tags"], json!([]), "re3={}", re3);
}

/// task-GATES-1: a seat putting a finding in test is its report: a default wait wakes on it, naming the seat.
#[tokio::test]
async fn default_wait_wakes_when_a_seat_puts_a_task_in_testing() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "seat1" })).await;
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
        "update",
        json!({ "worker_id": "seat1", "task": "t1", "status": "working" }),
    )
    .await;
    let start = db.get_max_sequence_id().unwrap();
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "seat1", "task": "t1", "status": "testing", "reason": "unit passed; asan pending" }),
    )
    .await;
    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": start, "timeout_s": 0 }),
    )
    .await;
    let ev = res["events"].as_array().unwrap();
    assert_eq!(ev.len(), 1, "res={}", res);
    let line = ev[0].as_str().unwrap();
    assert!(line.contains("t1 testing by seat1"), "{}", line);
    assert!(line.contains("asan pending"), "{}", line);
}

/// task-NO-TRUNCATE-1: a long notice and a long many-line report reach a wait whole, every character.
#[tokio::test]
async fn long_notices_and_reports_arrive_whole() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    let report: String = (0..60)
        .map(|i| {
            format!(
                "line {i}: {} \u{2014} '<ubl:Invoice xmlns:ubl=\"x\">'\n",
                "y".repeat(80)
            )
        })
        .collect();
    let report = report.trim().to_string();

    let since = cursors_now(&handler, &ctx).await;
    db.post_notice(&["w1".to_string()], &[], "orc", &report)
        .unwrap();
    let res = all_wait(&handler, &ctx, &since, json!({})).await;
    let all = res["events"].to_string();
    let events: Vec<String> = res["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap().to_string())
        .collect();
    assert!(
        events.iter().any(|e| e.ends_with(&report)),
        "notice cut: {}",
        &all[..all.len().min(300)]
    );

    call_json(
        &handler,
        &ctx,
        "create",
        json!({ "worker_id": "w1", "id": "t-many", "title": "t" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "w1", "task": "t-many", "status": "working" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "w1", "task": "t-many", "status": "completed", "reason": report }),
    )
    .await;
    let res = call_json(
        &handler,
        &ctx,
        "wait_for_events",
        json!({ "since_id": 0, "timeout_s": 0, "limit": 200 }),
    )
    .await;
    assert!(
        res["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap().ends_with(&report)),
        "report cut"
    );
}

/// The dashboard's task list with no filter shows every task, of any status. `priority` is a
/// TEXT column: read as a number without a cast, every row failed and the list showed nothing.
#[tokio::test]
async fn dashboard_task_list_with_no_filter_shows_every_task() {
    let (db, _notify, handler, ctx) = make_handler();
    call_json(&handler, &ctx, "connect", json!({ "worker_id": "w1" })).await;
    for (id, prio) in [("t-a", 3), ("t-b", 9), ("t-c", 5)] {
        call_json(
            &handler,
            &ctx,
            "create",
            json!({ "worker_id": "w1", "id": id, "title": id, "priority": prio }),
        )
        .await;
    }
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "w1", "task": "t-c", "status": "working" }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "w1", "task": "t-c", "status": "completed" }),
    )
    .await;
    let q = task_graph_mcp::db::dashboard::TaskListQuery {
        sort_by: "priority".into(),
        sort_order: "desc".into(),
        page: 1,
        limit: 100,
        ..Default::default()
    };
    let r = db.query_tasks(&q).unwrap();
    assert_eq!(r.total, 3);
    let ids: Vec<&str> = r.tasks.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, vec!["t-b", "t-c", "t-a"], "every task, by priority");

    // Only tasks in work: the one working.
    call_json(
        &handler,
        &ctx,
        "update",
        json!({ "worker_id": "w1", "task": "t-a", "status": "working" }),
    )
    .await;
    let q = task_graph_mcp::db::dashboard::TaskListQuery {
        timed_filter: Some(true),
        timed_states: vec!["working".into(), "assigned".into()],
        ..q
    };
    let r = db.query_tasks(&q).unwrap();
    assert_eq!(r.total, 1);
    assert_eq!(r.tasks[0].id, "t-a");
}

#[tokio::test]
async fn a_workers_wait_never_hears_the_pollers_directives() {
    // David, 2026-12-19: wind-down and stand-down reach coordinators only, whoever set them; a worker hears no
    // directive at all.
    use task_graph_mcp::db::directives::DirectiveInput;
    let (db, _notify, handler, ctx) = make_handler();
    db.register_worker(
        Some("orc-x".into()),
        vec!["coordinator".into()],
        false,
        &task_graph_mcp::config::IdsConfig::default(),
        None,
        vec![],
        Some(0),
    )
    .unwrap();
    let stand_down = |target: &str| DirectiveInput {
        target: target.into(),
        pool: "*".into(),
        action: "STAND_DOWN".into(),
        reason: Some("pool spent".into()),
        until: None,
        switch_to: None,
    };
    db.sync_directives(&[stand_down("*")]).unwrap();
    let wait =
        |seat: &'static str| json!({ "since_directive_id": 0, "timeout_s": 0, "seat": seat });

    let w = call_json(&handler, &ctx, "wait_for_events", wait("w1")).await;
    assert!(
        w["events"].as_array().unwrap().is_empty(),
        "the worker heard the poller: {}",
        w
    );
    let c = call_json(&handler, &ctx, "wait_for_events", wait("orc-x")).await;
    assert!(
        c["events"][0]
            .as_str()
            .unwrap()
            .contains("directive STAND_DOWN"),
        "c={}",
        c
    );

    // A wait that names no seat but watches a worker is a worker's wait too.
    let by_ids = json!({ "since_directive_id": 0, "timeout_s": 0, "worker_ids": ["w1"] });
    let w0 = call_json(&handler, &ctx, "wait_for_events", by_ids).await;
    assert!(w0["events"].as_array().unwrap().is_empty(), "w0={}", w0);

    // No directive names a worker seat, and a coordinator's "*" reaches coordinators only.
    assert!(db.set_directive(&stand_down("w1")).is_err());
    db.set_directive(&stand_down("*")).unwrap();
    let w2 = call_json(&handler, &ctx, "wait_for_events", wait("w1")).await;
    assert!(w2["events"].as_array().unwrap().is_empty(), "w2={}", w2);

    // The pool recovers: the poller's sync lifts its own directive, never a coordinator's, and the coordinator is
    // told what a coordinator set is still in force. The worker hears nothing of it.
    let before = db.get_max_directive_id().unwrap();
    db.sync_directives(&[]).unwrap();
    let since =
        |seat: &'static str| json!({ "since_directive_id": before, "timeout_s": 0, "seat": seat });
    let c2 = call_json(&handler, &ctx, "wait_for_events", since("orc-x")).await;
    let line = c2["events"][0].as_str().unwrap();
    assert!(line.contains("directive CLEARED"), "c2={}", c2);
    assert!(
        line.contains("still passed on by a coordinator: STAND_DOWN *"),
        "c2={}",
        c2
    );
    let w3 = call_json(&handler, &ctx, "wait_for_events", since("w1")).await;
    assert!(w3["events"].as_array().unwrap().is_empty(), "w3={}", w3);
}
