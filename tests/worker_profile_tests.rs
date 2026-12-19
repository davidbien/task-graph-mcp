//! Integration tests for the slim 4-tool worker profile.

use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use task_graph_mcp::config::workflows::WorkflowsConfig;
use task_graph_mcp::config::{
    AppConfig, AttachmentsConfig, AutoAdvanceConfig, DependenciesConfig, FeedbackConfig, IdsConfig,
    PhasesConfig, Prompts, ServerPaths, StatesConfig, TagsConfig,
};
use task_graph_mcp::db::Database;
use task_graph_mcp::format::OutputFormat;
use task_graph_mcp::logging::Logger;
use task_graph_mcp::paths::PathMapper;
use task_graph_mcp::tools::{ToolContext, ToolHandler, worker};

fn make_handler() -> (Arc<Database>, ToolHandler, ToolContext) {
    let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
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
    let handler = ToolHandler::new(
        Arc::clone(&db),
        PathBuf::from("test-media"),
        PathBuf::from("test-skills"),
        server_paths,
        Arc::new(Prompts::default()),
        config,
        OutputFormat::Json,
        50,
        Arc::new(PathMapper::default()),
    );
    (db, handler, ToolContext::new(Logger::new()))
}

#[test]
fn worker_tool_list_is_four_compact_tools() {
    let tools = worker::get_tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, vec!["my_task", "report", "files", "ask"]);

    let raw = serde_json::to_string(&tools).unwrap();
    assert!(
        raw.len() < 4000,
        "expected slim schema < 4000 bytes, got {}",
        raw.len()
    );
}

#[tokio::test]
async fn worker_lifecycle_my_task_files_report_ask() {
    let (db, handler, ctx) = make_handler();

    // Coordinator creates two tasks.
    handler
        .call_tool(
            "create",
            json!({ "id": "t1", "title": "Fix parser", "description": "Handle EOF" }),
            &ctx,
        )
        .await
        .unwrap();
    handler
        .call_tool("create", json!({ "id": "t2", "title": "Second" }), &ctx)
        .await
        .unwrap();
    db.add_attachment(
        "t1",
        "note".into(),
        "spec".into(),
        "Keep it minimal".into(),
        None,
        None,
    )
    .unwrap();

    // Unassigned worker auto-registers and gets null task when claim_ready is false.
    let res = worker::call_tool(&handler, "my_task", json!({ "worker_id": "gem-1" })).unwrap();
    assert!(res["task"].is_null());
    assert!(db.get_worker("gem-1").unwrap().is_some());

    // Claim specific task t1.
    let res = worker::call_tool(
        &handler,
        "my_task",
        json!({ "worker_id": "gem-1", "task_id": "t1" }),
    )
    .unwrap();
    assert_eq!(res["task"]["id"], "t1");
    assert_eq!(res["task"]["status"], "working");
    assert_eq!(res["task"]["description"], "Handle EOF");
    assert_eq!(res["task"]["attachments"][0]["content"], "Keep it minimal");

    // Mark, list, and unmark a file.
    worker::call_tool(
        &handler,
        "files",
        json!({
            "worker_id": "gem-1",
            "action": "mark",
            "paths": ["src/parser.rs"],
            "task_id": "t1",
            "reason": "editing"
        }),
    )
    .unwrap();
    let marks = worker::call_tool(
        &handler,
        "files",
        json!({ "worker_id": "gem-1", "action": "list", "task_id": "t1" }),
    )
    .unwrap();
    assert!(marks.to_string().contains("parser.rs"));

    worker::call_tool(
        &handler,
        "files",
        json!({ "worker_id": "gem-1", "action": "unmark", "task_id": "t1" }),
    )
    .unwrap();

    // Ask attaches a question (default workflow doesn't define 'consult', so status stays working with note).
    let ask_res = worker::call_tool(
        &handler,
        "ask",
        json!({
            "worker_id": "gem-1",
            "task_id": "t1",
            "question": "Should empty input return None?"
        }),
    )
    .unwrap();
    assert_eq!(ask_res["ok"], true);
    let q = db
        .get_attachments_full("t1", true)
        .unwrap()
        .into_iter()
        .find(|a| a.attachment_type == "question")
        .expect("question attachment");
    assert_eq!(q.content, "Should empty input return None?");

    // Report thought + commit + completed in one call.
    let rep = worker::call_tool(
        &handler,
        "report",
        json!({
            "worker_id": "gem-1",
            "task_id": "t1",
            "status": "completed",
            "thought": "done",
            "summary": "Fixed EOF handling",
            "commit": "deadbeef1234"
        }),
    )
    .unwrap();
    assert_eq!(rep["ok"], true);
    assert_eq!(rep["status"], "completed");

    let task = db.get_task("t1").unwrap().unwrap();
    assert_eq!(task.status, "completed");

    // Non-worker tool is rejected.
    assert!(worker::call_tool(&handler, "delete", json!({ "id": "t2" })).is_err());

    // claim_ready picks up t2.
    let res2 = worker::call_tool(
        &handler,
        "my_task",
        json!({ "worker_id": "gem-1", "claim_ready": true }),
    )
    .unwrap();
    assert_eq!(res2["task"]["id"], "t2");
    assert_eq!(res2["task"]["status"], "working");
}

