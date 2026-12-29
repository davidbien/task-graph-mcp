//! Seats which work together and talk directly, without their coordinator in the middle ( V033 ).

use std::collections::HashMap;
use task_graph_mcp::db::groups::{GroupChange, NO_ANSWER_MS};
use task_graph_mcp::db::{Database, now_ms};

fn env() -> Database {
    let db = Database::open_in_memory().unwrap();
    for (id, tags) in [
        ("orc-x", r#"["coordinator"]"#),
        ("a-x", "[]"),
        ("b-x", "[]"),
        ("c-x", "[]"),
    ] {
        seat(&db, id, tags);
    }
    db
}

fn seat(db: &Database, id: &str, tags: &str) {
    let sql = "INSERT INTO workers (id, tags, max_claims, registered_at, last_heartbeat, pool) VALUES (?1, ?2, 1, ?3, ?3, 'claude')";
    db.with_conn(|c| Ok(c.execute(sql, [id, tags, &now_ms().to_string()])?))
        .unwrap();
}

/// The notices a seat got since the last look.
fn heard(db: &Database, seen: &mut i64, seat: &str) -> Vec<String> {
    let all = db.get_worker_events_since(0, 1000).unwrap();
    let out = all
        .iter()
        .filter(|e| e.event_type == "notice" && e.worker_id == seat && e.id > *seen)
        .map(|e| e.details.clone().unwrap_or_default())
        .collect();
    *seen = all.iter().map(|e| e.id).max().unwrap_or(0);
    out
}

fn three(every: Option<i64>) -> GroupChange {
    GroupChange {
        kind: Some("collaborative design".into()),
        brief: Some("Design the parser.".into()),
        members: vec![
            ("a-x".into(), Some("writes it up".into())),
            ("b-x".into(), None),
            ("c-x".into(), Some("looks for holes".into())),
        ],
        report_every: every,
        ..Default::default()
    }
}

#[test]
fn a_message_goes_to_the_others_and_not_to_its_sender_or_the_coordinator() {
    let db = env();
    let g = db.collaborate("orc-x", None, &three(None)).unwrap();
    assert_eq!(g.id, "group-1");
    let told = heard(&db, &mut 0, "a-x");
    assert_eq!(told.len(), 1);
    for part in [
        "group-1",
        "b-x, c-x ( looks for holes )",
        "Your part: writes it up",
        "Design the parser.",
    ] {
        assert!(told[0].contains(part), "{}", told[0]);
    }
    let start = db
        .get_worker_events_since(0, 1000)
        .unwrap()
        .last()
        .unwrap()
        .id;
    let p = db
        .group_post("a-x", None, &[], "What of comments?")
        .unwrap();
    assert_eq!((p.n, p.to), (1, vec!["b-x".to_string(), "c-x".into()]));
    for s in ["b-x", "c-x"] {
        assert_eq!(
            heard(&db, &mut start.clone(), s),
            ["[group group-1, message 1] What of comments?"]
        );
    }
    for s in ["a-x", "orc-x"] {
        assert!(heard(&db, &mut start.clone(), s).is_empty(), "{s}");
    }
    // To one of them alone; the text is kept all the same.
    let mut at = db
        .get_worker_events_since(0, 1000)
        .unwrap()
        .last()
        .unwrap()
        .id;
    db.group_post("c-x", None, &["b-x".into()], "They nest.")
        .unwrap();
    assert_eq!(
        heard(&db, &mut at.clone(), "b-x"),
        ["[group group-1, message 2 to b-x] They nest."]
    );
    assert!(heard(&db, &mut at, "a-x").is_empty());
    let said = db.group_messages("group-1", 0, 100).unwrap();
    assert_eq!(
        said.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["What of comments?", "They nest."]
    );
    assert_eq!(db.group_messages("group-1", 1, 100).unwrap().len(), 1);
}

#[test]
fn only_a_coordinator_makes_it_and_only_its_members_talk() {
    let db = env();
    assert!(db.collaborate("a-x", None, &three(None)).is_err());
    assert!(
        db.collaborate("orc-x", None, &GroupChange::default())
            .is_err()
    );
    let two = GroupChange {
        members: vec![("a-x".into(), None), ("b-x".into(), None)],
        brief: Some("x".into()),
        ..Default::default()
    };
    db.collaborate("orc-x", Some("pair"), &two).unwrap();
    assert!(db.group_post("c-x", Some("pair"), &[], "hi").is_err());
    assert!(db.group_post("a-x", None, &["c-x".into()], "hi").is_err());
    assert!(db.group_post("a-x", None, &[], " ").is_err());
    db.group_post("orc-x", Some("pair"), &[], "One more thing")
        .unwrap();
    // In two groups it must say which.
    db.collaborate("orc-x", Some("other"), &two).unwrap();
    assert!(db.group_post("a-x", None, &[], "hi").is_err());
    db.end_group("orc-x", "other", Some("done")).unwrap();
    db.group_post("a-x", None, &[], "hi").unwrap();
    assert!(db.group_post("a-x", Some("other"), &[], "hi").is_err());
    assert_eq!(db.groups(true).unwrap().len(), 1);
    assert_eq!(db.groups(false).unwrap().len(), 2);
}

#[test]
fn members_come_and_go_and_one_not_started_hears_when_it_connects() {
    let db = env();
    db.collaborate("orc-x", Some("g"), &three(None)).unwrap();
    let mut at = db
        .get_worker_events_since(0, 1000)
        .unwrap()
        .last()
        .unwrap()
        .id;
    let change = GroupChange {
        members: vec![("d-x".into(), Some("tests".into()))],
        remove: vec!["c-x".into()],
        ..Default::default()
    };
    let g = db.collaborate("orc-x", Some("g"), &change).unwrap();
    assert_eq!(g.seats().collect::<Vec<_>>(), ["a-x", "b-x", "d-x"]);
    assert_eq!(
        heard(&db, &mut at.clone(), "a-x"),
        ["Group g: d-x joined ( tests ); c-x left."]
    );
    assert_eq!(
        heard(&db, &mut at, "c-x"),
        ["You are no longer in group g."]
    );
    let p = db.group_post("a-x", None, &[], "Welcome").unwrap();
    assert_eq!(p.not_connected, ["d-x"]);
    seat(&db, "d-x", "[]");
    assert_eq!(db.group("g").unwrap().unwrap().members[3].state, "new");
    assert_eq!(
        db.groups_at_connect("d-x").unwrap()[0].members[3].state,
        "here"
    );
    let held = db.release_held_notices("d-x").unwrap();
    assert!(
        held[0].1.starts_with("You are in group g") && held[1].1.contains("Welcome"),
        "{held:?}"
    );
    assert!(db.groups_of("c-x").unwrap().is_empty());
}

#[test]
fn the_coordinator_hears_after_every_so_many_messages_if_it_wants() {
    let db = env();
    db.collaborate("orc-x", Some("g"), &three(Some(3))).unwrap();
    let mut at = 0;
    for i in 1..=7 {
        db.group_post(["a-x", "b-x"][i % 2], None, &[], "m")
            .unwrap();
    }
    let told = heard(&db, &mut at, "orc-x");
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(
        told[0].starts_with("Group g: 3 messages") && told[1].starts_with("Group g: 6 messages")
    );
    db.collaborate(
        "orc-x",
        Some("g"),
        &GroupChange {
            report_every: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    for _ in 0..9 {
        db.group_post("a-x", None, &[], "m").unwrap();
    }
    assert!(heard(&db, &mut at, "orc-x").is_empty());
}

#[test]
fn a_member_which_does_not_answer_or_is_gone_is_told_of_once() {
    let db = env();
    db.collaborate("orc-x", Some("g"), &three(None)).unwrap();
    db.group_post("a-x", None, &["b-x".into()], "Well?")
        .unwrap();
    let t = now_ms();
    let mut at = db
        .get_worker_events_since(0, 1000)
        .unwrap()
        .last()
        .unwrap()
        .id;
    let active = HashMap::from([("a-x".to_string(), t), ("b-x".to_string(), t - 60_000)]);
    let late = t + NO_ANSWER_MS + 60_000;
    assert_eq!(db.watch_groups(&active, t + 60_000, t + 60_000).unwrap(), 0);
    assert_eq!(
        db.watch_groups(&active, t, late).unwrap(),
        0,
        "the poller's times are old"
    );
    assert_eq!(db.watch_groups(&active, late, late).unwrap(), 1);
    let told = heard(&db, &mut at, "orc-x");
    assert!(
        told[0].contains("b-x has done nothing since message 1"),
        "{told:?}"
    );
    assert_eq!(db.watch_groups(&active, late, late).unwrap(), 0);
    // It works again: nothing to say.
    let active = HashMap::from([("b-x".to_string(), late)]);
    assert_eq!(db.watch_groups(&active, late, late).unwrap(), 0);
    // Gone: the others and the coordinator hear it, once.
    db.with_conn(|c| Ok(c.execute("DELETE FROM workers WHERE id = 'b-x'", [])?))
        .unwrap();
    assert_eq!(db.watch_groups(&active, late, late).unwrap(), 1);
    assert!(heard(&db, &mut at.clone(), "a-x")[0].contains("b-x is gone"));
    assert!(heard(&db, &mut at, "orc-x")[0].contains("b-x is gone"));
    assert_eq!(db.watch_groups(&active, late, late).unwrap(), 0);
}
