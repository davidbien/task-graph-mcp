//! Integration tests for quota/coordination directives (V009).

use task_graph_mcp::db::Database;
use task_graph_mcp::db::directives::DirectiveInput;

#[test]
fn set_list_stand_up_and_clear_directives() {
    let db = Database::open_in_memory().expect("in-memory db");
    assert_eq!(db.get_max_directive_id().unwrap(), 0);

    let d1 = db
        .set_directive(&DirectiveInput {
            target: "*".into(),
            pool: "antigravity_gemini".into(),
            action: "stand_down".into(),
            reason: Some("1% left".into()),
            until: Some("2026-12-17T23:41:14Z".into()),
            switch_to: None,
        })
        .unwrap()
        .expect("inserted");
    assert_eq!(d1.action, "STAND_DOWN");
    assert!(d1.active);

    // Matches matching worker/pool (and wildcard target), does not match other pool.
    assert_eq!(
        db.list_directives(Some("gem-1"), Some("antigravity_gemini"), false)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.list_directives(Some("gem-1"), Some("claude"), false)
            .unwrap()
            .len(),
        0
    );

    // STAND_UP automatically deactivates STAND_DOWN for the same (target, pool).
    let d2 = db
        .set_directive(&DirectiveInput {
            target: "*".into(),
            pool: "antigravity_gemini".into(),
            action: "STAND_UP".into(),
            reason: Some("pool reset".into()),
            until: None,
            switch_to: None,
        })
        .unwrap()
        .expect("inserted");
    assert!(d2.id > d1.id);
    let active = db
        .list_directives(None, Some("antigravity_gemini"), false)
        .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].action, "STAND_UP");

    // CLEAR deactivates all active directives for (target, pool).
    let cleared = db
        .set_directive(&DirectiveInput {
            target: "*".into(),
            pool: "antigravity_gemini".into(),
            action: "CLEAR".into(),
            reason: None,
            until: None,
            switch_to: None,
        })
        .unwrap();
    assert!(cleared.is_none());
    assert!(
        db.list_directives(None, Some("antigravity_gemini"), false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn sync_directives_is_idempotent() {
    let db = Database::open_in_memory().expect("in-memory db");
    let desired = vec![
        DirectiveInput {
            target: "*".into(),
            pool: "antigravity_gemini".into(),
            action: "WIND_DOWN".into(),
            reason: Some("empty in 20m".into()),
            until: Some("2026-12-17T23:41:14Z".into()),
            switch_to: None,
        },
        DirectiveInput {
            target: "*".into(),
            pool: "antigravity_gemini".into(),
            action: "SWITCH_POOL".into(),
            reason: Some("claude is OK".into()),
            until: None,
            switch_to: Some("claude".into()),
        },
    ];

    assert_eq!(db.sync_directives(&desired).unwrap(), 2);
    // Identical sync is a no-op (0 changed).
    assert_eq!(db.sync_directives(&desired).unwrap(), 0);

    // Syncing empty deactivates both.
    assert_eq!(db.sync_directives(&[]).unwrap(), 2);
    assert!(db.list_directives(None, None, false).unwrap().is_empty());
}

#[test]
fn sync_with_only_the_reason_changed_wakes_no_one() {
    let db = Database::open_in_memory().expect("in-memory db");
    let sd = |reason: &str| DirectiveInput {
        target: "*".into(),
        pool: "antigravity_gemini".into(),
        action: "STAND_DOWN".into(),
        reason: Some(reason.into()),
        until: Some("2026-12-19T23:47:47Z".into()),
        switch_to: None,
    };
    assert_eq!(db.sync_directives(&[sd("weekly: 0.59% left")]).unwrap(), 1);
    let cursor = db.get_max_directive_id().unwrap();
    assert_eq!(db.sync_directives(&[sd("weekly: 0.48% left")]).unwrap(), 0);
    assert_eq!(
        db.get_max_directive_id().unwrap(),
        cursor,
        "no new directive row"
    );
    let active = db.list_directives(None, None, false).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].reason.as_deref(), Some("weekly: 0.48% left"));
}