#[tokio::test]
async fn a_worker_reply_never_carries_a_directive() {
    // David, 2026-12-19: a worker has no quota vocabulary. No directive names a worker seat, and one to "*"
    // reaches coordinators only.
    use task_graph_mcp::db::directives::DirectiveInput;

    let (db, handler, _ctx) = make_handler();
    let directive = |target: &str, action: &str| DirectiveInput {
        target: target.into(),
        pool: "antigravity_gemini".into(),
        action: action.into(),
        reason: Some("20m left".into()),
        until: None,
        switch_to: None,
    };

    let r0 = worker::call_tool(&handler, "my_task", json!({ "worker_id": "gem-1" })).unwrap();
    assert!(r0.get("directives").is_none(), "r0={}", r0);

    db.set_directive(&directive("*", "STAND_DOWN")).unwrap();
    let r1 = worker::call_tool(&handler, "my_task", json!({ "worker_id": "gem-1" })).unwrap();
    assert!(r1.get("directives").is_none(), "r1={}", r1);

    for action in ["WIND_DOWN", "STAND_DOWN", "STAND_UP"] {
        assert!(
            db.set_directive(&directive("gem-1", action)).is_err(),
            "{} to a worker seat must be refused",
            action
        );
    }
    // CLEAR is let through for a worker seat: it takes off a row set before this rule.
    db.set_directive(&directive("gem-1", "CLEAR")).unwrap();
}

#[tokio::test]
async fn poller_directives_reach_coordinators_only() {
    // David, 2026-12-19: wind-down and stand-down go to coordinators, who decide what each seat does. A worker
    // hears no directive.
    use task_graph_mcp::db::directives::DirectiveInput;

    let (db, handler, _ctx) = make_handler();
    db.register_worker(
        Some("orc-x".into()),
        vec!["coordinator".into(), "x".into()],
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
    // The poller names a worker and everyone: neither reaches the worker.
    db.sync_directives(&[stand_down("*"), stand_down("gem-1")])
        .unwrap();
    let w = worker::call_tool(&handler, "my_task", json!({ "worker_id": "gem-1" })).unwrap();
    assert!(
        w.get("directives").is_none(),
        "a worker heard the poller: {}",
        w
    );
    // The coordinator hears the poller's wildcard.
    let c = worker::call_tool(&handler, "my_task", json!({ "worker_id": "orc-x" })).unwrap();
    let dc = c["directives"]
        .as_array()
        .expect("coordinator hears the poller");
    assert_eq!(dc.len(), 1, "dc={:?}", dc);
    assert_eq!(dc[0]["action"], "STAND_DOWN");

    // The coordinator cannot pass it on as a directive: it requests a hand-off, or sends a notice.
    assert!(db.set_directive(&stand_down("gem-1")).is_err());
    let w2 = worker::call_tool(&handler, "my_task", json!({ "worker_id": "gem-1" })).unwrap();
    assert!(w2.get("directives").is_none(), "w2={}", w2);
}

#[tokio::test]
async fn report_summary_only_attaches_note_without_changing_status() {
    let (db, handler, ctx) = make_handler();
    handler
        .call_tool("create", json!({ "id": "t1", "title": "Work" }), &ctx)
        .await
        .unwrap();
    worker::call_tool(
        &handler,
        "my_task",
        json!({ "worker_id": "gem-1", "task_id": "t1" }),
    )
    .unwrap();

    let rep = worker::call_tool(
        &handler,
        "report",
        json!({
            "worker_id": "gem-1",
            "task_id": "t1",
            "summary": "halfway through refactor"
        }),
    )
    .unwrap();
    assert_eq!(rep["status"], "working");
    assert_eq!(rep["attached"], json!(["note"]));
    let notes = db.get_attachments_full("t1", true).unwrap();
    assert!(
        notes
            .iter()
            .any(|a| a.attachment_type == "note" && a.content == "halfway through refactor")
    );
}
