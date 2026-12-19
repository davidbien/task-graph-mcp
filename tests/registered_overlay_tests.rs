//! Registered overlays ( V020 ): a coordinator registers its project's overlay; other seats are ignored; every
//! lookup takes the registered overlay before the server's own.

use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use task_graph_mcp::config::IdsConfig;
use task_graph_mcp::config::workflows::WorkflowsConfig;
use task_graph_mcp::db::Database;
use task_graph_mcp::tools::overlays::{lookup, names, set_overlay};

const GATES: &str = r#"name: ovl-alpha
description: "alpha's gates"
gates:
  status:working:
    - type: commit
      enforcement: warn
      description: "Attach the commit."
    - type: report
      enforcement: warn
      description: "Attach the report."
"#;

fn seat(db: &Database, id: &str, tags: &[&str]) {
    db.register_worker(
        Some(id.to_string()),
        tags.iter().map(|t| t.to_string()).collect(),
        true,
        &IdsConfig::default(),
        None,
        vec![],
        None,
    )
    .expect("register seat");
}

#[test]
fn only_a_coordinator_registers_and_the_registered_overlay_wins() {
    let db = Database::open_in_memory().unwrap();
    seat(&db, "orc-alpha", &["coordinator"]);
    seat(&db, "worker1-alpha", &["worker"]);

    // A worker's call is ignored, not an error, and stores nothing.
    let r = set_overlay(
        &db,
        json!({"worker_id": "worker1-alpha", "name": "ovl-alpha", "yaml": GATES}),
    )
    .unwrap();
    assert!(r["ignored"].is_string(), "{r}");
    assert!(db.registered_overlay("ovl-alpha").unwrap().is_none());

    // The coordinator's is stored and counted.
    let r = set_overlay(
        &db,
        json!({"worker_id": "orc-alpha", "name": "ovl-alpha", "yaml": GATES}),
    )
    .unwrap();
    assert_eq!(r["changed"], true, "{r}");
    assert_eq!(r["gates"], 2, "{r}");
    let again = set_overlay(
        &db,
        json!({"worker_id": "orc-alpha", "name": "ovl-alpha", "yaml": GATES}),
    )
    .unwrap();
    assert_eq!(again["changed"], false);

    // The registered overlay comes before the server's own of the same name.
    let mut named: HashMap<String, Arc<WorkflowsConfig>> = HashMap::new();
    let own = WorkflowsConfig {
        description: Some("the server's own".into()),
        ..Default::default()
    };
    named.insert("ovl-alpha".into(), Arc::new(own));
    named.insert(
        "ovl-files-only".into(),
        Arc::new(WorkflowsConfig::default()),
    );
    let got = lookup(&db, &named, "ovl-alpha").expect("found");
    assert_eq!(got.description.as_deref(), Some("alpha's gates"));
    assert_eq!(got.gates.get("status:working").map(|g| g.len()), Some(2));
    // A name only the server has still resolves; an unknown one does not.
    assert!(lookup(&db, &named, "ovl-files-only").is_some());
    assert!(lookup(&db, &named, "ovl-none").is_none());
    assert_eq!(names(&db, &named), vec!["ovl-alpha", "ovl-files-only"]);

    // A newer registration replaces the old text at the next lookup.
    let newer = GATES.replace("alpha's gates", "alpha's gates, v2");
    set_overlay(
        &db,
        json!({"worker_id": "orc-alpha", "name": "ovl-alpha", "yaml": newer}),
    )
    .unwrap();
    assert_eq!(
        lookup(&db, &named, "ovl-alpha")
            .unwrap()
            .description
            .as_deref(),
        Some("alpha's gates, v2")
    );
}

#[test]
fn a_bad_overlay_is_refused_and_the_old_one_kept() {
    let db = Database::open_in_memory().unwrap();
    seat(&db, "orc-beta", &["coordinator"]);
    let good = GATES.replace("ovl-alpha", "ovl-beta");
    set_overlay(
        &db,
        json!({"worker_id": "orc-beta", "name": "ovl-beta", "yaml": good}),
    )
    .unwrap();

    // Not YAML of an overlay.
    assert!(
        set_overlay(
            &db,
            json!({"worker_id": "orc-beta", "name": "ovl-beta", "yaml": "gates: [ not, a, map"})
        )
        .is_err()
    );
    // The file names another overlay.
    assert!(
        set_overlay(
            &db,
            json!({"worker_id": "orc-beta", "name": "ovl-beta", "yaml": GATES})
        )
        .is_err()
    );
    // A name that is no file name.
    assert!(
        set_overlay(
            &db,
            json!({"worker_id": "orc-beta", "name": "Beta Gates", "yaml": good})
        )
        .is_err()
    );

    let kept = db.registered_overlay("ovl-beta").unwrap().unwrap();
    assert_eq!(kept.yaml, good);
    assert_eq!(kept.registered_by, "orc-beta");
}

#[test]
fn project_gates_use_the_registered_overlay() {
    let db = Database::open_in_memory().unwrap();
    seat(&db, "orc-gamma", &["coordinator"]);
    let gamma = GATES.replace("ovl-alpha", "ovlgamma");
    set_overlay(
        &db,
        json!({"worker_id": "orc-gamma", "name": "ovlgamma", "yaml": gamma}),
    )
    .unwrap();
    let base = WorkflowsConfig::default();
    // A sub-project ( ovlgamma_ios ) takes its root's overlay.
    let wf = task_graph_mcp::gates::with_project_overlay(&db, &base, &base, Some("ovlgamma_ios"));
    assert!(wf.active_overlays.iter().any(|o| o == "ovlgamma"));
    assert_eq!(wf.gates.get("status:working").map(|g| g.len()), Some(2));
}