#[test]
fn sync_with_only_the_end_changed_wakes_no_one() {
    let db = Database::open_in_memory().unwrap();
    let sd = |until: Option<&str>| DirectiveInput {
        target: "*".into(),
        pool: "codex".into(),
        action: "STAND_DOWN".into(),
        reason: Some("weekly: 0.00% left".into()),
        until: until.map(Into::into),
        switch_to: None,
    };
    let sync = |until| db.sync_directives(&[sd(until)]).unwrap();
    assert_eq!(sync(Some("2027-01-02T03:44:07Z")), 1);
    assert_eq!(sync(Some("2027-01-02T03:44:06Z")), 0);
    assert_eq!(sync(Some("2027-01-02T08:44:06Z")), 0);
    let active = db.list_directives(None, None, false).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].until.as_deref(), Some("2027-01-02T08:44:06Z"));
}

#[test]
fn only_coordinators_are_watched_for_silence() {
    let db = task_graph_mcp::db::Database::open_in_memory().unwrap();
    db.with_conn(|conn| {
        conn.execute_batch(
            "INSERT INTO workers ( id, tags, registered_at, last_heartbeat ) VALUES
             ( 'orc-a', '[\"coordinator\"]', 1, 7 ), ( 'opus1-a', '[\"worker\"]', 1, 8 ), ( 'opus2-a', NULL, 1, 9 );",
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        db.coordinator_heartbeats().unwrap(),
        [("orc-a".to_string(), 7)]
    );
}

#[test]
fn a_seat_that_waits_rightly_is_not_taken_for_idle() {
    let db = task_graph_mcp::db::Database::open_in_memory().unwrap();
    db.with_conn(|conn| {
        conn.execute_batch(
            "INSERT INTO workers ( id, tags, registered_at, last_heartbeat ) VALUES
             ( 'orc-a', '[\"coordinator\"]', 1, 1 ), ( 'plain-a', '[]', 1, 1 ), ( 'asked-a', '[]', 1, 1 ),
             ( 'queued-a', '[]', 1, 1 ), ( 'ran-a', '[]', 1, 1 ), ( 'says-a', '[]', 1, 1 ), ( 'free-a', '[]', 1, 1 );
             INSERT INTO tasks ( id, title, status, worker_id, current_thought, created_at, updated_at ) VALUES
             ( 'O', 'o', 'working', 'orc-a', NULL, 1, 1 ), ( 'P', 'p', 'working', 'plain-a', 'Building', 1, 1 ),
             ( 'A', 'a', 'working', 'asked-a', NULL, 1, 1 ), ( 'Q', 'q', 'working', 'queued-a', NULL, 1, 1 ),
             ( 'R', 'r', 'working', 'ran-a', NULL, 1, 1 ), ( 'S', 's', 'working', 'says-a', 'Waiting for the last hash', 1, 1 ),
             ( 'F', 'f', 'testing', 'free-a', NULL, 1, 1 );
             INSERT INTO attachments ( task_id, attachment_type, sequence, name, content, created_at ) VALUES
             ( 'A', 'question', 0, 'question', 'Which?', 55 ), ( 'P', 'note', 0, 'n', 'x', 66 );
             INSERT INTO cpu_reservations ( machine, worker_id, kind, min_count, max_count, status, created_at, seen_at ) VALUES
             ( 'm', 'queued-a', 'any', 1, 2, 'waiting', 1, 1 ), ( 'm', 'ran-a', 'any', 1, 2, 'ended', 1, 1 );",
        )?;
        Ok(())
    })
    .unwrap();
    let row = |seat: &str, task: &str, asked| (seat.to_string(), task.to_string(), asked);
    assert_eq!(
        db.seats_at_work().unwrap(),
        [
            row("asked-a", "A", 55),
            row("plain-a", "P", 0),
            row("ran-a", "R", 0)
        ]
    );
}
