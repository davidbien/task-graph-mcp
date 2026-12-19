//! Integration tests for V022: canonical machines, projects, and tree registry.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use task_graph_mcp::config::workflows::WorkflowsConfig;
use task_graph_mcp::config::{
    AppConfig, AttachmentsConfig, AutoAdvanceConfig, DependenciesConfig, FeedbackConfig, IdsConfig,
    PhasesConfig, Prompts, ServerPaths, StatesConfig, TagsConfig,
};
use task_graph_mcp::db::Database;
use task_graph_mcp::format::{OutputFormat, ToolResult};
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

async fn call_json(handler: &ToolHandler, ctx: &ToolContext, name: &str, args: Value) -> Value {
    match handler.call_tool(name, args, ctx).await.unwrap() {
        ToolResult::Json(v) => v,
        other => panic!("expected json from {}, got {:?}", name, other),
    }
}

#[tokio::test]
async fn no_machines_or_projects_registered_means_no_check() {
    let (_db, handler, ctx) = make_handler();

    // Arbitrary machine and project names work when registries are empty.
    let wt = call_json(
        &handler,
        &ctx,
        "register_tree",
        json!({
            "machine": "AnyHost-01",
            "path": "/srv/repo-a",
            "project": "alpha",
            "branch": "main",
            "builds_in": "out/release",
            "can_push": true,
            "note": "primary clone"
        }),
    )
    .await;
    assert_eq!(wt["worktree"]["machine"], "AnyHost-01");
    assert_eq!(wt["worktree"]["project"], "alpha");
    assert_eq!(wt["worktree"]["branch"], "main");
    assert_eq!(wt["worktree"]["builds_in"], "out/release");
    assert_eq!(wt["worktree"]["can_push"], true);
    assert_eq!(wt["worktree"]["note"], "primary clone");
    assert_eq!(wt["worktree"]["retired"], false);

    let bound = call_json(
        &handler,
        &ctx,
        "bind_worktree",
        json!({
            "worker_id": "seat-1",
            "worktree": "OtherHost:/srv/repo-b",
            "project": "beta"
        }),
    )
    .await;
    assert_eq!(bound["worktree"]["machine"], "OtherHost");
    assert_eq!(bound["worktree"]["project"], "beta");

    let listed = call_json(
        &handler,
        &ctx,
        "list_worktrees",
        json!({ "machine": "AnyHost-01", "project": "alpha" }),
    )
    .await;
    assert_eq!(listed["worktrees"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn machine_alias_stored_canonically_and_unknown_refused_with_list() {
    let (_db, handler, ctx) = make_handler();

    let m1 = call_json(
        &handler,
        &ctx,
        "register_machine",
        json!({
            "name": "BuildBox",
            "aliases": ["BUILDBOX-LINUX", "build-01"],
            "note": "main linux host"
        }),
    )
    .await;
    assert_eq!(m1["machine"]["name"], "buildbox");
    assert_eq!(
        m1["machine"]["aliases"],
        json!(["buildbox-linux", "build-01"])
    );

    call_json(
        &handler,
        &ctx,
        "register_machine",
        json!({
            "name": "macbox",
            "aliases": ["Mac-Studio"]
        }),
    )
    .await;

    let machines = call_json(&handler, &ctx, "list_machines", json!({})).await;
    let names: Vec<&str> = machines["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["buildbox", "macbox"]);

    // register_tree via alias stores canonical machine name & canonical id.
    let wt = call_json(
        &handler,
        &ctx,
        "register_tree",
        json!({
            "machine": "BUILDBOX-LINUX",
            "path": "/data/repo-1",
            "project": "alpha"
        }),
    )
    .await;
    assert_eq!(wt["worktree"]["machine"], "buildbox");
    assert_eq!(wt["worktree"]["id"], "buildbox:/data/repo-1");

    // bind_worktree via machine:/path spec with mixed-case alias binds the same canonical tree.
    let bound = call_json(
        &handler,
        &ctx,
        "bind_worktree",
        json!({
            "worker_id": "seat-a",
            "worktree": "Build-01:/data/repo-1"
        }),
    )
    .await;
    assert_eq!(bound["worktree"]["id"], "buildbox:/data/repo-1");
    assert_eq!(bound["worktree"]["machine"], "buildbox");
    assert_eq!(bound["worktree"]["active_worker_id"], "seat-a");

    // bind_worktree via explicit machine + path with alias also stores canonical name.
    let bound2 = call_json(
        &handler,
        &ctx,
        "bind_worktree",
        json!({
            "worker_id": "seat-b",
            "machine": "MAC-STUDIO",
            "path": "/Volumes/Work/repo-2"
        }),
    )
    .await;
    assert_eq!(bound2["worktree"]["machine"], "macbox");
    assert_eq!(bound2["worktree"]["id"], "macbox:/Volumes/Work/repo-2");

    // list_worktrees filter accepts alias and matches canonical rows.
    let filtered = call_json(
        &handler,
        &ctx,
        "list_worktrees",
        json!({ "machine": "build-01" }),
    )
    .await;
    assert_eq!(filtered["worktrees"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["worktrees"][0]["id"], "buildbox:/data/repo-1");

    // Unknown machine is refused with known names listed in the error.
    for (tool, args) in [
        (
            "register_tree",
            json!({ "machine": "ghostbox", "path": "/tmp/x", "project": "alpha" }),
        ),
        (
            "bind_worktree",
            json!({ "worker_id": "seat-x", "worktree": "ghostbox:/tmp/x" }),
        ),
        ("list_worktrees", json!({ "machine": "ghostbox" })),
    ] {
        let err = handler
            .call_tool(tool, args, &ctx)
            .await
            .expect_err(&format!("{} should reject unknown machine", tool));
        let msg = err.to_string();
        assert!(
            msg.contains("ghostbox") && msg.contains("buildbox") && msg.contains("macbox"),
            "{} error should list known machines, got: {}",
            tool,
            msg
        );
    }
}

#[tokio::test]
async fn project_registry_validates_trees_binds_and_filters() {
    let (_db, handler, ctx) = make_handler();

    let p1 = call_json(
        &handler,
        &ctx,
        "register_project",
        json!({
            "key": "Alpha",
            "coordinator": "orc-alpha",
            "note": "core engine"
        }),
    )
    .await;
    assert_eq!(p1["project"]["key"], "alpha");
    assert_eq!(p1["project"]["coordinator"], "orc-alpha");

    call_json(
        &handler,
        &ctx,
        "register_project",
        json!({ "key": "beta", "coordinator": "orc-beta" }),
    )
    .await;

    let projects = call_json(&handler, &ctx, "list_projects", json!({})).await;
    let keys: Vec<&str> = projects["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, vec!["alpha", "beta"]);

    // Case-insensitive project match stored canonically.
    let wt = call_json(
        &handler,
        &ctx,
        "register_tree",
        json!({
            "machine": "host1",
            "path": "/srv/a",
            "project": "ALPHA"
        }),
    )
    .await;
    assert_eq!(wt["worktree"]["project"], "alpha");

    // Unknown project refused with known projects in error.
    for (tool, args) in [
        (
            "register_tree",
            json!({ "machine": "host1", "path": "/srv/u", "project": "gamma" }),
        ),
        (
            "bind_worktree",
            json!({ "worker_id": "seat-1", "worktree": "host1:/srv/u", "project": "gamma" }),
        ),
        ("list_worktrees", json!({ "project": "gamma" })),
    ] {
        let err = handler
            .call_tool(tool, args, &ctx)
            .await
            .expect_err(&format!("{} should reject unknown project", tool));
        let msg = err.to_string();
        assert!(
            msg.contains("gamma") && msg.contains("alpha") && msg.contains("beta"),
            "{} error should list known projects, got: {}",
            tool,
            msg
        );
    }
}

#[tokio::test]
async fn register_tree_twice_updates_and_retire_and_free_filter() {
    let (_db, handler, ctx) = make_handler();

    call_json(
        &handler,
        &ctx,
        "register_machine",
        json!({ "name": "box1", "aliases": ["BOX1-ALT"] }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "register_project",
        json!({ "key": "proj", "coordinator": "orc-proj" }),
    )
    .await;

    // 1. Register a tree without a seat.
    let t1 = call_json(
        &handler,
        &ctx,
        "register_tree",
        json!({
            "machine": "box1",
            "path": "/srv/t1",
            "project": "proj",
            "branch": "master",
            "builds_in": "out/debug",
            "can_push": false,
            "note": "initial"
        }),
    )
    .await;
    assert_eq!(t1["worktree"]["id"], "box1:/srv/t1");
    assert!(t1["worktree"]["active_worker_id"].is_null());
    assert_eq!(t1["worktree"]["can_push"], false);

    // 2. Calling register_tree again on the same (machine, path) updates facts, no duplicate row.
    let t1_updated = call_json(
        &handler,
        &ctx,
        "register_tree",
        json!({
            "machine": "BOX1-ALT",
            "path": "/srv/t1",
            "project": "proj",
            "branch": "deploy",
            "builds_in": "out/release",
            "can_push": true,
            "note": "updated"
        }),
    )
    .await;
    assert_eq!(t1_updated["worktree"]["id"], "box1:/srv/t1");
    assert_eq!(t1_updated["worktree"]["branch"], "deploy");
    assert_eq!(t1_updated["worktree"]["builds_in"], "out/release");
    assert_eq!(t1_updated["worktree"]["can_push"], true);
    assert_eq!(t1_updated["worktree"]["note"], "updated");

    // Register two more trees: one will be held by a seat, one will be retired.
    call_json(
        &handler,
        &ctx,
        "register_tree",
        json!({
            "machine": "box1",
            "path": "/srv/t2-held",
            "project": "proj",
            "branch": "deploy"
        }),
    )
    .await;
    call_json(
        &handler,
        &ctx,
        "register_tree",
        json!({
            "machine": "box1",
            "path": "/srv/t3-retired",
            "project": "proj",
            "branch": "deploy"
        }),
    )
    .await;

    // Bind a seat to t2-held -> retire_tree must be refused while held.
    call_json(
        &handler,
        &ctx,
        "bind_worktree",
        json!({
            "worker_id": "worker-1",
            "worktree": "box1:/srv/t2-held"
        }),
    )
    .await;
    let retire_err = handler
        .call_tool(
            "retire_tree",
            json!({ "worktree": "box1:/srv/t2-held" }),
            &ctx,
        )
        .await
        .expect_err("retire_tree must refuse while held");
    assert!(
        retire_err.to_string().contains("worker-1"),
        "expected holder in error, got: {}",
        retire_err
    );

    // Retire idle t3-retired (using alias in spec) -> succeeds.
    let retired = call_json(
        &handler,
        &ctx,
        "retire_tree",
        json!({ "worktree": "BOX1-ALT:/srv/t3-retired" }),
    )
    .await;
    assert_eq!(retired["worktree"]["id"], "box1:/srv/t3-retired");
    assert_eq!(retired["worktree"]["retired"], true);

    // Default list_worktrees excludes retired trees (returns t1 and t2-held).
    let all_active = call_json(
        &handler,
        &ctx,
        "list_worktrees",
        json!({ "project": "proj" }),
    )
    .await;
    let ids: Vec<&str> = all_active["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["box1:/srv/t1", "box1:/srv/t2-held"]);

    // include_retired=true returns all three.
    let with_retired = call_json(
        &handler,
        &ctx,
        "list_worktrees",
        json!({ "project": "proj", "include_retired": true }),
    )
    .await;
    assert_eq!(with_retired["worktrees"].as_array().unwrap().len(), 3);

    // free=true returns only registered, non-retired trees with no active or pending seat (t1).
    let free = call_json(
        &handler,
        &ctx,
        "list_worktrees",
        json!({ "project": "proj", "free": true }),
    )
    .await;
    let free_list = free["worktrees"].as_array().unwrap();
    assert_eq!(free_list.len(), 1);
    assert_eq!(free_list[0]["id"], "box1:/srv/t1");
    assert_eq!(free_list[0]["branch"], "deploy");
    assert_eq!(free_list[0]["builds_in"], "out/release");
    assert_eq!(free_list[0]["can_push"], true);
    assert_eq!(free_list[0]["note"], "updated");
    assert_eq!(free_list[0]["retired"], false);
}

#[test]
fn registry_tools_only_in_coordinator_profile_not_slim_worker() {
    let (_db, handler, _ctx) = make_handler();
    let full_names: Vec<String> = handler
        .get_tools()
        .into_iter()
        .map(|t| t.name.into_owned())
        .collect();
    let slim_names: Vec<String> = worker::get_tools()
        .into_iter()
        .map(|t| t.name.into_owned())
        .collect();

    for tool in [
        "register_machine",
        "list_machines",
        "register_project",
        "list_projects",
        "register_tree",
        "retire_tree",
    ] {
        assert!(
            full_names.iter().any(|n| n == tool),
            "coordinator profile missing {}",
            tool
        );
        assert!(
            !slim_names.iter().any(|n| n == tool),
            "slim worker profile must not expose {}",
            tool
        );
    }
}
