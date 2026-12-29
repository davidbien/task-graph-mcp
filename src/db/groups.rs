//! Groups of seats which work on something together and talk to each other directly, without their coordinator in the
//! middle ( V033, David 2026-12-29 ). The coordinator makes the group: who is in it, what each does and may do, how
//! often it wants to hear of it. The server lays down no roles: it carries each message to the others, keeps it, and
//! tells the coordinator of a member which is gone or does not answer.

use super::directives::seat_is_coordinator;
use super::{Database, now_ms};
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::HashMap;

/// A message this old to a member which has done nothing since: its coordinator is told.
pub const NO_ANSWER_MS: i64 = 15 * 60_000;
/// The quota poller's times are of no use when older than this.
const FRESH_MS: i64 = 5 * 60_000;
/// Longer than this belongs in a file or an attachment.
const MAX_TEXT: usize = 32_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Member {
    pub seat: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    /// `new` ( not connected yet ), `here`, `gone` or `left`.
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Group {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub brief: String,
    pub created_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_every: Option<i64>,
    pub tasks: Vec<String>,
    pub members: Vec<Member>,
    pub messages: i64,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
}

impl Group {
    /// Those still in it.
    pub fn seats(&self) -> impl Iterator<Item = &str> {
        self.members
            .iter()
            .filter(|m| m.state != "left")
            .map(|m| m.seat.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Message {
    pub n: i64,
    pub from: String,
    pub to: Vec<String>,
    pub text: String,
    pub at: i64,
}

/// What `collaborate` makes or changes; `None` leaves a thing as it is.
#[derive(Debug, Clone, Default)]
pub struct GroupChange {
    pub kind: Option<String>,
    pub brief: Option<String>,
    /// Added, or their part changed.
    pub members: Vec<(String, Option<String>)>,
    pub remove: Vec<String>,
    pub tasks: Option<Vec<String>>,
    /// 0: never.
    pub report_every: Option<i64>,
}

/// What a message did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Posted {
    pub group: String,
    pub n: i64,
    pub to: Vec<String>,
    /// Of those, the ones not connected: they get it when they connect.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_connected: Vec<String>,
}

fn read_group(conn: &Connection, id: &str) -> Result<Option<Group>> {
    let Some(mut g) = conn
        .query_row(
            "SELECT id, kind, brief, created_by, report_every, created_at, ended_at, end_reason,
                 (SELECT COUNT(*) FROM work_group_messages m WHERE m.group_id = g.id),
                 (SELECT MAX(at) FROM work_group_messages m WHERE m.group_id = g.id)
             FROM work_groups g WHERE id = ?1",
            params![id],
            |r| {
                Ok(Group {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    brief: r.get(2)?,
                    created_by: r.get(3)?,
                    report_every: r.get(4)?,
                    created_at: r.get(5)?,
                    ended_at: r.get(6)?,
                    end_reason: r.get(7)?,
                    messages: r.get(8)?,
                    last_message_at: r.get(9)?,
                    tasks: Vec::new(),
                    members: Vec::new(),
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    g.members = conn
        .prepare(
            "SELECT worker_id, part, CASE WHEN left_at IS NULL THEN state ELSE 'left' END
             FROM work_group_members WHERE group_id = ?1 ORDER BY joined_at, rowid",
        )?
        .query_map(params![id], |r| {
            Ok(Member {
                seat: r.get(0)?,
                part: r.get(1)?,
                state: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    g.tasks = conn
        .prepare("SELECT task_id FROM work_group_tasks WHERE group_id = ?1 ORDER BY rowid")?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(g))
}

fn read_groups(conn: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Group>> {
    let ids: Vec<String> = conn
        .prepare(sql)?
        .query_map(p, |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for id in ids {
        out.extend(read_group(conn, &id)?);
    }
    Ok(out)
}

/// What a member is told when it is put in a group, or its part or the brief changes.
fn welcome(g: &Group, seat: &str, what: &str) -> String {
    let part = |m: &Member| match &m.part {
        Some(p) => format!("{} ( {} )", m.seat, p),
        None => m.seat.clone(),
    };
    let mine = g
        .members
        .iter()
        .find(|m| m.seat == seat)
        .and_then(|m| m.part.as_deref())
        .map(|p| format!(" Your part: {p}."))
        .unwrap_or_default();
    let others: Vec<String> = g
        .members
        .iter()
        .filter(|m| m.seat != seat && m.state != "left")
        .map(part)
        .collect();
    let kind = g
        .kind
        .as_deref()
        .map(|k| format!(" ( {k} )"))
        .unwrap_or_default();
    let tasks = if g.tasks.is_empty() {
        String::new()
    } else {
        format!(" Task: {}.", g.tasks.join(", "))
    };
    format!(
        "{what} group {id}{kind} with {others}.{mine}{tasks} The brief: {brief} | Talk to them directly: \
         group_post(worker_id=\"{seat}\", group=\"{id}\", text=...) goes to all the others, with to=[...] to some; theirs come to \
         your wait. group_read(group=\"{id}\") gives all that was said. Your coordinator is not woken by it: what it must know, \
         tell it as always.",
        id = g.id,
        others = if others.is_empty() {
            "nobody yet".into()
        } else {
            others.join(", ")
        },
        brief = g.brief,
    )
}

impl Database {
    /// Make a group, or change one that is there. The members concerned are told by notice; one not connected yet
    /// when it connects.
    pub fn collaborate(&self, by: &str, id: Option<&str>, c: &GroupChange) -> Result<Group> {
        let now = now_ms();
        let (g, tell) = self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if !seat_is_coordinator(&tx, by) {
                bail!("only a coordinator makes or changes a group: ask yours");
            }
            let id = match id.map(str::trim).filter(|i| !i.is_empty()) {
                Some(i) => i.to_string(),
                None => {
                    let mut n: i64 = tx.query_row("SELECT COUNT(*) FROM work_groups", [], |r| r.get(0))?;
                    loop {
                        n += 1;
                        let i = format!("group-{n}");
                        if read_group(&tx, &i)?.is_none() {
                            break i;
                        }
                    }
                }
            };
            let old = read_group(&tx, &id)?;
            match &old {
                Some(g) if g.ended_at.is_some() => bail!("group {id} has ended: make a new one"),
                Some(_) => {}
                None => {
                    let Some(brief) = c.brief.as_deref().filter(|b| !b.trim().is_empty()) else {
                        bail!("a new group needs a brief: what they are to do together");
                    };
                    if c.members.is_empty() {
                        bail!("a new group needs members");
                    }
                    tx.execute(
                        "INSERT INTO work_groups (id, brief, created_by, created_at) VALUES (?1, ?2, ?3, ?4)",
                        params![&id, brief, by, now],
                    )?;
                }
            }
            if let Some(k) = &c.kind {
                tx.execute("UPDATE work_groups SET kind = ?2 WHERE id = ?1", params![&id, k])?;
            }
            if let Some(b) = c.brief.as_deref().filter(|b| !b.trim().is_empty()) {
                tx.execute("UPDATE work_groups SET brief = ?2 WHERE id = ?1", params![&id, b])?;
            }
            if let Some(n) = c.report_every {
                tx.execute(
                    "UPDATE work_groups SET report_every = ?2 WHERE id = ?1",
                    params![&id, (n > 0).then_some(n)],
                )?;
            }
            if let Some(tasks) = &c.tasks {
                tx.execute("DELETE FROM work_group_tasks WHERE group_id = ?1", params![&id])?;
                for t in tasks {
                    let known: bool =
                        tx.query_row("SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ?1)", params![t], |r| r.get(0))?;
                    if !known {
                        bail!("no task {t}");
                    }
                    tx.execute(
                        "INSERT OR IGNORE INTO work_group_tasks (group_id, task_id) VALUES (?1, ?2)",
                        params![&id, t],
                    )?;
                }
            }
            for (seat, part) in &c.members {
                let seat = seat.trim();
                if seat.is_empty() {
                    bail!("a member without a seat name");
                }
                tx.execute(
                    "INSERT INTO work_group_members (group_id, worker_id, part, joined_at, state)
                     VALUES (?1, ?2, ?3, ?4, CASE WHEN EXISTS (SELECT 1 FROM workers WHERE id = ?2) THEN 'here' ELSE 'new' END)
                     ON CONFLICT (group_id, worker_id) DO UPDATE SET part = COALESCE(excluded.part, part), left_at = NULL,
                         joined_at = CASE WHEN left_at IS NULL THEN joined_at ELSE excluded.joined_at END,
                         state = excluded.state",
                    params![&id, seat, part, now],
                )?;
            }
            for seat in &c.remove {
                let n = tx.execute(
                    "UPDATE work_group_members SET left_at = ?3 WHERE group_id = ?1 AND worker_id = ?2 AND left_at IS NULL",
                    params![&id, seat.trim(), now],
                )?;
                if n == 0 {
                    bail!("{seat} is not in group {id}");
                }
            }
            let Some(g) = read_group(&tx, &id)? else {
                bail!("group {id} is gone");
            };
            // Who hears of it: all of a new group or a new brief; else who joined or got another part whole, and the
            // rest who came and went.
            let was: HashMap<&str, &Member> = old
                .iter()
                .flat_map(|o| o.members.iter())
                .filter(|m| m.state != "left")
                .map(|m| (m.seat.as_str(), m))
                .collect();
            let rebriefed = old.as_ref().is_some_and(|o| o.brief != g.brief || o.tasks != g.tasks);
            let mut news = Vec::new();
            for m in g.members.iter().filter(|m| m.state != "left") {
                match was.get(m.seat.as_str()) {
                    None => news.push(format!("{} joined{}", m.seat, m.part.as_deref().map(|p| format!(" ( {p} )")).unwrap_or_default())),
                    Some(o) if o.part != m.part => news.push(format!("{} now has the part: {}", m.seat, m.part.as_deref().unwrap_or("-"))),
                    _ => {}
                }
            }
            for s in was.keys().filter(|s| !g.seats().any(|x| x == **s)) {
                news.push(format!("{s} left"));
            }
            let mut tell: Vec<(String, String)> = Vec::new();
            for m in g.members.iter().filter(|m| m.state != "left") {
                let o = was.get(m.seat.as_str());
                if o.is_none() {
                    tell.push((m.seat.clone(), welcome(&g, &m.seat, "You are in")));
                } else if rebriefed || o.is_some_and(|o| o.part != m.part) {
                    tell.push((m.seat.clone(), welcome(&g, &m.seat, "Changed: you are in")));
                } else if !news.is_empty() {
                    tell.push((m.seat.clone(), format!("Group {}: {}.", g.id, news.join("; "))));
                }
            }
            for s in &c.remove {
                tell.push((s.trim().to_string(), format!("You are no longer in group {}.", g.id)));
            }
            tx.commit()?;
            Ok((g, tell))
        })?;
        for (seat, text) in tell {
            self.post_notice(&[seat], &[], by, &text)?;
        }
        Ok(g)
    }

    /// End a group: its messages stay, no more are taken.
    pub fn end_group(&self, by: &str, id: &str, reason: Option<&str>) -> Result<Group> {
        let g = self.with_conn(|conn| {
            if !seat_is_coordinator(conn, by) {
                bail!("only a coordinator ends a group: ask yours");
            }
            let n = conn.execute(
                "UPDATE work_groups SET ended_at = ?2, end_reason = ?3 WHERE id = ?1 AND ended_at IS NULL",
                params![id, now_ms(), reason],
            )?;
            match read_group(conn, id)? {
                None => bail!("no group {id}"),
                Some(_) if n == 0 => bail!("group {id} has ended already"),
                Some(g) => Ok(g),
            }
        })?;
        Ok(g)
    }

    /// A message from one of a group to the others, or to those of them named. Never back to its sender.
    pub fn group_post(
        &self,
        from: &str,
        group: Option<&str>,
        to: &[String],
        text: &str,
    ) -> Result<Posted> {
        if text.trim().is_empty() {
            bail!("an empty message");
        }
        if text.len() > MAX_TEXT {
            bail!(
                "{} characters: put it in a file or an attachment, and say where it is",
                text.len()
            );
        }
        let now = now_ms();
        let (g, n, to, report) = self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let g = match group {
                Some(id) => match read_group(&tx, id)? {
                    Some(g) => g,
                    None => bail!("no group {id}"),
                },
                None => {
                    let mut mine = live_groups_of(&tx, from)?;
                    match mine.len() {
                        1 => mine.remove(0),
                        0 => bail!("{from} is in no group"),
                        _ => bail!(
                            "{from} is in several groups: say which, group=... ( {} )",
                            mine.iter().map(|g| g.id.as_str()).collect::<Vec<_>>().join(", ")
                        ),
                    }
                }
            };
            if g.ended_at.is_some() {
                bail!("group {} has ended", g.id);
            }
            let seats: Vec<String> = g.seats().map(String::from).collect();
            if !seats.iter().any(|s| s == from) && !seat_is_coordinator(&tx, from) {
                bail!("{from} is not in group {} ( {} )", g.id, seats.join(", "));
            }
            let to: Vec<String> = if to.is_empty() {
                seats.into_iter().filter(|s| s != from).collect()
            } else {
                let mut out: Vec<String> = Vec::new();
                for t in to.iter().map(|t| t.trim()).filter(|t| *t != from) {
                    if !seats.iter().any(|s| s == t) {
                        bail!("{t} is not in group {} ( {} )", g.id, seats.join(", "));
                    }
                    if !out.iter().any(|o| o == t) {
                        out.push(t.to_string());
                    }
                }
                out
            };
            if to.is_empty() {
                bail!("nobody else is in it to get this");
            }
            let n = g.messages + 1;
            tx.execute(
                "INSERT INTO work_group_messages (group_id, n, from_id, to_json, text, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![&g.id, n, from, serde_json::to_string(&to)?, text, now],
            )?;
            let reported: i64 =
                tx.query_row("SELECT reported FROM work_groups WHERE id = ?1", params![&g.id], |r| r.get(0))?;
            let report = g.report_every.is_some_and(|e| n - reported >= e) && g.created_by != from;
            if report {
                tx.execute("UPDATE work_groups SET reported = ?2 WHERE id = ?1", params![&g.id, n])?;
            }
            tx.commit()?;
            Ok((g, n, to, report))
        })?;
        let all = to.len() == g.seats().filter(|s| *s != from).count();
        let whom = if all {
            String::new()
        } else {
            format!(" to {}", to.join(", "))
        };
        let (_, held) = self.post_notice_held(
            &to,
            &[],
            from,
            &format!("[group {}, message {n}{whom}] {text}", g.id),
            false,
        )?;
        if report {
            let text = format!(
                "Group {}: {n} messages so far, the last from {from}. To look in: group_read(group=\"{}\"). Nothing is asked of you.",
                g.id, g.id
            );
            self.post_notice(std::slice::from_ref(&g.created_by), &[], "groups", &text)?;
        }
        let not_connected = to
            .iter()
            .filter(|t| held.iter().any(|h| h.starts_with(&format!("{t} "))))
            .cloned()
            .collect();
        Ok(Posted {
            group: g.id,
            n,
            to,
            not_connected,
        })
    }

    pub fn group(&self, id: &str) -> Result<Option<Group>> {
        self.with_conn(|conn| read_group(conn, id))
    }

    /// Every group, the last used first; `live`: only those not ended.
    pub fn groups(&self, live: bool) -> Result<Vec<Group>> {
        self.with_conn(|conn| {
            read_groups(
                conn,
                "SELECT id FROM work_groups g WHERE ?1 = 0 OR ended_at IS NULL
                 ORDER BY ended_at IS NOT NULL,
                     COALESCE((SELECT MAX(at) FROM work_group_messages m WHERE m.group_id = g.id), created_at) DESC",
                params![live as i64],
            )
        })
    }

    /// A seat has connected: the groups it is in, where it is no longer "not started".
    pub fn groups_at_connect(&self, seat: &str) -> Result<Vec<Group>> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE work_group_members SET state = 'here' WHERE worker_id = ?1 AND state = 'new'",
                params![seat],
            )?;
            live_groups_of(conn, seat)
        })
    }

    /// The groups a seat is in now.
    pub fn groups_of(&self, seat: &str) -> Result<Vec<Group>> {
        self.with_conn(|conn| live_groups_of(conn, seat))
    }

    /// The groups a task was given to, ended ones too.
    pub fn groups_of_task(&self, task: &str) -> Result<Vec<Group>> {
        self.with_conn(|conn| {
            read_groups(
                conn,
                "SELECT group_id FROM work_group_tasks t JOIN work_groups g ON g.id = t.group_id
                 WHERE task_id = ?1 ORDER BY g.created_at",
                params![task],
            )
        })
    }

    /// A group's messages after number `since`, oldest first; the last `limit` of them.
    pub fn group_messages(&self, id: &str, since: i64, limit: i64) -> Result<Vec<Message>> {
        self.with_conn(|conn| {
            let mut out = conn
                .prepare(
                    "SELECT n, from_id, to_json, text, at FROM work_group_messages
                     WHERE group_id = ?1 AND n > ?2 ORDER BY n DESC LIMIT ?3",
                )?
                .query_map(params![id, since, limit], |r| {
                    Ok(Message {
                        n: r.get(0)?,
                        from: r.get(1)?,
                        to: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                        text: r.get(3)?,
                        at: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            out.reverse();
            Ok(out)
        })
    }

    /// Once a minute: a member which is gone or back ( the others and the coordinator are told ), and one which has done
    /// nothing since a message to it, `NO_ANSWER_MS` ago ( the coordinator is told: its service may have run out ).
    /// `active`: when each session was last seen at work, read at `read_at`. Nothing of a group whose tasks are all done.
    /// Returns how many notices went out.
    pub fn watch_groups(
        &self,
        active: &HashMap<String, i64>,
        read_at: i64,
        now: i64,
    ) -> Result<usize> {
        let mut out: Vec<(Vec<String>, String)> = Vec::new();
        for g in self.groups(true)? {
            self.with_conn(|conn| {
                let open: bool = conn.query_row(
                    "SELECT NOT EXISTS (SELECT 1 FROM work_group_tasks WHERE group_id = ?1)
                         OR EXISTS (SELECT 1 FROM work_group_tasks g JOIN tasks t ON t.id = g.task_id
                             WHERE g.group_id = ?1 AND t.deleted_at IS NULL AND t.status NOT IN ('completed', 'cancelled'))",
                    params![&g.id],
                    |r| r.get(0),
                )?;
                for m in g.members.iter().filter(|m| m.state != "left") {
                    let pool: Option<Option<String>> = conn
                        .query_row("SELECT pool FROM workers WHERE id = ?1", params![&m.seat], |r| r.get(0))
                        .optional()?;
                    let state = match (&pool, m.state.as_str()) {
                        (Some(_), _) => "here",
                        (None, "new") => "new",
                        (None, _) => "gone",
                    };
                    if state != m.state {
                        conn.execute(
                            "UPDATE work_group_members SET state = ?3 WHERE group_id = ?1 AND worker_id = ?2",
                            params![&g.id, &m.seat, state],
                        )?;
                        if open && m.state != "new" {
                            let mut to: Vec<String> = g.seats().filter(|s| *s != m.seat).map(String::from).collect();
                            to.push(g.created_by.clone());
                            let text = if state == "gone" {
                                format!("Group {}: {} is gone from task-graph. What is posted to it waits until it is back.", g.id, m.seat)
                            } else {
                                format!("Group {}: {} is back.", g.id, m.seat)
                            };
                            out.push((to, text));
                        }
                    }
                    let (Some(pool), Some(at)) = (pool, active.get(&m.seat)) else {
                        continue;
                    };
                    if !open || now - read_at > FRESH_MS {
                        continue;
                    }
                    // The first message to it since it last did anything.
                    let first: Option<(i64, i64)> = conn
                        .query_row(
                            "SELECT n, at FROM work_group_messages m WHERE group_id = ?1 AND at > ?3
                                 AND EXISTS (SELECT 1 FROM json_each(m.to_json) WHERE value = ?2) ORDER BY n LIMIT 1",
                            params![&g.id, &m.seat, at],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    let Some((n, sent)) = first.filter(|(_, sent)| read_at - sent >= NO_ANSWER_MS) else {
                        continue;
                    };
                    let busy: bool = conn.query_row(
                        "SELECT EXISTS (SELECT 1 FROM cpu_reservations WHERE worker_id = ?1 AND status IN ('waiting', 'held'))",
                        params![&m.seat],
                        |r| r.get(0),
                    )?;
                    let first_time = conn.execute(
                        "UPDATE work_group_members SET told_at = ?3
                         WHERE group_id = ?1 AND worker_id = ?2 AND ?4 = 0 AND told_at IS NOT ?3",
                        params![&g.id, &m.seat, at, busy as i64],
                    )?;
                    if first_time == 0 {
                        continue;
                    }
                    let stood: bool = conn.query_row(
                        "SELECT EXISTS (SELECT 1 FROM directives WHERE active = 1 AND action = 'STAND_DOWN' AND pool IN (?1, '*')
                             AND target IN (?2, '*'))",
                        params![pool.as_deref().unwrap_or(""), &m.seat],
                        |r| r.get(0),
                    )?;
                    let why = if stood {
                        format!("Its service ( {} ) is at STAND_DOWN.", pool.as_deref().unwrap_or("?"))
                    } else {
                        "Look at its window: its service may have run out, or it waits on a question.".to_string()
                    };
                    out.push((
                        vec![g.created_by.clone()],
                        format!(
                            "Group {}: {} has done nothing since message {n}, {} minutes ago. {why}",
                            g.id,
                            m.seat,
                            (now - sent) / 60_000
                        ),
                    ));
                }
                Ok(())
            })?;
        }
        let n = out.len();
        for (to, text) in out {
            self.post_notice(&to, &[], "groups", &text)?;
        }
        Ok(n)
    }
}

fn live_groups_of(conn: &Connection, seat: &str) -> Result<Vec<Group>> {
    read_groups(
        conn,
        "SELECT m.group_id FROM work_group_members m JOIN work_groups g ON g.id = m.group_id
         WHERE m.worker_id = ?1 AND m.left_at IS NULL AND g.ended_at IS NULL ORDER BY g.created_at",
        params![seat],
    )
}
