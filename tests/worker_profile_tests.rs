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
