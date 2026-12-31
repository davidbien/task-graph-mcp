//! HTTP server implementation for the web dashboard.
//!
//! This module provides the axum-based HTTP server that serves the dashboard UI
//! and exposes REST API endpoints.

use axum::{
    Router,
    extract::{Form, Path, Query, State},
    response::{Html, IntoResponse, Json, Redirect},
    routing::{delete, get, post},
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tower_http::trace::TraceLayer;
use tracing::info;

use super::quota_settings;
use super::templates;
use crate::config::{StatesConfig, UiConfig};
use crate::db::Database;
use crate::db::dashboard::{ActivityListQuery, TaskListQuery};
use crate::db::now_ms;
use tracing::warn;

/// Dashboard server state shared across handlers.
#[derive(Clone)]
pub struct DashboardServer {
    /// Reference to the task database.
    db: Arc<Database>,
    /// Port the server is listening on.
    port: u16,
    /// States configuration for determining timed/untimed states.
    states_config: Arc<StatesConfig>,
}

impl DashboardServer {
    /// Create a new dashboard server instance.
    pub fn new(db: Arc<Database>, port: u16, states_config: Arc<StatesConfig>) -> Self {
        Self {
            db,
            port,
            states_config,
        }
    }

    /// Get the database reference.
    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    /// Get the configured port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Get the states configuration.
    pub fn states_config(&self) -> &StatesConfig {
        &self.states_config
    }
}

/// Health check response.
#[derive(serde::Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

/// Root endpoint - serves the dashboard index page with htmx.
async fn root() -> Html<String> {
    page(templates::INDEX_TEMPLATE)
}

/// A whole page as served: its menu gets a link to a monitor served elsewhere ( the text one for a phone ) when
/// TG_MONITOR_URL is set.
fn page(template: &str) -> Html<String> {
    static URL: std::sync::LazyLock<Option<String>> =
        std::sync::LazyLock::new(|| std::env::var("TG_MONITOR_URL").ok());
    Html(with_monitor_link(template, URL.as_deref()))
}

fn with_monitor_link(template: &str, monitor_url: Option<&str>) -> String {
    let link = match monitor_url {
        Some(u) if u.starts_with("http://") || u.starts_with("https://") => {
            let u = u
                .replace('&', "&amp;")
                .replace('"', "&quot;")
                .replace('<', "&lt;");
            format!(r#"<a href="{u}">Phone monitor</a>"#)
        }
        _ => String::new(),
    };
    template.replace("<!-- MONITOR_LINK -->", &link)
}

/// Workers page - serves the workers list page.
async fn workers_page() -> Html<String> {
    page(templates::WORKERS_TEMPLATE)
}

/// Stats API endpoint for htmx - returns HTML fragment.
async fn api_stats(State(state): State<DashboardServer>) -> Html<String> {
    // Query task counts from database
    let (total, working, completed): (i64, i64, i64) =
        state.db().get_task_stats().unwrap_or_default();

    // Query worker count from database
    let worker_count: i64 = state.db().get_active_worker_count().unwrap_or_default();

    Html(format!(
        r#"
        <div class="grid grid-stats">
            <div class="card stat">
                <div class="stat-value">{}</div>
                <div class="stat-label">Total Tasks</div>
            </div>
            <div class="card stat">
                <div class="stat-value">{}</div>
                <div class="stat-label">Active Workers</div>
            </div>
            <div class="card stat">
                <div class="stat-value">{}</div>
                <div class="stat-label">In Progress</div>
            </div>
            <div class="card stat">
                <div class="stat-value">{}</div>
                <div class="stat-label">Completed</div>
            </div>
        </div>
    "#,
        total, worker_count, working, completed
    ))
}

/// Recent tasks API endpoint for htmx - returns HTML fragment.
async fn api_recent_tasks(State(state): State<DashboardServer>) -> Html<String> {
    let tasks = state.db().get_recent_tasks(5).unwrap_or_default();

    if tasks.is_empty() {
        return Html(r#"<div class="empty-state">No tasks found</div>"#.to_string());
    }

    let mut html = String::from(
        "<table><thead><tr><th>Task</th><th>Status</th><th>Priority</th></tr></thead><tbody>",
    );

    for task in tasks {
        let badge_class = match task.status.as_str() {
            "completed" => "badge-success",
            "working" => "badge-info",
            "failed" => "badge-error",
            "pending" => "badge-pending",
            _ => "badge-warning",
        };

        let title = task
            .title
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or(&task.id);

        html.push_str(&format!(
            r#"<tr><td>{}</td><td><span class="badge {}">{}</span></td><td>{}</td></tr>"#,
            html_escape(title),
            badge_class,
            task.status,
            task.priority
        ));
    }

    html.push_str("</tbody></table>");
    Html(html)
}

/// Active workers API endpoint for htmx - returns HTML fragment.
/// Extract the project suffix of a seat name (`<worker>-<station>-<project>` -> `<project>`).
fn seat_project(seat_id: &str) -> &str {
    seat_id.rsplit_once('-').map(|(_, p)| p).unwrap_or(seat_id)
}

fn format_worker_counts(members: &[&crate::db::dashboard::DashboardWorker]) -> String {
    let mut working = 0usize;
    let mut assigned = 0usize;
    let mut idle = 0usize;
    for w in members {
        match w.active_task_status.as_deref() {
            Some("working") => working += 1,
            Some("assigned") => assigned += 1,
            _ => idle += 1,
        }
    }
    if assigned > 0 {
        format!("{working} working / {assigned} assigned / {idle} idle")
    } else {
        format!("{working} working / {idle} idle")
    }
}

/// A seat's name, as a link to our own page of it, `/seat/<id>`, which shows its screen and types to it from any device;
/// beside it a link which opens the seat in its app, named with the account the app must be signed in to ( David,
/// 2026-12-31: a device for each account ). A click on either does not toggle the row it sits in.
///
/// A seat with no terminal to show ( a session in VS Code ) has only its app: its name opens that too. While Google
/// refuses an agy seat's link, a mark stands in the app link's place.
fn seat_name_html(id: &str, remote_url: Option<&str>) -> String {
    use crate::remote_links as rl;
    let name = html_escape(id);
    let page = rl::codex_link(id);
    let ours = format!(
        r#"<a class="remote-link" href="{}" target="_blank" title="Its screen: {name}" onclick="event.stopPropagation()">{name}</a>"#,
        html_escape(&page)
    );
    if remote_url == Some(page.as_str()) {
        return ours;
    }
    if remote_url.is_some_and(rl::link_refused) {
        return format!(
            r#"{ours} <span class="our-page" title="Google refuses this seat's own link now: too many are open at once. Its name opens its screen on our page until the link works again.">our page</span>"#
        );
    }
    let has_page = rl::has_page(id);
    let Some(u) = remote_url.filter(|u| crate::tools::agents::valid_remote_url(u)) else {
        return if has_page { ours } else { name };
    };
    let chat = rl::is_chat_link(u);
    // A codex:// link opened in a new tab leaves an empty one behind.
    let tab = if chat {
        ""
    } else {
        r#" target="_blank" rel="noopener noreferrer""#
    };
    let app = rl::app_name(u);
    let link = |class: &str, text: &str| {
        format!(
            r#"<a class="{class}" href="{}"{tab} title="Open in the {app}: {name}" onclick="event.stopPropagation()">{text}</a>"#,
            html_escape(u)
        )
    };
    let first = if chat || has_page {
        ours
    } else {
        link("remote-link", &name)
    };
    format!("{first} {}", link("remote-link seat-screen", app))
}

/// The mark of a seat whose client shows a question nobody has answered ( task-SEAT-QUESTION-1 ): its name links to
/// its Remote Control page, where the owner answers it.
fn waiting_badge_html(question: Option<&str>) -> String {
    match question {
        Some(q) => format!(
            r#" <span class="asks-badge" title="{}">&#9873; asks: {}</span>"#,
            html_escape(q),
            html_escape(q)
        ),
        None => String::new(),
    }
}

fn pool_of(w: &crate::db::dashboard::DashboardWorker) -> Option<&'static str> {
    crate::remote_links::pool_name(w.model_kind.as_deref(), w.remote_url.as_deref(), None)
}

fn render_active_workers_html(workers: &[crate::db::dashboard::DashboardWorker]) -> String {
    if workers.is_empty() {
        return r#"<div class="empty-state">No active workers</div>"#.to_string();
    }

    let mut coords_by_proj: std::collections::BTreeMap<
        &str,
        Vec<&crate::db::dashboard::DashboardWorker>,
    > = std::collections::BTreeMap::new();
    let mut seats_by_proj: std::collections::BTreeMap<
        &str,
        Vec<&crate::db::dashboard::DashboardWorker>,
    > = std::collections::BTreeMap::new();

    for w in workers {
        let proj = seat_project(&w.id);
        if w.is_coordinator {
            coords_by_proj.entry(proj).or_default().push(w);
        } else {
            seats_by_proj.entry(proj).or_default().push(w);
        }
    }

    let dash = || r#"<span class="muted">-</span>"#.to_string();
    let mut html = String::from(
        "<table><thead><tr><th>Seat</th><th>State</th><th>Model</th><th>Effort</th><th>Pool</th><th>Lease</th></tr></thead><tbody>",
    );

    let append_worker_row = |out: &mut String, w: &crate::db::dashboard::DashboardWorker| {
        let name_html = format!(
            "{}{}",
            seat_name_html(&w.id, w.remote_url.as_deref()),
            waiting_badge_html(w.waiting_on.as_deref())
        );
        let row_class_extra = if w.waiting_on.is_some() {
            " is-asking"
        } else {
            ""
        };
        let (dot_class, row_class, state_text) = match (
            w.active_task_status.as_deref(),
            w.active_task_id.as_deref(),
            w.active_task_title.as_deref(),
        ) {
            (Some("working"), Some(tid), Some(title)) if !title.trim().is_empty() => (
                "online",
                "is-working",
                format!("working {}: {}", html_escape(tid), html_escape(title)),
            ),
            (Some("working"), Some(tid), _) => (
                "online",
                "is-working",
                format!("working {}", html_escape(tid)),
            ),
            (Some("assigned"), Some(tid), _) => (
                "assigned",
                "is-assigned",
                format!("assigned {}", html_escape(tid)),
            ),
            _ if w.tmux_only => ("offline", "is-idle", "in tmux, not connected".to_string()),
            _ => ("offline", "is-idle", "idle".to_string()),
        };
        let model_html = w
            .model_kind
            .as_deref()
            .map(html_escape)
            .unwrap_or_else(dash);
        let effort_html = w.effort.as_deref().map(html_escape).unwrap_or_else(dash);
        let pool_html = pool_of(w).map_or_else(dash, str::to_string);
        let lease_html = if w.worktree_id.is_some() {
            if w.is_worktree_active {
                r#"<span class="lease-badge active">active</span>"#.to_string()
            } else {
                r#"<span class="lease-badge standby">standby</span>"#.to_string()
            }
        } else {
            dash()
        };
        out.push_str(&format!(
            r#"<tr class="worker-row {row_class}{row_class_extra}"><td class="worker-indent"><div class="worker-status"><span class="status-dot {dot_class}"></span>{name_html}</div></td><td>{state_text}</td><td>{model_html}</td><td>{effort_html}</td><td>{pool_html}</td><td>{lease_html}</td></tr>"#,
        ));
    };

    // 1. Projects with one or more active coordinators (alphabetical by project).
    for (proj, mut coords) in coords_by_proj {
        coords.sort_by(|a, b| a.id.cmp(&b.id));
        let mut members = seats_by_proj.remove(proj).unwrap_or_default();
        members.sort_by(|a, b| a.id.cmp(&b.id));

        let names_html = coords
            .iter()
            .map(|c| {
                format!(
                    "{}{}",
                    seat_name_html(&c.id, c.remote_url.as_deref()),
                    waiting_badge_html(c.waiting_on.as_deref())
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let models: Vec<String> = coords
            .iter()
            .filter_map(|c| c.model_kind.as_deref())
            .map(html_escape)
            .collect();
        let efforts: Vec<String> = coords
            .iter()
            .filter_map(|c| c.effort.as_deref())
            .map(html_escape)
            .collect();
        let model_html = if models.is_empty() {
            dash()
        } else {
            models.join(", ")
        };
        let effort_html = if efforts.is_empty() {
            dash()
        } else {
            efforts.join(", ")
        };
        let mut pools: Vec<&str> = coords.iter().filter_map(|c| pool_of(c)).collect();
        pools.dedup();
        let pool_html = if pools.is_empty() {
            dash()
        } else {
            pools.join(", ")
        };
        let summary = format_worker_counts(&members);
        let proj_html = html_escape(proj);

        html.push_str(&format!(
            r#"<tr class="coord-row"><td><strong>{names_html}</strong> <span class="project-pill">{proj_html}</span></td><td>{summary}</td><td>{model_html}</td><td>{effort_html}</td><td>{pool_html}</td><td><span class="muted">coord</span></td></tr>"#,
        ));
        for w in &members {
            append_worker_row(&mut html, w);
        }
    }

    // 2. Remaining projects with no active coordinator (last, alphabetical by project).
    for (proj, mut members) in seats_by_proj {
        members.sort_by(|a, b| a.id.cmp(&b.id));
        let summary = format_worker_counts(&members);
        let proj_html = html_escape(proj);
        let d = dash();
        html.push_str(&format!(
            r#"<tr class="coord-row orphan-row"><td><strong>No coordinator</strong> <span class="project-pill">{proj_html}</span></td><td>{summary}</td><td>{d}</td><td>{d}</td><td>{d}</td><td>{d}</td></tr>"#
        ));
        for w in &members {
            append_worker_row(&mut html, w);
        }
    }

    html.push_str("</tbody></table>");
    html
}

async fn api_active_workers(State(state): State<DashboardServer>) -> Html<String> {
    let workers = state.db().get_active_workers().unwrap_or_default();
    let db = Arc::clone(state.db());
    let (mut links, prompts) = tokio::task::spawn_blocking(move || {
        (
            crate::remote_links::local_links(&db),
            crate::remote_links::local_prompts(),
        )
    })
    .await
    .unwrap_or_default();
    // A Codex seat of another machine is known by its registration, not its screen: listed only while it is active.
    links.retain(|seat, link| {
        *link != crate::remote_links::codex_link(seat) || workers.iter().any(|w| w.id == *seat)
    });
    let mut workers = with_tmux_links(workers, &links);
    for w in workers.iter_mut() {
        w.waiting_on = prompts.get(&w.id).cloned();
    }
    // A tmux seat blocked on a question shows even with no link and not connected.
    let mut asking: Vec<(&String, &String)> = prompts
        .iter()
        .filter(|(s, _)| !workers.iter().any(|w| &w.id == *s))
        .collect();
    asking.sort();
    for (s, q) in asking {
        workers.push(crate::db::dashboard::DashboardWorker {
            id: s.clone(),
            current_thought: None,
            claim_count: 0,
            is_coordinator: false,
            model_kind: None,
            effort: None,
            worktree_id: None,
            is_worktree_active: false,
            active_task_id: None,
            active_task_title: None,
            active_task_status: None,
            remote_url: None,
            tmux_only: true,
            waiting_on: Some(q.clone()),
        });
    }
    Html(render_active_workers_html(&workers))
}

/// The seats with their Remote Control links, from the tmux panes where a seat sent none, and every
/// tmux session with a link whose seat is not registered, as a row of its own ( every working
/// seat and its link ).
fn with_tmux_links(
    mut workers: Vec<crate::db::dashboard::DashboardWorker>,
    links: &std::collections::HashMap<String, String>,
) -> Vec<crate::db::dashboard::DashboardWorker> {
    // The link a seat sent wins; the pane's is a fallback for a seat that sent none.
    for w in workers.iter_mut() {
        if w.remote_url.is_none()
            && let Some(l) = links.get(&w.id)
        {
            w.remote_url = Some(l.clone());
        }
    }
    let mut extra: Vec<&String> = links
        .keys()
        .filter(|s| !workers.iter().any(|w| &w.id == *s))
        .collect();
    extra.sort();
    for s in extra {
        workers.push(crate::db::dashboard::DashboardWorker {
            id: s.clone(),
            current_thought: None,
            claim_count: 0,
            is_coordinator: false,
            model_kind: None,
            effort: None,
            worktree_id: None,
            is_worktree_active: false,
            active_task_id: None,
            active_task_title: None,
            active_task_status: None,
            remote_url: links.get(s).cloned(),
            tmux_only: true,
            waiting_on: None,
        });
    }
    workers
}

/// Format milliseconds as human-readable time ago string.
fn format_time_ago(ms_ago: i64) -> (String, &'static str) {
    let seconds = ms_ago / 1000;
    let (text, class) = if seconds < 60 {
        (format!("{}s ago", seconds), "recent")
    } else if seconds < 3600 {
        (format!("{}m ago", seconds / 60), "recent")
    } else if seconds < 86400 {
        let hours = seconds / 3600;
        (
            format!("{}h ago", hours),
            if hours < 2 { "recent" } else { "stale" },
        )
    } else {
        (format!("{}d ago", seconds / 86400), "old")
    };
    (text, class)
}

/// What is left of a seat's context: a bar and the percentage, amber once its coordinator is told ( the poller's
/// default, 80 % full ), red where a session soon compacts by itself.
fn context_html(c: Option<&crate::types::ContextUse>) -> String {
    let Some(c) = c else {
        return r#"<span class="time-ago">-</span>"#.to_string();
    };
    let left = 100 - c.percent();
    let level = match left {
        ..=10 => " full",
        11..=20 => " high",
        _ => "",
    };
    format!(
        r#"<span class="ctx{level}" title="{}k of {}k tokens used, as of its last reply {}"><span class="ctx-bar"><i style="width:{left}%"></i></span>{left}%</span>"#,
        c.used / 1000,
        c.limit / 1000,
        format_time_ago(now_ms() - c.at).0,
    )
}

/// Rank of an effort level, for sorting: low < medium < high < xhigh < max; none or unknown first.
fn effort_rank(effort: Option<&str>) -> u8 {
    match effort.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        Some("low") => 1,
        Some("medium") => 2,
        Some("high") => 3,
        Some("xhigh") => 4,
        Some("max") => 5,
        _ => 0,
    }
}

/// The `data-k-*` attributes a row of the workers table is sorted by ( workers.html sorts on the client, so the
/// order survives the 5 s refresh ): text for names, numbers for effort rank, times in ms and claims.
fn worker_sort_attrs(w: &crate::types::WorkerInfo, task: &str, pool: &str) -> String {
    let attr = html_escape;
    format!(
        r#"data-k-id="{}" data-k-co="{}" data-k-project="{}" data-k-task="{}" data-k-model="{}" data-k-effort="{}" data-k-pool="{}" data-k-context="{}" data-k-workspace="{}" data-k-registered="{}" data-k-heartbeat="{}" data-k-claims="{}""#,
        attr(&w.id.to_lowercase()),
        u8::from(worker_is_coordinator(w)),
        attr(&seat_project(&w.id).to_lowercase()),
        attr(&task.to_lowercase()),
        attr(&w.model_kind.as_deref().unwrap_or("").to_lowercase()),
        effort_rank(w.effort.as_deref()),
        attr(&pool.to_lowercase()),
        w.context.map_or(101, |c| 100 - c.percent()),
        attr(&w.worktree_id.as_deref().unwrap_or("").to_lowercase()),
        w.registered_at,
        w.last_heartbeat,
        w.claim_count,
    )
}

/// A coordinator seat: one tagged `coordinator`, as the team view knows it.
fn worker_is_coordinator(w: &crate::types::WorkerInfo) -> bool {
    w.tags.iter().any(|t| t == "coordinator")
}

/// A worker's task in hand as the team view words it: "working ID: title", "assigned ID", or "idle".
fn worker_task_text(task: Option<&(String, Option<String>, String)>) -> String {
    match task {
        Some((id, title, status)) => match title.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() && status == "working" => format!("{status} {id}: {t}"),
            _ => format!("{status} {id}"),
        },
        None => "idle".to_string(),
    }
}

/// Workers list API endpoint for htmx - returns HTML fragment with full worker details.
async fn api_workers_list(State(state): State<DashboardServer>) -> Html<String> {
    let workers = state
        .db()
        .list_workers_info(&state.states_config)
        .unwrap_or_default();

    if workers.is_empty() {
        return Html(r#"<div class="empty-state">No workers registered</div>"#.to_string());
    }

    // The link a seat sent wins; its tmux pane's is the fallback.
    let db = Arc::clone(state.db());
    let mut remote_urls =
        tokio::task::spawn_blocking(move || crate::remote_links::local_links(&db))
            .await
            .unwrap_or_default();
    remote_urls.extend(state.db().worker_remote_urls().unwrap_or_default());
    let prompts = tokio::task::spawn_blocking(crate::remote_links::local_prompts)
        .await
        .unwrap_or_default();
    let tasks = state.db().worker_active_tasks().unwrap_or_default();
    let now = now_ms();
    let mut html = String::from(
        r#"<table>
        <thead>
            <tr>
                <th></th>
                <th class="sortable" data-sort="id">Worker ID</th>
                <th class="sortable" data-sort="co" data-num="1" title="Coordinator">Co</th>
                <th class="sortable" data-sort="project">Project</th>
                <th class="sortable" data-sort="task">Task</th>
                <th class="sortable" data-sort="model">Model</th>
                <th class="sortable" data-sort="effort" data-num="1">Effort</th>
                <th class="sortable" data-sort="pool" title="Whose quota it uses">Pool</th>
                <th class="sortable" data-sort="context" data-num="1">Context left</th>
                <th class="sortable" data-sort="workspace">Workspace</th>
                <th class="sortable" data-sort="registered" data-num="1">Registered</th>
                <th class="sortable" data-sort="heartbeat" data-num="1">Last Heartbeat</th>
                <th class="sortable" data-sort="claims" data-num="1">Claims</th>
            </tr>
        </thead>
        <tbody>"#,
    );

    for worker in &workers {
        // Determine worker status based on heartbeat
        let heartbeat_age = now - worker.last_heartbeat;
        let status_class = if heartbeat_age < 60_000 {
            "online"
        } else if heartbeat_age < 300_000 {
            "stale"
        } else {
            "offline"
        };

        // Format heartbeat time
        let (heartbeat_text, heartbeat_class) = format_time_ago(heartbeat_age);

        // Format registered time
        let registered_age = now - worker.registered_at;
        let (registered_text, _) = format_time_ago(registered_age);

        // Model, effort and workspace, apart from tags
        let dash = || r#"<span class="time-ago">-</span>"#.to_string();
        let model_html = worker
            .model_kind
            .as_deref()
            .map(html_escape)
            .unwrap_or_else(dash);
        let effort_html = worker
            .effort
            .as_deref()
            .map(html_escape)
            .unwrap_or_else(dash);
        let workspace_html = match worker.worktree_id.as_deref() {
            Some(wt) => format!(
                r#"{} <span class="tag">{}</span>"#,
                html_escape(wt),
                html_escape(worker.lease_role.as_deref().unwrap_or("standby"))
            ),
            None => dash(),
        };

        let task_text = worker_task_text(tasks.get(&worker.id));
        let pool = crate::remote_links::pool_name(
            worker.model_kind.as_deref(),
            remote_urls.get(&worker.id).map(String::as_str),
            worker.pool.as_deref(),
        );

        // The seat's name, a link to its Remote Control page when it gave one
        let worker_id_escaped = format!(
            "{}{}",
            seat_name_html(&worker.id, remote_urls.get(&worker.id).map(String::as_str)),
            waiting_badge_html(prompts.get(&worker.id).map(String::as_str))
        );
        let worker_id_attr = worker.id.replace('"', "&quot;").replace('\'', "&#39;");

        html.push_str(&format!(
            r#"<tr class="expandable-row" {sort_attrs} onclick="toggleWorkerDetail('{worker_id_attr}')">
                <td><span id="expand-icon-{worker_id_attr}" class="expand-icon">&#9654;</span></td>
                <td><div class="worker-status"><span class="status-dot {status_class}"></span>{worker_id_escaped}</div></td>
                <td style="text-align:center">{co_html}</td>
                <td>{project_html}</td>
                <td>{task_html}</td>
                <td>{model_html}</td>
                <td>{effort_html}</td>
                <td style="white-space:nowrap">{pool_html}</td>
                <td>{context_html}</td>
                <td>{workspace_html}</td>
                <td><span class="time-ago">{registered_text}</span></td>
                <td><span class="time-ago {heartbeat_class}">{heartbeat_text}</span></td>
                <td>{claim_count}</td>
            </tr>
            <tr id="worker-detail-{worker_id_attr}" class="detail-row">
                <td colspan="13">
                    <div class="detail-content"
                         hx-get="/api/workers/{worker_id_attr}/details"
                         hx-trigger="load-details"
                         hx-swap="innerHTML">
                        <div class="empty-state">Loading details...</div>
                    </div>
                </td>
            </tr>"#,
            sort_attrs = worker_sort_attrs(worker, &task_text, pool.unwrap_or("")),
            task_html = html_escape(&task_text),
            worker_id_attr = worker_id_attr,
            worker_id_escaped = worker_id_escaped,
            model_html = model_html,
            effort_html = effort_html,
            pool_html = pool.map_or_else(dash, str::to_string),
            context_html = context_html(worker.context.as_ref()),
            workspace_html = workspace_html,
            status_class = status_class,
            co_html = if worker_is_coordinator(worker) { "&#10005;" } else { "" },
            project_html = html_escape(seat_project(&worker.id)),
            registered_text = registered_text,
            heartbeat_text = heartbeat_text,
            heartbeat_class = heartbeat_class,
            claim_count = worker.claim_count,
        ));
    }

    html.push_str("</tbody></table>");
    Html(html)
}

/// Worker details API endpoint for htmx - returns HTML fragment with claims and file marks.
async fn api_worker_details(
    State(state): State<DashboardServer>,
    axum::extract::Path(worker_id): axum::extract::Path<String>,
) -> Html<String> {
    let mut html = String::new();

    // Get claimed tasks
    let tasks = state
        .db()
        .get_worker_claimed_tasks(&worker_id)
        .unwrap_or_default();

    html.push_str(r#"<div class="detail-section"><h3>Claimed Tasks</h3>"#);
    if tasks.is_empty() {
        html.push_str(r#"<div class="empty-state">No claimed tasks</div>"#);
    } else {
        html.push_str(r#"<ul class="detail-list">"#);
        for task in tasks {
            let title = task
                .title
                .as_deref()
                .filter(|t| !t.is_empty())
                .unwrap_or(&task.id);
            let thought = task
                .current_thought
                .as_deref()
                .map(|t| format!(r#" - <em>{}</em>"#, html_escape(t)))
                .unwrap_or_default();
            html.push_str(&format!(
                r#"<li><strong>{}</strong>{}</li>"#,
                html_escape(title),
                thought
            ));
        }
        html.push_str("</ul>");
    }
    html.push_str("</div>");

    // Get file marks
    let file_locks = state
        .db()
        .get_file_locks(None, Some(&worker_id), None)
        .unwrap_or_default();

    html.push_str(r#"<div class="detail-section"><h3>File Marks</h3>"#);
    if file_locks.is_empty() {
        html.push_str(r#"<div class="empty-state">No file marks</div>"#);
    } else {
        html.push_str(r#"<ul class="detail-list">"#);
        for (file_path, lock) in file_locks {
            let reason = lock
                .reason
                .as_deref()
                .map(|r| format!(r#" - {}"#, html_escape(r)))
                .unwrap_or_default();
            html.push_str(&format!(
                r#"<li><span class="file-path">{}</span>{}</li>"#,
                html_escape(&file_path),
                reason
            ));
        }
        html.push_str("</ul>");
    }
    html.push_str("</div>");

    // Add disconnect button
    let worker_id_attr = worker_id.replace('"', "&quot;").replace('\'', "&#39;");
    html.push_str(&format!(
        "<div class=\"detail-actions\">\
            <form hx-post=\"/api/workers/{worker_id}/disconnect\"\
                  hx-target=\"#workers-list\"\
                  hx-swap=\"innerHTML\"\
                  hx-confirm=\"Are you sure you want to disconnect this worker? Their claimed tasks will be released.\">\
                <label>Release tasks as:\
                    <select name=\"final_status\" class=\"select\">\
                        <option value=\"pending\" selected>Pending</option>\
                        <option value=\"failed\">Failed</option>\
                        <option value=\"cancelled\">Cancelled</option>\
                    </select>\
                </label>\
                <button type=\"submit\" class=\"btn btn-danger btn-sm\">Disconnect Worker</button>\
            </form>\
        </div>",
        worker_id = worker_id_attr,
    ));

    Html(html)
}

/// Form data for disconnect endpoint.
#[derive(Debug, serde::Deserialize)]
struct DisconnectForm {
    final_status: Option<String>,
}

/// Disconnect a worker - releases all claims and removes worker.
async fn api_worker_disconnect(
    State(state): State<DashboardServer>,
    Path(worker_id): Path<String>,
    Form(form): Form<DisconnectForm>,
) -> Html<String> {
    let final_status = form.final_status.as_deref().unwrap_or("pending");

    match state.db().unregister_worker(&worker_id, final_status) {
        Ok(summary) => {
            // Return updated workers list
            let workers = state
                .db()
                .list_workers_info(&state.states_config)
                .unwrap_or_default();
            if workers.is_empty() {
                return Html(format!(
                    r#"<div class="empty-state">Worker '{}' disconnected. {} tasks released as {}. No workers remaining.</div>"#,
                    html_escape(&worker_id),
                    summary.tasks_released,
                    final_status
                ));
            }

            // Re-render the workers list (simplified - redirect to refresh)
            api_workers_list(State(state)).await
        }
        Err(e) => Html(format!(
            r#"<div class="empty-state" style="color: var(--accent);">Error disconnecting worker: {}</div>"#,
            html_escape(&e.to_string())
        )),
    }
}

/// Cleanup stale workers endpoint.
async fn api_workers_cleanup(State(state): State<DashboardServer>) -> Html<String> {
    let timeout_seconds = crate::types::SEAT_DROP_AFTER_S;
    let final_status = "pending";

    match state
        .db()
        .cleanup_stale_workers(timeout_seconds, final_status)
    {
        Ok(summary) => {
            if summary.workers_evicted == 0 {
                Html(r#"<span class="badge badge-info">No stale workers</span>"#.to_string())
            } else {
                Html(format!(
                    r#"<span class="badge badge-success">{} evicted, {} tasks released</span>"#,
                    summary.workers_evicted, summary.tasks_released
                ))
            }
        }
        Err(e) => Html(format!(
            r#"<span class="badge badge-error">Error: {}</span>"#,
            html_escape(&e.to_string())
        )),
    }
}

/// Tasks page - serves the tasks list page.
async fn tasks_page() -> Html<String> {
    page(templates::TASKS_TEMPLATE)
}

/// Activity page - serves the activity feed page.
async fn activity_page() -> Html<String> {
    page(templates::ACTIVITY_TEMPLATE)
}

/// Query parameters for activity list API.
#[derive(Debug, serde::Deserialize)]
struct ActivityListParams {
    event_type: Option<String>,
    status: Option<String>,
    worker: Option<String>,
    task: Option<String>,
    page: Option<i32>,
    limit: Option<i32>,
}

/// Activity stats API endpoint for htmx - returns HTML fragment.
async fn api_activity_stats(State(state): State<DashboardServer>) -> Html<String> {
    let stats =
        state
            .db()
            .get_activity_stats()
            .unwrap_or_else(|_| crate::db::dashboard::ActivityStats {
                total_events_24h: 0,
                transitions_24h: 0,
                file_events_24h: 0,
                active_workers: 0,
                events_by_status: std::collections::HashMap::new(),
            });

    Html(format!(
        r#"
        <div class="stats-row">
            <div class="stat-card">
                <div class="stat-value">{}</div>
                <div class="stat-label">Events (24h)</div>
            </div>
            <div class="stat-card">
                <div class="stat-value">{}</div>
                <div class="stat-label">Task Transitions</div>
            </div>
            <div class="stat-card">
                <div class="stat-value">{}</div>
                <div class="stat-label">File Events</div>
            </div>
            <div class="stat-card">
                <div class="stat-value">{}</div>
                <div class="stat-label">Active Workers</div>
            </div>
        </div>
    "#,
        stats.total_events_24h, stats.transitions_24h, stats.file_events_24h, stats.active_workers
    ))
}

/// Activity list API endpoint for htmx - returns HTML fragment.
async fn api_activity_list(
    State(state): State<DashboardServer>,
    Query(params): Query<ActivityListParams>,
) -> Html<String> {
    let query = ActivityListQuery {
        event_type: params.event_type.filter(|s| !s.is_empty()),
        status: params.status.filter(|s| !s.is_empty()),
        worker: params.worker.filter(|s| !s.is_empty()),
        task: params.task.filter(|s| !s.is_empty()),
        page: params.page.unwrap_or(1).max(1),
        limit: params.limit.unwrap_or(50).clamp(10, 100),
    };

    let result = match state.db().query_activity(&query) {
        Ok(r) => r,
        Err(_) => {
            return Html(r#"<div class="empty-state">Error loading activity</div>"#.to_string());
        }
    };

    if result.events.is_empty() {
        return Html(
            r#"<div class="empty-state">No activity matches the current filters</div>"#.to_string(),
        );
    }

    let now = now_ms();
    let mut html = String::from(r#"<div class="activity-feed">"#);

    for event in &result.events {
        let (event_icon, event_class, event_label) = match event.event_type {
            crate::db::dashboard::ActivityEventType::TaskTransition => {
                let status = event.to_status.as_deref().unwrap_or("unknown");
                let icon = match status {
                    "completed" => "&#10003;",
                    "working" => "&#9654;",
                    "pending" => "&#9679;",
                    "failed" => "&#10007;",
                    "cancelled" => "&#10008;",
                    "assigned" => "&#10148;",
                    _ => "&#8594;",
                };
                (icon, "event-type-transition", status)
            }
            crate::db::dashboard::ActivityEventType::FileClaim => {
                ("&#128274;", "event-type-claim", "claimed")
            }
            crate::db::dashboard::ActivityEventType::FileRelease => {
                ("&#128275;", "event-type-release", "released")
            }
        };

        // Build description
        let description = match event.event_type {
            crate::db::dashboard::ActivityEventType::TaskTransition => {
                let task_id = event.task_id.as_deref().unwrap_or("unknown");
                let task_short = truncate_string(task_id, 30);
                let status = event.to_status.as_deref().unwrap_or("unknown");
                format!(
                    r#"Task <a href="/tasks/{}" class="task-link">{}</a> transitioned to <span class="badge badge-{}">{}</span>"#,
                    html_escape(task_id),
                    html_escape(&task_short),
                    match status {
                        "completed" => "success",
                        "working" => "info",
                        "pending" => "pending",
                        "failed" => "error",
                        "cancelled" => "warning",
                        "assigned" => "assigned",
                        _ => "warning",
                    },
                    status
                )
            }
            crate::db::dashboard::ActivityEventType::FileClaim => {
                let file_path = event.file_path.as_deref().unwrap_or("unknown");
                let file_short = truncate_start(file_path, 40);
                format!(
                    r#"File <span class="file-path">{}</span> was marked"#,
                    html_escape(&file_short)
                )
            }
            crate::db::dashboard::ActivityEventType::FileRelease => {
                let file_path = event.file_path.as_deref().unwrap_or("unknown");
                let file_short = truncate_start(file_path, 40);
                format!(
                    r#"File <span class="file-path">{}</span> was unmarked"#,
                    html_escape(&file_short)
                )
            }
        };

        // Worker info
        let worker_html = match &event.worker_id {
            Some(worker) => format!(
                r#"by <a href="/workers" class="worker-link">{}</a>"#,
                html_escape(worker)
            ),
            None => String::new(),
        };

        // Reason if available
        let reason_html = match &event.reason {
            Some(reason) if !reason.is_empty() => format!(
                r#" <span class="activity-details">- {}</span>"#,
                html_escape(reason)
            ),
            _ => String::new(),
        };

        // Time ago
        let time_ago = format_time_ago(now - event.timestamp);

        html.push_str(&format!(
            r#"<div class="activity-item">
                <span class="event-type {event_class}">
                    <span class="event-icon">{event_icon}</span>
                    {event_label}
                </span>
                <div class="activity-meta">
                    <span class="activity-description">{description} {worker_html}</span>
                    {reason_html}
                </div>
                <span class="activity-time" data-timestamp="{timestamp}">{time_text}</span>
            </div>"#,
            event_class = event_class,
            event_icon = event_icon,
            event_label = event_label,
            description = description,
            worker_html = worker_html,
            reason_html = reason_html,
            timestamp = event.timestamp,
            time_text = time_ago.0,
        ));
    }

    html.push_str("</div>");

    // Pagination
    if result.total_pages > 1 {
        let start = ((result.page - 1) * result.limit + 1) as i64;
        let end = (start - 1 + result.events.len() as i64).min(result.total);

        html.push_str(&format!(
            r#"<div class="pagination">
                <div class="pagination-info">
                    Showing {start} - {end} of {total} events
                </div>
                <div class="pagination-controls">
                    <button onclick="goToPage(1)" {first_disabled}>First</button>
                    <button onclick="goToPage({prev_page})" {prev_disabled}>Prev</button>
                    <span class="page-number">{page}</span>
                    <button onclick="goToPage({next_page})" {next_disabled}>Next</button>
                    <button onclick="goToPage({total_pages})" {last_disabled}>Last</button>
                </div>
            </div>"#,
            start = start,
            end = end,
            total = result.total,
            page = result.page,
            prev_page = (result.page - 1).max(1),
            next_page = (result.page + 1).min(result.total_pages),
            total_pages = result.total_pages,
            first_disabled = if result.page <= 1 { "disabled" } else { "" },
            prev_disabled = if result.page <= 1 { "disabled" } else { "" },
            next_disabled = if result.page >= result.total_pages {
                "disabled"
            } else {
                ""
            },
            last_disabled = if result.page >= result.total_pages {
                "disabled"
            } else {
                ""
            },
        ));
    }

    Html(html)
}

/// Format a timestamp in milliseconds to ISO 8601.
fn format_timestamp(ms: Option<i64>) -> String {
    match ms {
        Some(ts) => crate::types::ms_to_iso(ts),
        None => "-".to_string(),
    }
}

/// Task detail page - serves the full task view with edit form.
async fn task_detail_page(
    State(state): State<DashboardServer>,
    Path(task_id): Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    // Get task from database
    let task = match state.db().get_task(&task_id) {
        Ok(Some(t)) => t,
        Ok(None) => {
            return Html(format!(
                r#"<!DOCTYPE html><html><head><title>Task Not Found</title></head>
                <body style="background:#1a1a2e;color:#eaeaea;font-family:system-ui;padding:2rem;">
                <h1>Task Not Found</h1><p>Task with ID '{}' does not exist.</p>
                <a href="/tasks" style="color:#e94560;">Back to Tasks</a></body></html>"#,
                html_escape(&task_id)
            ));
        }
        Err(_) => {
            return Html(
                r#"<!DOCTYPE html><html><head><title>Error</title></head>
                <body style="background:#1a1a2e;color:#eaeaea;font-family:system-ui;padding:2rem;">
                <h1>Error</h1><p>Failed to load task.</p>
                <a href="/tasks" style="color:#e94560;">Back to Tasks</a></body></html>"#
                    .to_string(),
            );
        }
    };

    // Get parent task
    let parent_html = match state.db().get_parent(&task_id) {
        Ok(Some(parent_id)) => format!(
            r#"<a href="/tasks/{}">{}</a>"#,
            html_escape(&parent_id),
            html_escape(&parent_id)
        ),
        _ => "-".to_string(),
    };

    // Get blocked by (tasks that block this one)
    let blocked_by = state.db().get_blockers(&task_id).unwrap_or_default();
    let blocked_by_html = if blocked_by.is_empty() {
        r#"<li class="empty-state">No blocking dependencies</li>"#.to_string()
    } else {
        blocked_by
            .iter()
            .map(|id| {
                format!(
                    r#"<li><a href="/tasks/{}">{}</a></li>"#,
                    html_escape(id),
                    html_escape(id)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Get blocks (tasks this one blocks)
    let blocks = state.db().get_blocking(&task_id).unwrap_or_default();
    let blocks_html = if blocks.is_empty() {
        r#"<li class="empty-state">No tasks blocked</li>"#.to_string()
    } else {
        blocks
            .iter()
            .map(|id| {
                format!(
                    r#"<li><a href="/tasks/{}">{}</a></li>"#,
                    html_escape(id),
                    html_escape(id)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // The groups of seats which worked on it together ( V033 ): what they said to each other.
    let groups: String = (state
        .db()
        .groups_of_task(&task_id)
        .unwrap_or_default()
        .iter())
    .map(|g| {
        format!(
            r#"<li><a href="/groups/{0}">{0}</a> {1} messages</li>"#,
            html_escape(&g.id),
            g.messages
        )
    })
    .collect();
    let groups_html = if groups.is_empty() {
        groups
    } else {
        format!(
            r#"<div class="card"><h2 class="card-title">Worked on together</h2><ul class="dep-list">{groups}</ul></div>"#
        )
    };

    // Status badge class
    let status_badge = match task.status.as_str() {
        "completed" => "badge-success",
        "working" => "badge-info",
        "failed" => "badge-error",
        "pending" => "badge-pending",
        "assigned" => "badge-info",
        "cancelled" => "badge-warning",
        _ => "badge-warning",
    };

    // Tags display
    let tags_html = if task.tags.is_empty() {
        "-".to_string()
    } else {
        task.tags
            .iter()
            .map(|t| format!(r#"<span class="tag">{}</span>"#, html_escape(t)))
            .collect::<Vec<_>>()
            .join(" ")
    };

    let tags_raw = task.tags.join(", ");

    // Owner display
    let owner_html = task
        .worker_id
        .as_deref()
        .map(html_escape)
        .unwrap_or_else(|| "-".to_string());

    // Title display
    let title = task.title.as_str();
    let title_display = if title.is_empty() { &task.id } else { title };

    // Description
    let description = task.description.as_deref().unwrap_or("");
    let description_escaped = html_escape(description);

    // Status select options
    let status_pending = if task.status == "pending" {
        "selected"
    } else {
        ""
    };
    let status_assigned = if task.status == "assigned" {
        "selected"
    } else {
        ""
    };
    let status_working = if task.status == "working" {
        "selected"
    } else {
        ""
    };
    let status_testing = if task.status == "testing" {
        "selected"
    } else {
        ""
    };
    let status_completed = if task.status == "completed" {
        "selected"
    } else {
        ""
    };
    let status_failed = if task.status == "failed" {
        "selected"
    } else {
        ""
    };
    let status_cancelled = if task.status == "cancelled" {
        "selected"
    } else {
        ""
    };

    // Check for message from form submission
    let message = params
        .get("msg")
        .map(|m| {
            let (class, text) = if let Some(stripped) = m.strip_prefix("success:") {
                ("message-success", stripped)
            } else if let Some(stripped) = m.strip_prefix("error:") {
                ("message-error", stripped)
            } else {
                ("message-success", m.as_str())
            };
            format!(
                r#"<div class="message {}">{}</div>"#,
                class,
                html_escape(text)
            )
        })
        .unwrap_or_default();

    // Load and render template
    let Html(template) = page(templates::TASK_DETAIL_TEMPLATE);
    let html = template
        .replace("{{task_id}}", &html_escape(&task.id))
        .replace("{{task_title}}", &html_escape(title_display))
        .replace("{{task_status}}", &task.status)
        .replace("{{status_badge}}", status_badge)
        .replace("{{task_priority}}", &task.priority.to_string())
        .replace("{{task_owner}}", &owner_html)
        .replace("{{task_parent}}", &parent_html)
        .replace("{{task_tags}}", &tags_html)
        .replace("{{task_tags_raw}}", &html_escape(&tags_raw))
        .replace("{{task_description}}", &description_escaped)
        .replace("{{task_description_raw}}", &html_escape(description))
        .replace("{{created_at}}", &format_timestamp(Some(task.created_at)))
        .replace("{{updated_at}}", &format_timestamp(Some(task.updated_at)))
        .replace("{{started_at}}", &format_timestamp(task.started_at))
        .replace("{{claimed_at}}", &format_timestamp(task.claimed_at))
        .replace("{{completed_at}}", &format_timestamp(task.completed_at))
        .replace("{{blocked_by}}", &blocked_by_html)
        .replace("{{blocks}}", &blocks_html)
        .replace("{{groups}}", &groups_html)
        .replace("{{status_pending}}", status_pending)
        .replace("{{status_assigned}}", status_assigned)
        .replace("{{status_working}}", status_working)
        .replace("{{status_completed}}", status_completed)
        .replace("{{status_testing}}", status_testing)
        .replace("{{status_failed}}", status_failed)
        .replace("{{status_cancelled}}", status_cancelled)
        .replace("{{message}}", &message);

    Html(html)
}

/// Form data for task updates.
#[derive(Debug, serde::Deserialize)]
struct TaskUpdateForm {
    status: Option<String>,
    priority: Option<i32>,
    tags: Option<String>,
    description: Option<String>,
}

/// Handle task update form submission.
async fn task_update_handler(
    State(state): State<DashboardServer>,
    Path(task_id): Path<String>,
    Form(form): Form<TaskUpdateForm>,
) -> impl IntoResponse {
    // Parse tags from comma-separated string
    let new_tags: Option<Vec<String>> = form.tags.as_ref().map(|t| {
        t.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    });

    // Use dashboard-specific update method
    match state.db().dashboard_update_task(
        &task_id,
        form.status.as_deref(),
        form.priority,
        form.description.as_deref(),
        new_tags,
    ) {
        Ok(()) => Html(
            r#"<div class="message message-success">Task updated successfully</div>"#.to_string(),
        ),
        Err(e) => Html(format!(
            r#"<div class="message message-error">Failed to update task: {}</div>"#,
            html_escape(&e.to_string())
        )),
    }
}

/// Handle task deletion.
async fn task_delete_handler(
    State(state): State<DashboardServer>,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    match state.db().dashboard_delete_task(&task_id) {
        Ok(()) => {
            // Redirect to tasks list with success message
            Redirect::to("/tasks?deleted=1")
        }
        Err(e) => {
            // Redirect back to task with error message
            Redirect::to(&format!(
                "/tasks/{}?msg=error:{}",
                urlencoding::encode(&task_id),
                urlencoding::encode(&e.to_string())
            ))
        }
    }
}

/// Request body for bulk operations.
#[derive(Debug, serde::Deserialize)]
struct BulkOperationRequest {
    action: String,
    task_ids: Vec<String>,
    status: Option<String>,
}

/// Response for bulk operations.
#[derive(Debug, serde::Serialize)]
struct BulkOperationResponse {
    success: bool,
    affected: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Query parameters for task list.
#[derive(Debug, serde::Deserialize)]
struct TaskListParams {
    status: Option<String>,
    phase: Option<String>,
    tags: Option<String>,
    parent: Option<String>,
    owner: Option<String>,
    /// "true": only tasks in work ( timed states: working, assigned ). Absent: every task ( no filter
    /// shows everything, history included ).
    active_only: Option<String>,
    sort: Option<String>,
    page: Option<i32>,
    limit: Option<i32>,
}

/// Task list API endpoint for htmx - returns HTML fragment with table and pagination.
async fn api_tasks_list(
    State(state): State<DashboardServer>,
    Query(params): Query<TaskListParams>,
) -> Html<String> {
    // Parse sort parameter (format: "field_direction", e.g., "priority_desc")
    let (sort_by, sort_order) = params
        .sort
        .as_deref()
        .and_then(|s| s.rsplit_once('_'))
        .map(|(field, order)| (field.to_string(), order.to_string()))
        .unwrap_or_else(|| ("priority".to_string(), "desc".to_string()));

    // No filter shows every task; "only in work" narrows to the timed states.
    let active_only = params
        .active_only
        .as_ref()
        .is_some_and(|s| s == "true" || s == "1");

    let (timed_filter, timed_states) = if active_only {
        let timed: Vec<String> = state
            .states_config()
            .state_names()
            .into_iter()
            .filter(|s| state.states_config().is_timed_state(s))
            .map(|s| s.to_string())
            .collect();
        (Some(true), timed)
    } else {
        (None, Vec::new())
    };

    let query = TaskListQuery {
        status: params.status.filter(|s| !s.is_empty()),
        phase: params.phase.filter(|s| !s.is_empty()),
        tags: params.tags.filter(|s| !s.is_empty()),
        parent: params.parent.filter(|s| !s.is_empty()),
        owner: params.owner.filter(|s| !s.is_empty()),
        timed_filter,
        timed_states,
        sort_by,
        sort_order,
        page: params.page.unwrap_or(1).max(1),
        limit: params.limit.unwrap_or(100).clamp(10, 500),
    };

    let result = match state.db().query_tasks(&query) {
        Ok(r) => r,
        Err(_) => return Html(r#"<div class="empty-state">Error loading tasks</div>"#.to_string()),
    };

    if result.tasks.is_empty() {
        return Html(
            r#"<div class="empty-state">No tasks match the current filters</div>"#.to_string(),
        );
    }

    let mut html = String::from(
        r#"<table>
        <thead>
            <tr>
                <th class="checkbox-col"><input type="checkbox" id="select-all-checkbox" class="task-checkbox" onchange="onSelectAllChange(this)"></th>
                <th class="sortable">ID</th>
                <th class="sortable">Title</th>
                <th class="sortable">Status</th>
                <th class="sortable">Priority</th>
                <th>Tags</th>
                <th>Owner</th>
            </tr>
        </thead>
        <tbody>"#,
    );

    for task in &result.tasks {
        let badge_class = match task.status.as_str() {
            "completed" => "badge-success",
            "working" => "badge-info",
            "failed" => "badge-error",
            "pending" => "badge-pending",
            "assigned" => "badge-assigned",
            "cancelled" => "badge-warning",
            _ => "badge-warning",
        };

        let priority_class = if task.priority >= 8 {
            "priority-high"
        } else if task.priority >= 4 {
            "priority-normal"
        } else {
            "priority-low"
        };

        let title_display = task
            .title
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(|t| truncate_string(t, 50))
            .unwrap_or_else(|| "-".to_string());

        // Parse tags (stored as JSON array string)
        let tags_html = if task.tags.is_empty() || task.tags == "[]" {
            String::new()
        } else {
            // Try to parse as JSON array, fall back to displaying as-is
            match serde_json::from_str::<Vec<String>>(&task.tags) {
                Ok(tags) => tags
                    .iter()
                    .take(3) // Limit to 3 visible tags
                    .map(|t| format!(r#"<span class="tag">{}</span>"#, html_escape(t)))
                    .collect::<Vec<_>>()
                    .join(""),
                Err(_) => task.tags.clone(),
            }
        };

        let owner_display = task
            .worker_id
            .as_deref()
            .map(html_escape)
            .unwrap_or_else(|| "-".to_string());

        html.push_str(&format!(
            r#"<tr>
                <td class="checkbox-col"><input type="checkbox" class="task-checkbox" data-task-id="{id}" onchange="onTaskCheckboxChange(this, '{id}')"></td>
                <td class="task-id"><a href="/tasks/{id}">{id_short}</a></td>
                <td class="task-title" title="{title_full}">{title}</td>
                <td><span class="badge {badge_class}">{status}</span></td>
                <td class="{priority_class}">{priority}</td>
                <td class="task-tags">{tags}</td>
                <td>{owner}</td>
            </tr>"#,
            id = html_escape(&task.id),
            id_short = truncate_string(&task.id, 20),
            title = html_escape(&title_display),
            title_full = html_escape(task.title.as_deref().unwrap_or("")),
            badge_class = badge_class,
            status = task.status,
            priority_class = priority_class,
            priority = task.priority,
            tags = tags_html,
            owner = owner_display,
        ));
    }

    html.push_str("</tbody></table>");

    // Pagination
    let start = ((result.page - 1) * result.limit + 1) as i64;
    let end = (start - 1 + result.tasks.len() as i64).min(result.total);

    html.push_str(&format!(
        r#"<div class="pagination">
            <div class="pagination-info">
                Showing {start} - {end} of {total} tasks
            </div>
            <div class="pagination-controls">
                <button onclick="goToPage(1)" {first_disabled}>First</button>
                <button onclick="goToPage({prev_page})" {prev_disabled}>Prev</button>
                <span class="page-number">{page}</span>
                <button onclick="goToPage({next_page})" {next_disabled}>Next</button>
                <button onclick="goToPage({total_pages})" {last_disabled}>Last</button>
            </div>
        </div>"#,
        start = start,
        end = end,
        total = result.total,
        page = result.page,
        prev_page = (result.page - 1).max(1),
        next_page = (result.page + 1).min(result.total_pages),
        total_pages = result.total_pages,
        first_disabled = if result.page <= 1 { "disabled" } else { "" },
        prev_disabled = if result.page <= 1 { "disabled" } else { "" },
        next_disabled = if result.page >= result.total_pages {
            "disabled"
        } else {
            ""
        },
        last_disabled = if result.page >= result.total_pages {
            "disabled"
        } else {
            ""
        },
    ));

    Html(html)
}

/// Query parameters for task search.
#[derive(Debug, serde::Deserialize)]
struct TaskSearchParams {
    q: Option<String>,
    status: Option<String>,
    limit: Option<i32>,
}

/// Task search API endpoint for htmx - returns HTML fragment with search results.
/// When query is empty, returns all tasks (filtered by status if provided).
async fn api_tasks_search(
    State(state): State<DashboardServer>,
    Query(params): Query<TaskSearchParams>,
) -> Html<String> {
    let query = params.q.filter(|s| !s.is_empty());

    // If no query text, fall back to listing all tasks with optional status filter
    if query.is_none() {
        let list_query = TaskListQuery {
            status: params.status.clone().filter(|s| !s.is_empty()),
            phase: None,
            tags: None,
            parent: None,
            owner: None,
            timed_filter: None, // Search shows all tasks
            timed_states: Vec::new(),
            sort_by: "priority".to_string(),
            sort_order: "desc".to_string(),
            page: 1,
            limit: params.limit.unwrap_or(50).clamp(10, 100),
        };

        let result = match state.db().query_tasks(&list_query) {
            Ok(r) => r,
            Err(_) => {
                return Html(r#"<div class="empty-state">Error loading tasks</div>"#.to_string());
            }
        };

        if result.tasks.is_empty() {
            return Html(r#"<div class="empty-state">No tasks found</div>"#.to_string());
        }

        // Return simple table without search-specific columns (score)
        let mut html = format!(
            r#"<div style="margin-bottom: 1rem; color: var(--text-secondary);">
                Showing {} tasks{}
            </div>
            <table>
            <thead>
                <tr>
                    <th>ID</th>
                    <th>Title</th>
                    <th>Status</th>
                    <th>Priority</th>
                </tr>
            </thead>
            <tbody>"#,
            result.tasks.len(),
            params
                .status
                .as_ref()
                .map(|s| format!(" (status: {})", s))
                .unwrap_or_default()
        );

        for task in &result.tasks {
            let badge_class = match task.status.as_str() {
                "completed" => "badge-success",
                "working" => "badge-info",
                "failed" => "badge-error",
                "pending" => "badge-pending",
                "assigned" => "badge-assigned",
                "cancelled" => "badge-warning",
                _ => "badge-warning",
            };

            let title_display = task
                .title
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(|t| truncate_string(t, 60))
                .unwrap_or_else(|| "-".to_string());

            html.push_str(&format!(
                r#"<tr>
                    <td class="task-id"><a href="/tasks/{id}">{id_short}</a></td>
                    <td class="task-title">{title}</td>
                    <td><span class="badge {badge_class}">{status}</span></td>
                    <td>{priority}</td>
                </tr>"#,
                id = html_escape(&task.id),
                id_short = truncate_string(&task.id, 20),
                title = html_escape(&title_display),
                badge_class = badge_class,
                status = task.status,
                priority = task.priority,
            ));
        }

        html.push_str("</tbody></table>");
        return Html(html);
    }

    let query = query.unwrap();

    let status_filter = params.status.as_deref().filter(|s| !s.is_empty());
    let limit = params.limit.unwrap_or(50).clamp(10, 100);

    let results = match state
        .db()
        .search_tasks(&query, Some(limit), 0, false, status_filter)
    {
        Ok(r) => r,
        Err(e) => {
            // Handle FTS5 query syntax errors gracefully
            let error_msg = e.to_string();
            if error_msg.contains("fts5")
                || error_msg.contains("syntax")
                || error_msg.contains("MATCH")
            {
                return Html(format!(
                    r#"<div class="empty-state">Invalid search syntax: {}<br><br>
                    <small>Try: simple words, "exact phrase", prefix*, title:word, AND/OR/NOT</small></div>"#,
                    html_escape(&error_msg)
                ));
            }
            return Html(format!(
                r#"<div class="empty-state">Search error: {}</div>"#,
                html_escape(&error_msg)
            ));
        }
    };

    if results.is_empty() {
        return Html(format!(
            r#"<div class="empty-state">No tasks found matching "{}"</div>"#,
            html_escape(&query)
        ));
    }

    let mut html = format!(
        r#"<div style="margin-bottom: 1rem; color: var(--text-secondary);">
            Found {} results for "{}"
        </div>
        <table>
        <thead>
            <tr>
                <th>ID</th>
                <th>Title/Snippet</th>
                <th>Status</th>
                <th>Score</th>
            </tr>
        </thead>
        <tbody>"#,
        results.len(),
        html_escape(&query)
    );

    for result in &results {
        let badge_class = match result.status.as_str() {
            "completed" => "badge-success",
            "working" => "badge-info",
            "failed" => "badge-error",
            "pending" => "badge-pending",
            "assigned" => "badge-assigned",
            "cancelled" => "badge-warning",
            _ => "badge-warning",
        };

        // Use title_snippet which has <mark> tags for highlighting
        let title_display = if result.title_snippet.is_empty() {
            html_escape(&result.title)
        } else {
            // title_snippet already has HTML <mark> tags, so don't escape the marks
            result
                .title_snippet
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace("&lt;mark&gt;", "<mark>")
                .replace("&lt;/mark&gt;", "</mark>")
        };

        // Format score (lower is better in BM25)
        let score_display = format!("{:.2}", -result.score);

        html.push_str(&format!(
            r#"<tr class="search-result">
                <td class="task-id"><a href="/tasks/{id}">{id_short}</a></td>
                <td class="task-title">{title}</td>
                <td><span class="badge {badge_class}">{status}</span></td>
                <td class="search-score">{score}</td>
            </tr>"#,
            id = html_escape(&result.task_id),
            id_short = truncate_string(&result.task_id, 20),
            title = title_display,
            badge_class = badge_class,
            status = result.status,
            score = score_display,
        ));
    }

    html.push_str("</tbody></table>");

    Html(html)
}

/// API endpoint to get available phases (distinct phases from existing tasks).
async fn api_tasks_phases(State(state): State<DashboardServer>) -> Json<Vec<String>> {
    match state.db().get_available_phases() {
        Ok(phases) => Json(phases),
        Err(_) => Json(Vec::new()),
    }
}

/// Response for states configuration endpoint.
#[derive(serde::Serialize)]
struct StatesConfigResponse {
    /// All valid state names.
    states: Vec<String>,
    /// States that are timed (time spent is tracked).
    timed_states: Vec<String>,
    /// States that are untimed.
    untimed_states: Vec<String>,
}

/// API endpoint to get states configuration (for timed/untimed filtering).
async fn api_states_config(State(state): State<DashboardServer>) -> Json<StatesConfigResponse> {
    let config = state.states_config();
    let states: Vec<String> = config
        .state_names()
        .into_iter()
        .map(|s| s.to_string())
        .collect();
    let timed_states: Vec<String> = states
        .iter()
        .filter(|s| config.is_timed_state(s))
        .cloned()
        .collect();
    let untimed_states: Vec<String> = states
        .iter()
        .filter(|s| !config.is_timed_state(s))
        .cloned()
        .collect();

    Json(StatesConfigResponse {
        states,
        timed_states,
        untimed_states,
    })
}

/// Bulk operations API endpoint - handles delete, status change, and force-release.
async fn api_tasks_bulk(
    State(state): State<DashboardServer>,
    Json(request): Json<BulkOperationRequest>,
) -> Json<BulkOperationResponse> {
    if request.task_ids.is_empty() {
        return Json(BulkOperationResponse {
            success: false,
            affected: 0,
            error: Some("No task IDs provided".to_string()),
        });
    }

    let mut affected = 0;
    let mut last_error: Option<String> = None;

    match request.action.as_str() {
        "delete" => {
            for task_id in &request.task_ids {
                match state.db().dashboard_delete_task(task_id) {
                    Ok(()) => affected += 1,
                    Err(e) => last_error = Some(e.to_string()),
                }
            }
        }
        "change_status" => {
            let status = match &request.status {
                Some(s) => s.as_str(),
                None => {
                    return Json(BulkOperationResponse {
                        success: false,
                        affected: 0,
                        error: Some("No status provided for change_status action".to_string()),
                    });
                }
            };
            for task_id in &request.task_ids {
                match state
                    .db()
                    .dashboard_update_task(task_id, Some(status), None, None, None)
                {
                    Ok(()) => affected += 1,
                    Err(e) => last_error = Some(e.to_string()),
                }
            }
        }
        "force_release" => {
            // Force release claims by setting status to pending and clearing owner
            for task_id in &request.task_ids {
                match state.db().dashboard_force_release_task(task_id) {
                    Ok(()) => affected += 1,
                    Err(e) => last_error = Some(e.to_string()),
                }
            }
        }
        _ => {
            return Json(BulkOperationResponse {
                success: false,
                affected: 0,
                error: Some(format!("Unknown action: {}", request.action)),
            });
        }
    }

    Json(BulkOperationResponse {
        success: affected > 0,
        affected,
        error: if affected < request.task_ids.len() {
            last_error
        } else {
            None
        },
    })
}

/// Escape HTML special characters.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The narrow-window and phone rules every page links ( templates/responsive.css ).
async fn responsive_css() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8")],
        super::templates::RESPONSIVE_CSS,
    )
}

/// The script every page links, which labels table cells for the phone layout ( templates/responsive.js ).
async fn responsive_js() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/javascript; charset=utf-8",
        )],
        super::templates::RESPONSIVE_JS,
    )
}

/// Health check endpoint.
async fn health() -> impl IntoResponse {
    Json(HealthResponse {
        status: "healthy",
        version: env!("CARGO_PKG_VERSION"),
    })
}

/// API root - returns available endpoints.
async fn api_root() -> impl IntoResponse {
    Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "endpoints": {
            "health": "/api/health",
            "tasks": "/api/tasks (coming soon)",
            "agents": "/api/agents (coming soon)",
        }
    }))
}

/// File marks page - serves the file marks coordination page.
/// Findings page - the project issue database's chart ( G3 ).
async fn findings_page() -> Html<String> {
    page(templates::FINDINGS_TEMPLATE)
}

/// `GET /api/findings?project=&class=&set=&state=&closed_since=&closed_until=`: the findings as JSON rows.
async fn api_findings(
    State(state): State<DashboardServer>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut args = serde_json::Map::new();
    for k in [
        "project",
        "class",
        "set",
        "state",
        "closed_since",
        "closed_until",
    ] {
        if let Some(v) = params.get(k).filter(|v| !v.trim().is_empty()) {
            args.insert(k.to_string(), serde_json::Value::String(v.clone()));
        }
    }
    args.insert("format".into(), "json".into());
    match crate::tools::grades::findings(
        state.db(),
        &StatesConfig::default(),
        crate::format::OutputFormat::Json,
        serde_json::Value::Object(args),
    ) {
        Ok(crate::format::ToolResult::Json(v)) => axum::Json(v).into_response(),
        Ok(crate::format::ToolResult::Raw(s)) => s.into_response(),
        Err(e) => (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

fn deserialize_opt_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Default, serde::Deserialize)]
struct DashboardGradeRequest {
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    class: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    set: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    effort: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    sanitizer: Option<Option<String>>,
    #[serde(default)]
    unpin: Vec<String>,
    #[serde(default)]
    reason: Option<String>,
}

/// `POST /api/findings/{task_id}/grade`: the owner edits class / set / effort / sanitizer ( pinning each edited field
/// and recording a grade history row graded_by "owner" ) and/or releases pins via `unpin: [field...]`.
async fn api_finding_grade(
    State(state): State<DashboardServer>,
    Path(task_id): Path<String>,
    Json(body): Json<DashboardGradeRequest>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let input = crate::db::grades::GradeInput {
        class: body.class.map(|o| o.unwrap_or_default()),
        set: body.set.map(|o| o.unwrap_or_default()),
        effort: body.effort.map(|o| o.unwrap_or_default()),
        sanitizer: body.sanitizer.map(|o| o.unwrap_or_default()),
        reason: body.reason,
        ..Default::default()
    };
    match state
        .db()
        .grade_task_from_dashboard(&task_id, "owner", &input, &body.unpin)
    {
        Ok(finding) => axum::Json(finding).into_response(),
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.ends_with("not found") {
                axum::http::StatusCode::NOT_FOUND
            } else {
                axum::http::StatusCode::BAD_REQUEST
            };
            (status, axum::Json(serde_json::json!({ "error": msg }))).into_response()
        }
    }
}

/// A seat's page: its live screen, and a box to type to it.
///
/// Its microphone works only on an https address or on this machine itself: asked for at another address, the page
/// sends the browser to TG_DASHBOARD_URL ( the dashboard's https address ), when that is set.
async fn seat_page(
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> axum::response::Response {
    let host = headers.get("host").and_then(|v| v.to_str().ok());
    let base = std::env::var("TG_DASHBOARD_URL").ok();
    match secure_seat_url(host.unwrap_or(""), base.as_deref(), &id) {
        Some(url) => axum::response::Redirect::temporary(&url).into_response(),
        None => page(templates::SEAT_TEMPLATE).into_response(),
    }
}

fn secure_seat_url(host: &str, base: Option<&str>, id: &str) -> Option<String> {
    let base = base?.trim_end_matches('/');
    let secure_host = base.strip_prefix("https://")?;
    let here = ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|h| host == *h || host.starts_with(&format!("{h}:")));
    (!here && host != secure_host).then(|| format!("{base}{}", crate::remote_links::codex_link(id)))
}

/// Whether a request for a seat's screen comes from our own page. The dashboard has no login, and a seat runs commands
/// unasked, so no other web page open in the owner's browser may reach it: not by a form or a script of its own ( the
/// Origin ), nor by a name of its own made to point here ( the Host ).
fn from_our_page(headers: &axum::http::HeaderMap, typing: bool) -> bool {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let Some(host) = get("host") else {
        return false;
    };
    let name = host
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
        .map_or(host, |(n, _)| n)
        .trim_matches(['[', ']']);
    let ours = name.parse::<std::net::IpAddr>().is_ok()
        || !name.contains('.')
        || name.ends_with(".ts.net");
    let same = |o: &str| o == format!("http://{host}") || o == format!("https://{host}");
    ours && get("origin").map_or(!typing, same)
}

fn seat_error(status: axum::http::StatusCode, text: &str) -> axum::response::Response {
    (status, axum::Json(serde_json::json!({ "error": text }))).into_response()
}

const NO_SEAT: &str = "no seat of this name runs";

/// Read, type to or press a key of a seat, here or on a machine of TG_SEAT_HOSTS: `{"screen"}` or `{"ok"}`.
async fn reach_seat(
    db: Arc<crate::db::Database>,
    id: String,
    op: crate::remote_links::SeatOp,
) -> Result<serde_json::Value, (axum::http::StatusCode, &'static str)> {
    use crate::remote_links::{self as rl, SeatOp};
    use axum::http::StatusCode;
    let none = (StatusCode::NOT_FOUND, NO_SEAT);
    tokio::task::spawn_blocking(move || {
        // Any client's session, but only a registered seat's: no other tmux session is reached from here.
        let known = matches!(db.get_worker(&id), Ok(Some(_)));
        let codex = rl::local_codex_seats().remove(&id);
        if let Some(pane) = codex.or_else(|| known.then(|| rl::local_seat_pane(&id)).flatten()) {
            return match op {
                SeatOp::Read => rl::screen(&pane)
                    .map(|t| serde_json::json!({ "screen": t }))
                    .ok_or(none),
                SeatOp::Type(t) => Ok(serde_json::json!({ "ok": rl::type_line(&pane, &t) })),
                SeatOp::Put(t) => Ok(serde_json::json!({ "ok": rl::put(&pane, &t) })),
                SeatOp::Press(k) => Ok(serde_json::json!({ "ok": rl::press(&pane, &k) })),
            };
        }
        let machine = db.seat_machine(&id);
        let host = machine.and_then(|m| rl::seat_hosts().remove(&m));
        let host = host.ok_or(none)?;
        match rl::remote_seat(&host, &id, &op) {
            None => Err((StatusCode::BAD_GATEWAY, "its machine does not answer")),
            Some(v) if v.get("none").is_some() => Err(none),
            Some(v) => Ok(v),
        }
    })
    .await
    .unwrap_or(Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        "the server failed",
    )))
}

/// `GET /api/seat/{id}/screen`: what the seat's terminal shows.
async fn api_seat_screen(
    State(state): State<DashboardServer>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> axum::response::Response {
    if !from_our_page(&headers, false) {
        return seat_error(axum::http::StatusCode::FORBIDDEN, "not from this dashboard");
    }
    match reach_seat(
        Arc::clone(state.db()),
        id,
        crate::remote_links::SeatOp::Read,
    )
    .await
    {
        Ok(v) => axum::Json(v).into_response(),
        Err((status, text)) => seat_error(status, text),
    }
}

#[derive(Debug, serde::Deserialize)]
struct SeatInput {
    text: Option<String>,
    key: Option<String>,
    enter: Option<bool>,
}

/// `POST /api/seat/{id}/type` with `{"text"}` ( a line, sent; with `"enter": false` typed only ) or
/// `{"key"}` ( Enter, Escape, Up, Tab, Space and the like: remote_links::KEYS ).
async fn api_seat_type(
    State(state): State<DashboardServer>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(input): Json<SeatInput>,
) -> axum::response::Response {
    use axum::http::StatusCode;
    if !from_our_page(&headers, true) {
        return seat_error(StatusCode::FORBIDDEN, "not from this dashboard");
    }
    if input.text.as_ref().is_some_and(|t| t.len() > 8000) {
        return seat_error(
            StatusCode::BAD_REQUEST,
            "too long: 8,000 characters at most",
        );
    }
    let op = match (input.text, input.key) {
        (Some(t), None) if input.enter == Some(false) => crate::remote_links::SeatOp::Put(t),
        (Some(t), None) => crate::remote_links::SeatOp::Type(t),
        (None, Some(k)) => crate::remote_links::SeatOp::Press(k),
        _ => return seat_error(StatusCode::BAD_REQUEST, "nothing was typed"),
    };
    match reach_seat(Arc::clone(state.db()), id, op).await {
        Ok(v) if v["ok"] == true => axum::Json(v).into_response(),
        Ok(_) => seat_error(StatusCode::BAD_REQUEST, "nothing was typed"),
        Err((status, text)) => seat_error(status, text),
    }
}

/// Machines page: each machine's load, memory and disks, and who holds its CPUs.
async fn machines_page() -> Html<String> {
    page(templates::MACHINES_TEMPLATE)
}

/// `GET /api/machines`: each machine's CPUs, last stats and open reservations, this one first. `now` is the server's clock.
async fn api_machines(State(state): State<DashboardServer>) -> axum::response::Response {
    use axum::response::IntoResponse;
    // TG_MACHINE: this machine's name, as the tg- tools have it from the same env file.
    let here = std::env::var("TG_MACHINE").ok();
    match state.db().machines_overview(here.as_deref()) {
        Ok(machines) => axum::Json(serde_json::json!({
            "now": crate::db::now_ms(),
            "machines": machines,
        }))
        .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct HistoryQuery {
    hours: Option<i64>,
}

/// `GET /api/machines/history?hours=24`: each machine's temperature, CPU use and time slowed for heat, in some 300 stretches.
async fn api_machine_history(
    State(state): State<DashboardServer>,
    Query(q): Query<HistoryQuery>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let hours = q.hours.unwrap_or(24).clamp(1, 30 * 24);
    let step = match hours {
        ..=6 => 1,
        7..=24 => 5,
        25..=168 => 30,
        _ => 120,
    } * 60_000;
    let now = crate::db::now_ms();
    match state.db().machine_history(now - hours * 3_600_000, step) {
        Ok(machines) => axum::Json(serde_json::json!({
            "now": now, "from": now - hours * 3_600_000, "step": step, "machines": machines,
        }))
        .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Scheduled notices page ( S1 ): list and cancel scheduled notices.
async fn notices_page() -> Html<String> {
    page(templates::NOTICES_TEMPLATE)
}

#[derive(Debug, Default, serde::Deserialize)]
struct ScheduledNoticesQuery {
    #[serde(default)]
    all: bool,
}

/// `GET /api/notices/scheduled`: notices still to go out, soonest first ( `?all=true`: sent and cancelled too ).
async fn api_list_scheduled_notices(
    State(state): State<DashboardServer>,
    Query(q): Query<ScheduledNoticesQuery>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match state.db().list_scheduled_notices(q.all) {
        Ok(rows) => {
            axum::Json(serde_json::json!({ "notices": rows, "count": rows.len() })).into_response()
        }
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `DELETE /api/notices/scheduled/{id}`: cancel a notice still to go out.
async fn api_cancel_scheduled_notice(
    State(state): State<DashboardServer>,
    Path(id): Path<i64>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match state.db().cancel_scheduled_notice(id) {
        Ok(n) => axum::Json(serde_json::json!({ "ok": true, "cancelled": n })).into_response(),
        Err(e) => (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Groups of seats which work together ( V033 ): all of them, or with an id in the path what one of them said.
async fn groups_page() -> Html<String> {
    page(templates::GROUPS_TEMPLATE)
}

async fn api_groups(State(state): State<DashboardServer>) -> axum::response::Response {
    group_answer((state.db().groups(false)).map(|g| Some(serde_json::json!({ "groups": g }))))
}

async fn api_group(
    State(state): State<DashboardServer>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let db = state.db();
    group_answer(db.group(&id).and_then(|g| {
        let Some(g) = g else { return Ok(None) };
        let messages = db.group_messages(&id, 0, 5000)?;
        Ok(Some(
            serde_json::json!({ "group": g, "messages": messages }),
        ))
    }))
}

fn group_answer(r: anyhow::Result<Option<serde_json::Value>>) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let (code, e) = match r {
        Ok(Some(v)) => return axum::Json(v).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "no such group".to_string()),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    (code, axum::Json(serde_json::json!({ "error": e }))).into_response()
}

async fn file_marks_page() -> Html<String> {
    page(templates::FILE_MARKS_TEMPLATE)
}

/// Metrics page - serves the metrics dashboard page.
async fn metrics_page() -> Html<String> {
    page(templates::METRICS_TEMPLATE)
}

/// Quota page - each pool's remaining capacity and its burn rate over time.
async fn quota_page() -> Html<String> {
    page(templates::QUOTA_TEMPLATE)
}

/// The quota poller's state directory: `TASK_GRAPH_QUOTA_DIR`, else `~/.local/share/quota-poller`.
pub fn quota_dir() -> std::path::PathBuf {
    std::env::var_os("TASK_GRAPH_QUOTA_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/share/quota-poller")))
        .unwrap_or_default()
}

/// `GET /api/quota/runs`: what the premium models' readings took of their pool's week, newest first, and on average
/// ( `db::task_runs` ).
async fn api_quota_runs(State(state): State<DashboardServer>) -> axum::response::Response {
    use axum::response::IntoResponse;
    match state.db().task_runs(1000) {
        Ok(runs) => {
            let stretches = crate::db::task_runs::stretches(&runs);
            let averages = crate::db::task_runs::reading_averages(&stretches);
            axum::Json(serde_json::json!({ "stretches": stretches, "averages": averages }))
                .into_response()
        }
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Settings page - when each pool's seats wind down and stand down, and whether its credits may be used ( the quota
/// poller's settings.json ).
async fn settings_page() -> Html<String> {
    page(templates::SETTINGS_TEMPLATE)
}

/// What the settings page shows: the file, checked, and the defaults an empty box means. The defaults are the
/// policy the poller last polled with ( `last.json` in its state directory ), else its `config.json` there, else
/// `qc.DEFAULT_POLICY`'s.
fn settings_view(dir: &std::path::Path, settings: serde_json::Value) -> serde_json::Value {
    let read = |name: &str| -> Option<serde_json::Value> {
        std::fs::read_to_string(dir.join(name))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .filter(|v| v.get("policy").is_some())
    };
    let cfg = read("last.json")
        .or_else(|| read("config.json"))
        .unwrap_or(serde_json::Value::Null);
    let mut policy = serde_json::json!({"stand_down_pct_credits": 1, "stand_down_pct_no_credits": 2,
                                        "wind_down_minutes": 30, "stand_down_minutes": 10});
    for k in [
        "stand_down_pct_credits",
        "stand_down_pct_no_credits",
        "wind_down_minutes",
        "stand_down_minutes",
    ] {
        if let Some(v) = cfg
            .get("policy")
            .and_then(|p| p.get(k))
            .filter(|v| v.is_number())
        {
            policy[k] = v.clone();
        }
    }
    serde_json::json!({
        "path": dir.join(quota_settings::SETTINGS_FILE).display().to_string(),
        "pools": quota_settings::POOLS,
        "settings": settings,
        "policy": policy,
    })
}

/// Settings API: the file as `qc.load_settings` reads it, with the defaults ( see `settings_view` ).
async fn api_settings() -> Json<serde_json::Value> {
    let dir = quota_dir();
    let res = tokio::task::spawn_blocking(move || {
        let s = quota_settings::load_settings(&dir.join(quota_settings::SETTINGS_FILE));
        settings_view(&dir, s)
    })
    .await
    .unwrap_or(serde_json::Value::Null);
    Json(res)
}

/// Save the settings: checked as `qc.save_settings` checks them, written whole; answers what was written.
async fn api_settings_save(
    Json(raw): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let dir = quota_dir();
    tokio::task::spawn_blocking(move || {
        let s = quota_settings::save_settings(&dir.join(quota_settings::SETTINGS_FILE), &raw)?;
        Ok::<_, std::io::Error>(settings_view(&dir, s))
    })
    .await
    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map(Json)
    .map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Not saved: {e}"),
        )
    })
}

#[derive(Debug, serde::Deserialize)]
struct QuotaSeriesQuery {
    hours: Option<u32>,
}

#[derive(Debug, serde::Deserialize)]
struct QuotaReading {
    observed_at: Option<i64>,
    pool: String,
    window: String,
    remaining_pct: Option<f64>,
    resets_at: Option<i64>,
}

/// Bucket width for the quota series: one point per pool and window every 5 minutes (the newest in it).
const QUOTA_BUCKET_S: i64 = 300;

/// Read the poller's history (one JSON reading a line) into `{ "pool/window": [[t, pct, resets_at], ...] }`,
/// newest reading per bucket, oldest first; readings older than `since` are left out.
fn quota_series_from(history: &str, since: i64) -> serde_json::Map<String, serde_json::Value> {
    use std::collections::BTreeMap;
    let mut by: BTreeMap<String, BTreeMap<i64, (i64, f64, Option<i64>)>> = BTreeMap::new();
    for line in history.lines() {
        let Ok(r) = serde_json::from_str::<QuotaReading>(line) else {
            continue;
        };
        let (Some(t), Some(pct)) = (r.observed_at, r.remaining_pct) else {
            continue;
        };
        if t < since {
            continue;
        }
        let key = format!("{}/{}", r.pool, r.window);
        let bucket = by
            .entry(key)
            .or_default()
            .entry(t / QUOTA_BUCKET_S)
            .or_insert((t, pct, r.resets_at));
        if t >= bucket.0 {
            *bucket = (t, pct, r.resets_at);
        }
    }
    by.into_iter()
        .map(|(k, pts)| {
            let arr: Vec<serde_json::Value> = pts
                .into_values()
                .map(|(t, pct, reset)| serde_json::json!([t, pct, reset]))
                .collect();
            (k, serde_json::Value::Array(arr))
        })
        .collect()
}

/// Quota series API: `{ now, hours, series: { "pool/window": [[t, pct, resets_at]] }, pools: <last.json pools> }`.
async fn api_quota_series(Query(q): Query<QuotaSeriesQuery>) -> Json<serde_json::Value> {
    let hours = q.hours.unwrap_or(72).clamp(1, 24 * 14) as i64;
    let dir = quota_dir();
    let res = tokio::task::spawn_blocking(move || {
        let now = now_ms() / 1000;
        let history = std::fs::read_to_string(dir.join("history.jsonl")).unwrap_or_default();
        let series = quota_series_from(&history, now - hours * 3600);
        let last: serde_json::Value = std::fs::read_to_string(dir.join("last.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        serde_json::json!({
            "now": now,
            "hours": hours,
            "series": series,
            "pools": last.get("pools").cloned().unwrap_or(serde_json::Value::Null),
            "updated_at": last.get("updated_at").cloned().unwrap_or(serde_json::Value::Null),
        })
    })
    .await
    .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }));
    Json(res)
}

/// File marks stats API endpoint for htmx - returns HTML fragment with stats.
async fn api_file_marks_stats(State(state): State<DashboardServer>) -> Html<String> {
    let stats = state.db().get_file_marks_stats().unwrap_or({
        crate::db::dashboard::FileMarksStats {
            total_marks: 0,
            unique_agents: 0,
            with_tasks: 0,
            stale_marks: 0,
        }
    });

    Html(format!(
        r#"
        <div class="stats-row">
            <div class="stat-item">
                <div class="stat-value">{}</div>
                <div class="stat-label">Total Marks</div>
            </div>
            <div class="stat-item">
                <div class="stat-value">{}</div>
                <div class="stat-label">Unique Agents</div>
            </div>
            <div class="stat-item">
                <div class="stat-value">{}</div>
                <div class="stat-label">With Tasks</div>
            </div>
            <div class="stat-item">
                <div class="stat-value" style="color: {}">{}</div>
                <div class="stat-label">Stale (&gt;1h)</div>
            </div>
        </div>
    "#,
        stats.total_marks,
        stats.unique_agents,
        stats.with_tasks,
        if stats.stale_marks > 0 {
            "var(--warning)"
        } else {
            "var(--text-primary)"
        },
        stats.stale_marks
    ))
}

/// File marks list API endpoint for htmx - returns HTML fragment with table.
async fn api_file_marks_list(State(state): State<DashboardServer>) -> Html<String> {
    let marks = state.db().get_all_file_marks().unwrap_or_default();

    if marks.is_empty() {
        return Html(
            r#"<div class="empty-state">No file marks currently active</div>"#.to_string(),
        );
    }

    let now = now_ms();
    let mut html = String::from(
        r#"<table>
        <thead>
            <tr>
                <th>File Path</th>
                <th>Agent</th>
                <th>Task</th>
                <th>Reason</th>
                <th>Age</th>
                <th>Actions</th>
            </tr>
        </thead>
        <tbody>"#,
    );

    for mark in &marks {
        let age = now - mark.locked_at;
        let (age_text, age_class) = format_time_ago(age);

        // Determine if mark is stale (older than 1 hour)
        let is_stale = age > 60 * 60 * 1000;
        let row_class = if is_stale { "stale-mark" } else { "" };

        let task_html = mark
            .task_id
            .as_ref()
            .map(|t| {
                format!(
                    r#"<a href="/tasks/{}" class="task-link">{}</a>"#,
                    html_escape(t),
                    truncate_string(t, 20)
                )
            })
            .unwrap_or_else(|| "-".to_string());

        let reason_html = mark
            .reason
            .as_ref()
            .map(|r| format!(r#"<span class="reason-text">{}</span>"#, html_escape(r)))
            .unwrap_or_else(|| "-".to_string());

        html.push_str(&format!(
            r##"<tr class="{row_class}">
                <td><span class="file-path">{file_path}</span></td>
                <td><span class="agent-link">{agent}</span></td>
                <td>{task}</td>
                <td>{reason}</td>
                <td><span class="time-ago {age_class}">{age_text}</span></td>
                <td>
                    <form hx-post="/api/file-marks/force-unmark"
                          hx-target="#file-marks-list"
                          hx-swap="innerHTML"
                          hx-confirm="Force-unmark this file? The agent will lose coordination.">
                        <input type="hidden" name="file_path" value="{file_path_raw}">
                        <button type="submit" class="btn btn-danger btn-sm">Force Unmark</button>
                    </form>
                </td>
            </tr>"##,
            row_class = row_class,
            file_path = html_escape(&mark.file_path),
            file_path_raw = html_escape(&mark.file_path),
            agent = html_escape(&mark.worker_id),
            task = task_html,
            reason = reason_html,
            age_class = age_class,
            age_text = age_text,
        ));
    }

    html.push_str("</tbody></table>");
    Html(html)
}

/// Form data for force-unmark endpoint.
#[derive(Debug, serde::Deserialize)]
struct ForceUnmarkForm {
    file_path: String,
}

/// Force-unmark a file - admin operation to remove stale marks.
async fn api_file_marks_force_unmark(
    State(state): State<DashboardServer>,
    Form(form): Form<ForceUnmarkForm>,
) -> Html<String> {
    match state.db().force_unmark_file(&form.file_path) {
        Ok(true) => {
            // Return updated file marks list
            api_file_marks_list(State(state)).await
        }
        Ok(false) => Html(format!(
            r#"<div class="empty-state" style="color: var(--warning);">File mark not found: {}</div>"#,
            html_escape(&form.file_path)
        )),
        Err(e) => Html(format!(
            r#"<div class="empty-state" style="color: var(--accent);">Error removing mark: {}</div>"#,
            html_escape(&e.to_string())
        )),
    }
}

// ========== METRICS API HANDLERS ==========

/// Format milliseconds as human-readable duration.
fn format_duration(ms: i64) -> String {
    if ms < 1000 {
        format!("{}ms", ms)
    } else if ms < 60_000 {
        format!("{}s", ms / 1000)
    } else if ms < 3_600_000 {
        let mins = ms / 60_000;
        let secs = (ms % 60_000) / 1000;
        if secs > 0 {
            format!("{}m {}s", mins, secs)
        } else {
            format!("{}m", mins)
        }
    } else if ms < 86_400_000 {
        let hours = ms / 3_600_000;
        let mins = (ms % 3_600_000) / 60_000;
        if mins > 0 {
            format!("{}h {}m", hours, mins)
        } else {
            format!("{}h", hours)
        }
    } else {
        let days = ms / 86_400_000;
        let hours = (ms % 86_400_000) / 3_600_000;
        if hours > 0 {
            format!("{}d {}h", days, hours)
        } else {
            format!("{}d", days)
        }
    }
}

/// Metrics overview API endpoint for htmx - returns HTML fragment with key stats.
async fn api_metrics_overview(State(state): State<DashboardServer>) -> Html<String> {
    let overview = state.db().get_metrics_overview().unwrap_or({
        crate::db::dashboard::MetricsOverview {
            total_tasks: 0,
            completed_tasks: 0,
            total_cost_usd: 0.0,
            total_time_ms: 0,
            total_points: 0,
            completed_points: 0,
        }
    });

    let time_str = format_duration(overview.total_time_ms);
    let cost_str = if overview.total_cost_usd > 0.0 {
        format!("${:.2}", overview.total_cost_usd)
    } else {
        "$0.00".to_string()
    };

    Html(format!(
        r#"
        <div class="grid grid-stats">
            <div class="card stat">
                <div class="stat-value">{}</div>
                <div class="stat-label">Total Tasks</div>
            </div>
            <div class="card stat">
                <div class="stat-value money">{}</div>
                <div class="stat-label">Total Cost</div>
            </div>
            <div class="card stat">
                <div class="stat-value time">{}</div>
                <div class="stat-label">Total Time</div>
            </div>
            <div class="card stat">
                <div class="stat-value">{}</div>
                <div class="stat-label">Completed</div>
            </div>
        </div>
    "#,
        overview.total_tasks, cost_str, time_str, overview.completed_tasks
    ))
}

/// Metrics distribution API endpoint for htmx - returns status distribution chart.
async fn api_metrics_distribution(State(state): State<DashboardServer>) -> Html<String> {
    let distribution = state.db().get_status_distribution().unwrap_or_default();

    if distribution.is_empty() {
        return Html(r#"<div class="empty-state">No tasks to display</div>"#.to_string());
    }

    let total: i64 = distribution.values().sum();
    if total == 0 {
        return Html(r#"<div class="empty-state">No tasks to display</div>"#.to_string());
    }

    // Build status bar
    let mut bar_html = String::from(r#"<div class="status-bar">"#);

    // Order statuses for consistent display
    let statuses = [
        "pending",
        "assigned",
        "working",
        "testing",
        "completed",
        "failed",
        "cancelled",
    ];

    for status in &statuses {
        if let Some(&count) = distribution.get(*status)
            && count > 0
        {
            bar_html.push_str(&format!(
                r#"<div class="status-segment {}" style="flex-grow: {};" title="{}: {}">{}</div>"#,
                status, count, status, count, count
            ));
        }
    }

    bar_html.push_str("</div>");

    // Build legend
    let mut legend_html = String::from(r#"<div class="status-legend">"#);

    for status in &statuses {
        if let Some(&count) = distribution.get(*status)
            && count > 0
        {
            let percentage = (count as f64 / total as f64) * 100.0;
            legend_html.push_str(&format!(
                    r#"<div class="legend-item"><span class="legend-dot {}"></span>{}: {} ({:.1}%)</div>"#,
                    status,
                    status,
                    count,
                    percentage
                ));
        }
    }

    legend_html.push_str("</div>");

    Html(format!("{}{}", bar_html, legend_html))
}

/// Query parameters for velocity endpoint.
#[derive(Debug, serde::Deserialize)]
struct VelocityParams {
    period: Option<String>,
}

/// Metrics velocity API endpoint for htmx - returns velocity chart.
async fn api_metrics_velocity(
    State(state): State<DashboardServer>,
    Query(params): Query<VelocityParams>,
) -> Html<String> {
    let period = params.period.as_deref().unwrap_or("day");
    let num_periods = if period == "week" { 6 } else { 7 };

    let velocity = state
        .db()
        .get_velocity(period, num_periods)
        .unwrap_or_default();

    if velocity.is_empty() {
        return Html(r#"<div class="empty-state">No velocity data available</div>"#.to_string());
    }

    // Find max for scaling
    let max_count = velocity
        .iter()
        .map(|v| v.completed_count)
        .max()
        .unwrap_or(1)
        .max(1);

    let mut html = String::from(r#"<div class="velocity-bars">"#);

    for point in &velocity {
        let width_percent = (point.completed_count as f64 / max_count as f64) * 100.0;

        html.push_str(&format!(
            r#"<div class="velocity-row">
                <span class="velocity-label">{}</span>
                <div class="velocity-bar-container">
                    <div class="velocity-bar" style="width: {}%;">{}</div>
                </div>
                <span class="velocity-value">{}</span>
            </div>"#,
            html_escape(&point.period_label),
            width_percent,
            if point.completed_count > 0 {
                point.completed_count.to_string()
            } else {
                String::new()
            },
            point.completed_count
        ));
    }

    html.push_str("</div>");

    // Add summary stats
    let total_completed: i64 = velocity.iter().map(|v| v.completed_count).sum();
    let total_points: i64 = velocity.iter().map(|v| v.total_points).sum();
    let avg = total_completed as f64 / num_periods as f64;

    html.push_str(&format!(
        r#"<div class="status-legend" style="margin-top: 1rem;">
            <div class="legend-item">Total: {} tasks</div>
            <div class="legend-item">Points: {}</div>
            <div class="legend-item">Avg: {:.1} per {}</div>
        </div>"#,
        total_completed, total_points, avg, period
    ));

    Html(html)
}

/// Metrics time-in-status API endpoint for htmx - returns time stats table.
async fn api_metrics_time_in_status(State(state): State<DashboardServer>) -> Html<String> {
    let time_stats = state.db().get_time_in_status().unwrap_or_default();

    if time_stats.is_empty() {
        return Html(
            r#"<div class="empty-state">No time tracking data available</div>"#.to_string(),
        );
    }

    let mut html = String::from(
        r#"<table>
        <thead>
            <tr>
                <th>Status</th>
                <th>Avg Duration</th>
                <th>Total Duration</th>
                <th>Transitions</th>
            </tr>
        </thead>
        <tbody>"#,
    );

    for stat in &time_stats {
        html.push_str(&format!(
            r#"<tr>
                <td><span class="badge badge-{}">{}</span></td>
                <td class="time">{}</td>
                <td class="time">{}</td>
                <td class="number">{}</td>
            </tr>"#,
            match stat.status.as_str() {
                "completed" => "success",
                "working" => "info",
                "pending" => "pending",
                "failed" => "error",
                "cancelled" => "warning",
                "assigned" => "assigned",
                _ => "warning",
            },
            html_escape(&stat.status),
            format_duration(stat.avg_duration_ms),
            format_duration(stat.total_duration_ms),
            stat.transition_count
        ));
    }

    html.push_str("</tbody></table>");
    Html(html)
}

/// Metrics cost-by-agent API endpoint for htmx - returns agent cost table.
async fn api_metrics_cost_by_agent(State(state): State<DashboardServer>) -> Html<String> {
    let agent_stats = state.db().get_cost_by_agent().unwrap_or_default();

    if agent_stats.is_empty() {
        return Html(
            r#"<div class="empty-state">No cost data by agent available</div>"#.to_string(),
        );
    }

    let mut html = String::from(
        r#"<table>
        <thead>
            <tr>
                <th>Agent</th>
                <th>Cost</th>
                <th>Tasks</th>
                <th>Completed</th>
                <th>Time</th>
            </tr>
        </thead>
        <tbody>"#,
    );

    for stat in &agent_stats {
        let cost_str = if stat.total_cost_usd > 0.0 {
            format!("${:.4}", stat.total_cost_usd)
        } else {
            "$0.00".to_string()
        };

        html.push_str(&format!(
            r#"<tr>
                <td>{}</td>
                <td class="cost">{}</td>
                <td class="number">{}</td>
                <td class="number">{}</td>
                <td class="time">{}</td>
            </tr>"#,
            html_escape(&stat.worker_id),
            cost_str,
            stat.task_count,
            stat.completed_count,
            format_duration(stat.total_time_ms)
        ));
    }

    html.push_str("</tbody></table>");
    Html(html)
}

/// Metrics custom metrics API endpoint for htmx - returns custom metrics display.
async fn api_metrics_custom(State(state): State<DashboardServer>) -> Html<String> {
    let custom = state
        .db()
        .get_custom_metrics()
        .unwrap_or(crate::db::dashboard::CustomMetricsAggregate { metrics: [0; 8] });

    // Check if all metrics are zero
    let has_data = custom.metrics.iter().any(|&m| m != 0);

    if !has_data {
        return Html(r#"<div class="empty-state">No custom metrics recorded. Use log_metrics() to track custom values.</div>"#.to_string());
    }

    let mut html = String::from(r#"<div class="metrics-row">"#);

    for (i, &value) in custom.metrics.iter().enumerate() {
        html.push_str(&format!(
            r#"<div class="metric-box">
                <div class="value">{}</div>
                <div class="label">Metric {}</div>
            </div>"#,
            value, i
        ));
    }

    html.push_str("</div>");
    Html(html)
}

// ========== DEPENDENCY GRAPH HANDLERS ==========

/// Dependency graph page - serves the graph visualization page.
async fn graph_page() -> Html<String> {
    page(templates::DEP_GRAPH_TEMPLATE)
}

/// Query parameters for graph mermaid endpoint.
#[derive(Debug, serde::Deserialize)]
struct GraphMermaidParams {
    dep_type: Option<String>,
    focus: Option<String>,
    depth: Option<i32>,
    direction: Option<String>,
}

/// Mermaid diagram response.
#[derive(Debug, serde::Serialize)]
struct MermaidResponse {
    diagram: String,
    node_count: usize,
    edge_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Generate Mermaid diagram syntax from dependency graph.
fn generate_mermaid_diagram(
    graph: &crate::db::dashboard::DependencyGraph,
    direction: &str,
) -> String {
    if graph.nodes.is_empty() {
        return String::new();
    }

    let mut diagram = format!("flowchart {}\n", direction);

    // Define node styles based on status
    diagram.push_str("    %% Node styles\n");
    diagram.push_str("    classDef pending fill:#a0a0a0,stroke:#666,color:#000\n");
    diagram.push_str("    classDef assigned fill:#60a5fa,stroke:#3b82f6,color:#000\n");
    diagram.push_str("    classDef working fill:#60a5fa,stroke:#3b82f6,color:#000\n");
    diagram.push_str("    classDef completed fill:#4ade80,stroke:#22c55e,color:#000\n");
    diagram.push_str("    classDef failed fill:#e94560,stroke:#dc2626,color:#fff\n");
    diagram.push_str("    classDef cancelled fill:#fbbf24,stroke:#f59e0b,color:#000\n");

    // Add nodes with escaped labels
    diagram.push_str("    %% Nodes\n");
    for node in &graph.nodes {
        // Sanitize node ID for mermaid (replace special chars)
        let safe_id = sanitize_mermaid_id(&node.id);

        // Create a display label (truncate if too long)
        let display_label = if node.title.is_empty() {
            truncate_string(&node.id, 30)
        } else {
            truncate_string(&node.title, 30)
        };

        // Escape quotes in label
        let escaped_label = display_label
            .replace('"', "'")
            .replace('<', "&lt;")
            .replace('>', "&gt;");

        diagram.push_str(&format!("    {}[\"{}\"]\n", safe_id, escaped_label));
    }

    // Add edges with different styles based on dependency type
    diagram.push_str("    %% Edges\n");
    for edge in &graph.edges {
        let from_safe = sanitize_mermaid_id(&edge.from_id);
        let to_safe = sanitize_mermaid_id(&edge.to_id);

        let edge_style = match edge.dep_type.as_str() {
            "blocks" => "-->|blocks|",
            "follows" => "-.->|follows|",
            "contains" => "==>|contains|",
            _ => "-->",
        };

        diagram.push_str(&format!("    {} {} {}\n", from_safe, edge_style, to_safe));
    }

    // Apply classes based on status
    diagram.push_str("    %% Apply status classes\n");
    for node in &graph.nodes {
        let safe_id = sanitize_mermaid_id(&node.id);
        let class = match node.status.as_str() {
            "pending" => "pending",
            "assigned" => "assigned",
            "working" => "working",
            "completed" => "completed",
            "failed" => "failed",
            "cancelled" => "cancelled",
            _ => "pending",
        };
        diagram.push_str(&format!("    class {} {}\n", safe_id, class));
    }

    diagram
}

/// Sanitize a task ID for use as a mermaid node ID.
fn sanitize_mermaid_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Truncate a string to a maximum length, adding ellipsis if needed.
/// Counts characters, never bytes: a byte cut inside a character ( "λ" ) panics, and a panic in a dashboard
/// handler leaves the page at "Loading tasks..." for good.
fn truncate_string(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_len.saturating_sub(3)).collect();
        format!("{}...", head)
    }
}

/// The last characters of `s`, led by "...", when it is longer than `max_len` characters ( a file path ).
fn truncate_start(s: &str, max_len: usize) -> String {
    let n = s.chars().count();
    if n <= max_len {
        s.to_string()
    } else {
        let tail: String = s.chars().skip(n - max_len.saturating_sub(3)).collect();
        format!("...{}", tail)
    }
}

/// Graph mermaid API endpoint - returns mermaid diagram syntax.
async fn api_graph_mermaid(
    State(state): State<DashboardServer>,
    Query(params): Query<GraphMermaidParams>,
) -> Json<MermaidResponse> {
    let dep_type = params.dep_type.as_deref();
    let focus = params.focus.as_deref().filter(|s| !s.is_empty());
    let depth = params.depth.unwrap_or(2);
    let direction = params.direction.as_deref().unwrap_or("TB");

    match state.db().get_dependency_graph(dep_type, focus, depth) {
        Ok(graph) => {
            let diagram = generate_mermaid_diagram(&graph, direction);
            Json(MermaidResponse {
                diagram,
                node_count: graph.nodes.len(),
                edge_count: graph.edges.len(),
                error: None,
            })
        }
        Err(e) => Json(MermaidResponse {
            diagram: String::new(),
            node_count: 0,
            edge_count: 0,
            error: Some(e.to_string()),
        }),
    }
}

/// Graph stats API endpoint - returns HTML fragment with graph statistics.
async fn api_graph_stats(State(state): State<DashboardServer>) -> Html<String> {
    let stats = state.db().get_dependency_graph_stats().unwrap_or({
        crate::db::dashboard::DependencyGraphStats {
            total_tasks: 0,
            total_deps: 0,
            blocks_count: 0,
            follows_count: 0,
            contains_count: 0,
        }
    });

    Html(format!(
        r#"
        <div class="stat-item">
            <div class="stat-value">{}</div>
            <div class="stat-label">Tasks</div>
        </div>
        <div class="stat-item">
            <div class="stat-value">{}</div>
            <div class="stat-label">Dependencies</div>
        </div>
        <div class="stat-item">
            <div class="stat-value">{}</div>
            <div class="stat-label">Blocks</div>
        </div>
        <div class="stat-item">
            <div class="stat-value">{}</div>
            <div class="stat-label">Follows</div>
        </div>
        <div class="stat-item">
            <div class="stat-value">{}</div>
            <div class="stat-label">Contains</div>
        </div>
    "#,
        stats.total_tasks,
        stats.total_deps,
        stats.blocks_count,
        stats.follows_count,
        stats.contains_count
    ))
}

/// SQL query page - serves the SQL query interface for power users.
async fn sql_query_page() -> Html<String> {
    page(templates::SQL_QUERY_TEMPLATE)
}

/// SQL query form data.
#[derive(Debug, serde::Deserialize)]
struct SqlQueryForm {
    sql: String,
    limit: Option<i32>,
}

/// SQL query execute API endpoint - returns HTML fragment with results.
async fn api_sql_execute(
    State(state): State<DashboardServer>,
    Form(form): Form<SqlQueryForm>,
) -> Html<String> {
    use std::time::Duration;

    // Validate the query is read-only
    let sql = form.sql.trim();
    if sql.is_empty() {
        return Html(r#"<div class="error-message">Please enter a SQL query.</div>"#.to_string());
    }

    // Normalize and validate
    let normalized = sql.to_uppercase();
    let first_word = normalized.split_whitespace().next().unwrap_or("");

    if first_word != "SELECT" && first_word != "WITH" {
        return Html(format!(
            r#"<div class="error-message">Only read-only SELECT queries are allowed ( findings are kept; cancel instead ). Got: {}</div>"#,
            html_escape(first_word)
        ));
    }

    // Check for forbidden statements
    let forbidden = [
        "INSERT", "UPDATE", "DELETE", "DROP", "CREATE", "ALTER", "TRUNCATE", "REPLACE", "UPSERT",
        "MERGE", "GRANT", "REVOKE", "ATTACH", "DETACH", "VACUUM", "REINDEX", "ANALYZE", "PRAGMA",
    ];

    for keyword in &forbidden {
        let pattern = format!(r"\b{}\s+", keyword);
        if let Ok(re) = regex_lite::Regex::new(&pattern)
            && re.is_match(&normalized)
        {
            return Html(format!(
                r#"<div class="error-message">{} statements are not allowed on the read-only SQL page ( findings are kept; cancel instead ).</div>"#,
                keyword
            ));
        }
    }

    // Check for multiple statements
    if sql.matches(';').count() > 1 {
        return Html(
            r#"<div class="error-message">Multiple SQL statements are not allowed.</div>"#
                .to_string(),
        );
    }

    let limit = form.limit.map(|l| l.clamp(1, 1000)).unwrap_or(100);

    // Execute the query on an isolated read-only connection with authorizer + deadline
    let result = state
        .db()
        .with_readonly_conn(Duration::from_secs(5), |conn| {
            let mut stmt = conn.prepare(sql)?;
            if !stmt.readonly() {
                anyhow::bail!(
                    "Only read-only SQL statements are allowed ( findings are kept; cancel instead )"
                );
            }
            let column_count = stmt.column_count();
            let columns: Vec<String> = (0..column_count)
                .map(|i| stmt.column_name(i).unwrap_or("?").to_string())
                .collect();

            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut row_iter = stmt.query([])?;
            let mut count = 0;

            while let Some(row) = row_iter.next()? {
                if count >= limit {
                    break;
                }

                let mut row_values: Vec<String> = Vec::with_capacity(column_count);
                for i in 0..column_count {
                    let value = match row.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => "NULL".to_string(),
                        rusqlite::types::ValueRef::Integer(i) => i.to_string(),
                        rusqlite::types::ValueRef::Real(f) => f.to_string(),
                        rusqlite::types::ValueRef::Text(s) => {
                            String::from_utf8_lossy(s).to_string()
                        }
                        rusqlite::types::ValueRef::Blob(b) => {
                            format!("[BLOB {} bytes]", b.len())
                        }
                    };
                    row_values.push(value);
                }
                rows.push(row_values);
                count += 1;
            }

            let has_more = row_iter.next()?.is_some();

            Ok((columns, rows, count, has_more))
        });

    match result {
        Ok((columns, rows, row_count, truncated)) => {
            let mut html = String::new();

            // Result stats
            html.push_str(r#"<div class="result-stats">"#);
            html.push_str(&format!(
                r#"<div class="result-stat"><span class="result-stat-label">Rows:</span> <span class="result-stat-value{}">{}{}</span></div>"#,
                if truncated { " truncated" } else { "" },
                row_count,
                if truncated { "+" } else { "" }
            ));
            html.push_str(&format!(
                r#"<div class="result-stat"><span class="result-stat-label">Columns:</span> <span class="result-stat-value">{}</span></div>"#,
                columns.len()
            ));
            if truncated {
                html.push_str(&format!(
                    r#"<div class="result-stat"><span class="result-stat-label">Limit:</span> <span class="result-stat-value">{}</span></div>"#,
                    limit
                ));
            }
            html.push_str("</div>");

            // Results table
            html.push_str(r#"<div class="results-container"><table>"#);

            // Header
            html.push_str("<thead><tr>");
            for col in &columns {
                html.push_str(&format!("<th>{}</th>", html_escape(col)));
            }
            html.push_str("</tr></thead>");

            // Body
            html.push_str("<tbody>");
            if rows.is_empty() {
                html.push_str(&format!(
                    r#"<tr><td colspan="{}" class="empty-state">No rows returned</td></tr>"#,
                    columns.len().max(1)
                ));
            } else {
                for row in &rows {
                    html.push_str("<tr>");
                    for value in row {
                        if value == "NULL" {
                            html.push_str(r#"<td class="null-value">NULL</td>"#);
                        } else {
                            html.push_str(&format!("<td>{}</td>", html_escape(value)));
                        }
                    }
                    html.push_str("</tr>");
                }
            }
            html.push_str("</tbody></table></div>");

            Html(html)
        }
        Err(e) => Html(format!(
            r#"<div class="error-message">Query Error: {}</div>"#,
            html_escape(&e.to_string())
        )),
    }
}

/// SQL schema API endpoint - returns HTML fragment with schema reference.
async fn api_sql_schema(State(state): State<DashboardServer>) -> Html<String> {
    let schema_result = state.db().get_schema(false);

    match schema_result {
        Ok(schema) => {
            let mut html = String::new();

            for table in &schema.tables {
                // Table name header
                html.push_str(&format!(
                    r#"<div class="schema-table">
                        <div class="schema-table-name" onclick="toggleSchemaTable(this)">
                            <span class="toggle-icon">&#9660;</span> {}
                        </div>
                        <div class="schema-columns">"#,
                    html_escape(&table.name)
                ));

                // Columns
                for col in &table.columns {
                    let pk_indicator = if col.primary_key {
                        r#"<span class="schema-column-pk">PK</span>"#
                    } else {
                        ""
                    };
                    let nullable = if col.nullable { "" } else { " NOT NULL" };
                    html.push_str(&format!(
                        r#"<div class="schema-column">
                            <span class="schema-column-name">{}</span>
                            <span class="schema-column-type">{}{}</span>
                            {}
                        </div>"#,
                        html_escape(&col.name),
                        html_escape(&col.data_type),
                        nullable,
                        pk_indicator
                    ));
                }

                html.push_str("</div></div>");
            }

            Html(html)
        }
        Err(e) => Html(format!(
            r#"<div class="error-message">Failed to load schema: {}</div>"#,
            html_escape(&e.to_string())
        )),
    }
}

/// Build the router with all routes.
fn build_router(state: DashboardServer) -> Router {
    Router::new()
        // Page routes
        .route("/", get(root))
        .route("/workers", get(workers_page))
        .route("/static/responsive.css", get(responsive_css))
        .route("/static/responsive.js", get(responsive_js))
        .route("/tasks", get(tasks_page))
        .route(
            "/tasks/{task_id}",
            get(task_detail_page)
                .post(task_update_handler)
                .delete(task_delete_handler),
        )
        .route("/activity", get(activity_page))
        .route("/file-marks", get(file_marks_page))
        .route("/findings", get(findings_page))
        .route("/api/findings", get(api_findings))
        .route("/api/findings/{task_id}/grade", post(api_finding_grade))
        .route("/notices", get(notices_page))
        .route("/groups", get(groups_page))
        .route("/groups/{id}", get(groups_page))
        .route("/api/groups", get(api_groups))
        .route("/api/groups/{id}", get(api_group))
        .route("/machines", get(machines_page))
        .route("/seat/{id}", get(seat_page))
        .route("/api/seat/{id}/screen", get(api_seat_screen))
        .route("/api/seat/{id}/type", post(api_seat_type))
        .route("/api/machines", get(api_machines))
        .route("/api/machines/history", get(api_machine_history))
        .route("/api/notices/scheduled", get(api_list_scheduled_notices))
        .route(
            "/api/notices/scheduled/{id}",
            delete(api_cancel_scheduled_notice),
        )
        .route("/metrics", get(metrics_page))
        .route("/quota", get(quota_page))
        .route("/api/quota/series", get(api_quota_series))
        .route("/api/quota/runs", get(api_quota_runs))
        .route("/settings", get(settings_page))
        .route("/api/settings", get(api_settings).post(api_settings_save))
        .route("/graph", get(graph_page))
        .route("/sql", get(sql_query_page))
        // htmx fragment routes (for periodic refresh)
        .route("/api/stats", get(api_stats))
        .route("/api/tasks/recent", get(api_recent_tasks))
        .route("/api/tasks/list", get(api_tasks_list))
        .route("/api/tasks/search", get(api_tasks_search))
        .route("/api/tasks/phases", get(api_tasks_phases))
        .route("/api/states/config", get(api_states_config))
        .route("/api/tasks/bulk", post(api_tasks_bulk))
        .route("/api/workers/active", get(api_active_workers))
        .route("/api/workers/list", get(api_workers_list))
        .route("/api/workers/{worker_id}/details", get(api_worker_details))
        .route(
            "/api/workers/{worker_id}/disconnect",
            post(api_worker_disconnect),
        )
        .route("/api/workers/cleanup", post(api_workers_cleanup))
        .route("/api/activity/stats", get(api_activity_stats))
        .route("/api/activity/list", get(api_activity_list))
        .route("/api/file-marks/stats", get(api_file_marks_stats))
        .route("/api/file-marks/list", get(api_file_marks_list))
        .route(
            "/api/file-marks/force-unmark",
            post(api_file_marks_force_unmark),
        )
        // Metrics routes
        .route("/api/metrics/overview", get(api_metrics_overview))
        .route("/api/metrics/distribution", get(api_metrics_distribution))
        .route("/api/metrics/velocity", get(api_metrics_velocity))
        .route(
            "/api/metrics/time-in-status",
            get(api_metrics_time_in_status),
        )
        .route("/api/metrics/cost-by-agent", get(api_metrics_cost_by_agent))
        .route("/api/metrics/custom", get(api_metrics_custom))
        // Graph routes
        .route("/api/graph/mermaid", get(api_graph_mermaid))
        .route("/api/graph/stats", get(api_graph_stats))
        // SQL query routes
        .route("/api/sql/execute", post(api_sql_execute))
        .route("/api/sql/schema", get(api_sql_schema))
        // API routes
        .route("/api", get(api_root))
        .route("/api/health", get(health))
        // Add middleware
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Status of the dashboard server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardStatus {
    /// Dashboard is running and serving requests.
    Running,
    /// Dashboard failed to start, retrying in background.
    Retrying,
    /// Dashboard has been shut down.
    Stopped,
}

/// Handle for managing the dashboard server lifecycle.
pub struct DashboardHandle {
    /// Channel to signal shutdown.
    shutdown_tx: Option<oneshot::Sender<()>>,
    /// Receiver for status updates.
    status_rx: watch::Receiver<DashboardStatus>,
}

impl DashboardHandle {
    /// Get the current status of the dashboard.
    pub fn status(&self) -> DashboardStatus {
        *self.status_rx.borrow()
    }

    /// Trigger shutdown of the dashboard server.
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Start the HTTP server on the specified port.
///
/// Returns a oneshot sender that can be used to signal shutdown,
/// and the actual address the server is bound to.
pub async fn start_server(
    db: Arc<Database>,
    port: u16,
    states_config: Arc<StatesConfig>,
) -> anyhow::Result<(oneshot::Sender<()>, SocketAddr)> {
    let state = DashboardServer::new(db, port, states_config);
    let app = build_router(state);

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound_addr = listener.local_addr()?;

    info!("Dashboard server listening on http://{}", bound_addr);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
                info!("Dashboard server shutting down");
            })
            .await
        {
            // Log error but don't crash - the main MCP server continues
            tracing::error!("Dashboard server error: {}", e);
        }
    });

    Ok((shutdown_tx, bound_addr))
}

/// Compute jittered delay for retry.
/// Uses system time nanoseconds for simple jitter without requiring rand crate.
fn compute_jittered_delay(base_ms: u64, jitter_ms: u64) -> Duration {
    use std::time::SystemTime;

    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);

    // Map nanos to range [-jitter_ms, +jitter_ms]
    let jitter_range = (jitter_ms * 2) as i64;
    let jitter = if jitter_range > 0 {
        (nanos as i64 % jitter_range) - (jitter_ms as i64)
    } else {
        0
    };

    let delay_ms = (base_ms as i64 + jitter).max(1000) as u64; // At least 1 second
    Duration::from_millis(delay_ms)
}

/// Start the HTTP server with automatic retry on failure.
///
/// This function never fails - if the port is in use, it will retry in the background
/// with exponential backoff. Returns a handle to monitor and control the dashboard.
///
/// # Arguments
/// * `db` - Database handle
/// * `ui_config` - UI configuration including port and retry settings
/// * `states_config` - States configuration for the dashboard
pub fn start_server_with_retry(
    db: Arc<Database>,
    ui_config: &UiConfig,
    states_config: Arc<StatesConfig>,
) -> DashboardHandle {
    let port = ui_config.port;
    let retry_initial_ms = ui_config.retry_initial_ms;
    let retry_jitter_ms = ui_config.retry_jitter_ms;
    let retry_max_ms = ui_config.retry_max_ms;
    let retry_multiplier = ui_config.retry_multiplier;

    let (status_tx, status_rx) = watch::channel(DashboardStatus::Retrying);
    let (handle_shutdown_tx, mut handle_shutdown_rx) = oneshot::channel::<()>();

    let db_clone = Arc::clone(&db);
    let states_config_clone = Arc::clone(&states_config);

    tokio::spawn(async move {
        let mut current_delay_ms = retry_initial_ms;
        let mut server_shutdown_tx: Option<oneshot::Sender<()>> = None;

        loop {
            // Check if we've been asked to shut down
            match handle_shutdown_rx.try_recv() {
                Ok(()) | Err(oneshot::error::TryRecvError::Closed) => {
                    info!("Dashboard retry loop shutting down");
                    if let Some(tx) = server_shutdown_tx.take() {
                        let _ = tx.send(());
                    }
                    let _ = status_tx.send(DashboardStatus::Stopped);
                    break;
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }

            // Try to start the server
            match start_server(
                Arc::clone(&db_clone),
                port,
                Arc::clone(&states_config_clone),
            )
            .await
            {
                Ok((shutdown_tx, bound_addr)) => {
                    info!("Dashboard available at http://{}", bound_addr);
                    let _ = status_tx.send(DashboardStatus::Running);
                    server_shutdown_tx = Some(shutdown_tx);

                    // Wait for shutdown signal
                    let _ = handle_shutdown_rx.await;
                    info!("Dashboard handle shutdown received");
                    if let Some(tx) = server_shutdown_tx.take() {
                        let _ = tx.send(());
                    }
                    let _ = status_tx.send(DashboardStatus::Stopped);
                    break;
                }
                Err(e) => {
                    warn!(
                        "Failed to start dashboard on port {}: {}. Retrying in {:.1}s...",
                        port,
                        e,
                        current_delay_ms as f64 / 1000.0
                    );
                    let _ = status_tx.send(DashboardStatus::Retrying);

                    // Wait with jitter
                    let delay = compute_jittered_delay(current_delay_ms, retry_jitter_ms);
                    tokio::time::sleep(delay).await;

                    // Exponential backoff, capped at max
                    current_delay_ms =
                        ((current_delay_ms as f64 * retry_multiplier) as u64).min(retry_max_ms);
                }
            }
        }
    });

    DashboardHandle {
        shutdown_tx: Some(handle_shutdown_tx),
        status_rx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_links_the_shared_phone_rules() {
        use super::super::templates as t;
        for (name, page) in [
            ("base", t::BASE_TEMPLATE),
            ("index", t::INDEX_TEMPLATE),
            ("workers", t::WORKERS_TEMPLATE),
            ("tasks", t::TASKS_TEMPLATE),
            ("task_detail", t::TASK_DETAIL_TEMPLATE),
            ("activity", t::ACTIVITY_TEMPLATE),
            ("findings", t::FINDINGS_TEMPLATE),
            ("notices", t::NOTICES_TEMPLATE),
            ("groups", t::GROUPS_TEMPLATE),
            ("machines", t::MACHINES_TEMPLATE),
            ("seat", t::SEAT_TEMPLATE),
            ("file_marks", t::FILE_MARKS_TEMPLATE),
            ("metrics", t::METRICS_TEMPLATE),
            ("dep_graph", t::DEP_GRAPH_TEMPLATE),
            ("sql_query", t::SQL_QUERY_TEMPLATE),
            ("quota", t::QUOTA_TEMPLATE),
            ("settings", t::SETTINGS_TEMPLATE),
        ] {
            assert!(
                page.contains(r#"href="/static/responsive.css""#),
                "{name} lacks responsive.css"
            );
            assert!(
                page.contains(r#"src="/static/responsive.js""#),
                "{name} lacks responsive.js"
            );
            assert!(
                page.contains(r#"name="viewport""#),
                "{name} lacks the viewport meta"
            );
            // The same whole menu on every page, whichever one is chosen.
            let menu = |html: &str| -> Vec<String> {
                let nav = html.split("nav-links\">").nth(1).unwrap();
                let nav = nav.split("</div>").next().unwrap();
                nav.split("<a href=\"")
                    .skip(1)
                    .map(|a| {
                        let (href, rest) = a.split_once('"').unwrap();
                        let text = rest.split_once('>').unwrap().1;
                        format!("{href} {}", text.split_once('<').unwrap().0)
                    })
                    .collect()
            };
            let url = Some("http://host:8770/?a=1&b=2");
            let with = menu(&with_monitor_link(page, url));
            assert_eq!(
                with,
                menu(&with_monitor_link(t::INDEX_TEMPLATE, url)),
                "{name}'s menu"
            );
            assert_eq!(with.len(), 15, "{name}'s menu");
            assert!(with.contains(&"http://host:8770/?a=1&amp;b=2 Phone monitor".to_string()));
            for none in [None, Some(""), Some("javascript:alert(1)")] {
                let html = with_monitor_link(page, none);
                assert_eq!(menu(&html).len(), 14, "{name}'s menu");
                assert!(!html.contains("MONITOR_LINK"));
            }
        }
    }

    #[test]
    fn a_codex_seats_name_opens_its_screen() {
        let html = seat_name_html("astra1-box-alpha", Some("/seat/astra1-box-alpha"));
        assert!(html.contains(r#"href="/seat/astra1-box-alpha""#), "{html}");
        assert_eq!(crate::remote_links::codex_link("a/\"b"), "/seat/a%2F%22b");
        // Only its own page: no other path becomes a link.
        assert_eq!(seat_name_html("a1", Some("/seat/b1")), "a1");
    }

    #[test]
    fn a_codex_seats_name_opens_its_chat_and_screen_its_page() {
        let chat = "codex://threads/01a2c817-94be-74b3-aae0-39084c1d05ce";
        let remote = format!("{chat}?hostId=remote-control%3Aenv_e_6b2d");
        for link in [chat, remote.as_str()] {
            assert!(crate::tools::agents::valid_remote_url(link), "{link}");
            let html = seat_name_html("astra1-x", Some(link));
            assert!(html.contains(&format!(r#"href="{link}""#)), "{html}");
            assert!(html.contains(r#"href="/seat/astra1-x""#), "{html}");
        }
        // No other codex:// link: those reach the app's settings.
        for link in [
            "codex://settings/connections/remoteControl/add?pairingCode=x",
            "codex://threads/new?prompt=x",
            "codex://threads/01a2c817-94be-74b3-aae0-39084c1d05ce?prompt=x",
            "codex://threads/01a2c817-94be-74b3-aae0-39084c1d05ce?hostId=remote-control%3Aenv&prompt=x",
        ] {
            assert!(!crate::tools::agents::valid_remote_url(link), "{link}");
            assert_eq!(seat_name_html("a1", Some(link)), "a1");
        }
    }

    #[test]
    fn a_seats_name_opens_our_page_and_a_link_beside_it_the_app() {
        let link = |n: u8| format!("https://claude.ai/code/session_t{n}");
        crate::remote_links::note_seen(
            "t-apps",
            crate::remote_links::Seen {
                company: [link(1)].into(),
                panes: ["t-app1".to_string(), "t-app2".to_string()].into(),
                ..Default::default()
            },
        );
        for (n, app) in [(1, "company app"), (2, "personal app")] {
            let html = seat_name_html(&format!("t-app{n}"), Some(&link(n)));
            let page = format!(r#"href="/seat/t-app{n}""#);
            assert!(
                html.starts_with("<a") && html.find(&page) < html.find(&link(n)),
                "{html}"
            );
            assert!(
                html.contains(&page) && html.ends_with(&format!(">{app}</a>")),
                "{html}"
            );
        }
        assert!(seat_name_html("t-app2", None).contains(r#"href="/seat/t-app2""#));
        // In VS Code: no terminal, so no page of ours.
        let html = seat_name_html("t-app3", Some(&link(3)));
        assert!(
            !html.contains("/seat/") && html.ends_with(">personal app</a>"),
            "{html}"
        );
        assert_eq!(seat_name_html("t-app3", None), "t-app3");
    }

    #[test]
    fn a_refused_link_gives_way_to_our_page() {
        let link = "https://antigravity.google.com/r/t-name-v2";
        assert!(seat_name_html("neon1-x", Some(link)).contains(link));
        crate::remote_links::note_seen(
            "t-name",
            crate::remote_links::Seen {
                refused: ["t-name-v2".to_string()].into(),
                ..Default::default()
            },
        );
        let html = seat_name_html("neon1-x", Some(link));
        assert!(
            html.contains(r#"href="/seat/neon1-x""#) && html.contains("our-page"),
            "{html}"
        );
        assert!(!html.contains(link));
    }

    #[test]
    fn a_seats_page_goes_to_the_https_address() {
        let to = |host: &str, base: Option<&str>| secure_seat_url(host, base, "a1-x");
        let base = Some("https://box.ts.net/");
        assert_eq!(
            to("100.1.2.3:31994", base).as_deref(),
            Some("https://box.ts.net/seat/a1-x")
        );
        assert!(to("box.ts.net:31994", base).is_some()); // the plain port of the same name
        assert_eq!(to("box.ts.net", base), None); // there already: no loop
        assert_eq!(to("127.0.0.1:31994", base), None);
        assert_eq!(to("100.1.2.3:31994", None), None);
        assert_eq!(to("100.1.2.3:31994", Some("http://box/")), None);
    }

    #[test]
    fn only_our_own_page_reaches_a_seat() {
        let ok = |host: &str, origin: Option<&str>, typing: bool| {
            let mut h = axum::http::HeaderMap::new();
            h.insert("host", host.parse().unwrap());
            if let Some(o) = origin {
                h.insert("origin", o.parse().unwrap());
            }
            from_our_page(&h, typing)
        };
        assert!(ok("127.0.0.1:31994", Some("http://127.0.0.1:31994"), true));
        assert!(ok("box:31994", Some("http://box:31994"), true));
        assert!(ok(
            "box.tail1.ts.net",
            Some("https://box.tail1.ts.net"),
            true
        ));
        assert!(ok("127.0.0.1:31994", None, false));
        assert!(!ok("127.0.0.1:31994", None, true));
        assert!(!ok("127.0.0.1:31994", Some("https://evil.example"), true));
        assert!(!ok("127.0.0.1:31994", Some("https://evil.example"), false));
        assert!(!ok(
            "evil.example:31994",
            Some("http://evil.example:31994"),
            true
        ));
    }

    #[test]
    fn worker_rows_carry_sort_keys_for_every_sortable_column() {
        let w = crate::types::WorkerInfo {
            id: "Neon1-Box-Alpha".into(),
            tags: vec!["worker".into(), "a\"b".into()],
            max_claims: 1,
            claim_count: 2,
            current_thought: None,
            registered_at: 1000,
            last_heartbeat: 2000,
            last_status: None,
            last_phase: None,
            last_task_id: None,
            workflow: None,
            overlays: vec![],
            pool: None,
            model_kind: Some("Neon".into()),
            effort: Some("High".into()),
            context: Some(crate::types::ContextUse {
                used: 854_000,
                limit: 1_000_000,
                at: 0,
            }),
            worktree_id: None,
            lease_role: None,
        };
        let a = worker_sort_attrs(&w, "Working T-1: Fix", "Gemini");
        assert_eq!(
            a,
            r#"data-k-id="neon1-box-alpha" data-k-co="0" data-k-project="alpha" data-k-task="working t-1: fix" data-k-model="neon" data-k-effort="3" data-k-pool="gemini" data-k-context="15" data-k-workspace="" data-k-registered="1000" data-k-heartbeat="2000" data-k-claims="2""#
        );
        let mut c = w.clone();
        c.id = "orc-alpha".into();
        c.tags = vec!["coordinator".into(), "project:alpha".into()];
        assert!(
            worker_sort_attrs(&c, "idle", "").contains(r#"data-k-co="1" data-k-project="alpha""#)
        );
        assert!(effort_rank(None) < effort_rank(Some("low")));
        let bar = context_html(w.context.as_ref());
        assert!(
            bar.contains(r#"class="ctx high""#)
                && bar.contains("width:15%")
                && bar.contains("854k of 1000k tokens used")
        );
        assert!(!context_html(None).contains("ctx"));
        let t = |id: &str, title: Option<&str>, st: &str| {
            (id.to_string(), title.map(String::from), st.to_string())
        };
        assert_eq!(worker_task_text(None), "idle");
        assert_eq!(
            worker_task_text(Some(&t("T-1", Some("Fix it"), "working"))),
            "working T-1: Fix it"
        );
        assert_eq!(
            worker_task_text(Some(&t("T-1", Some(" "), "working"))),
            "working T-1"
        );
        assert_eq!(
            worker_task_text(Some(&t("T-2", Some("Fix it"), "assigned"))),
            "assigned T-2"
        );
        assert!(effort_rank(Some("high")) < effort_rank(Some("xhigh")));
        assert!(effort_rank(Some("xhigh")) < effort_rank(Some("max")));
    }

    #[test]
    fn quota_series_buckets_newest_per_5_minutes_and_skips_old_and_bad_lines() {
        let h = [
            r#"{"observed_at": 1000, "pool": "claude", "window": "weekly", "remaining_pct": 90.0, "resets_at": 9000}"#,
            r#"{"observed_at": 1100, "pool": "claude", "window": "weekly", "remaining_pct": 89.0, "resets_at": 9000}"#,
            r#"{"observed_at": 1300, "pool": "claude", "window": "weekly", "remaining_pct": 88.0, "resets_at": 9000}"#,
            r#"{"observed_at": 50, "pool": "claude", "window": "weekly", "remaining_pct": 99.0}"#,
            r#"not json"#,
            r#"{"observed_at": 1200, "pool": "antigravity_gemini", "window": "five_hour", "remaining_pct": 40.0, "resets_at": null}"#,
        ]
        .join("\n");
        let s = quota_series_from(&h, 900);
        // 1000 and 1100 share bucket 3 (900..1200): the newer wins; 1300 is bucket 4; 50 is too old.
        assert_eq!(
            s["claude/weekly"],
            serde_json::json!([[1100, 89.0, 9000], [1300, 88.0, 9000]])
        );
        assert_eq!(
            s["antigravity_gemini/five_hour"],
            serde_json::json!([[1200, 40.0, null]])
        );
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn test_health_response_serialization() {
        let response = HealthResponse {
            status: "healthy",
            version: "0.1.0",
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("healthy"));
        assert!(json.contains("0.1.0"));
    }

    #[tokio::test]
    async fn test_active_workers_grouped_by_coordinator() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let ids_cfg = crate::config::IdsConfig::default();
        let states_cfg = Arc::new(StatesConfig::default());

        // Coordinators: two on `alpha`, one on `beta`.
        for (id, model, effort) in [
            ("orc1-linux-alpha", "claude-opus", "high"),
            ("orc2-linux-alpha", "gemini-neon", "medium"),
            ("orc-box-beta", "claude-opus", "low"),
        ] {
            db.register_worker(
                Some(id.to_string()),
                vec!["coordinator".to_string()],
                true,
                &ids_cfg,
                None,
                vec![],
                None,
            )
            .unwrap();
            db.set_worker_profile(id, Some(model), Some(effort))
                .unwrap();
        }

        // Workers on `alpha`: w1 working (active on worktree), w2 idle (standby), w3 assigned.
        for (id, wt_active) in [
            ("w1-linux-alpha", Some(true)),
            ("w2-linux-alpha", Some(false)),
        ] {
            db.bind_worktree(&crate::db::worktrees::BindWorktreeInput {
                worker_id: id.to_string(),
                worktree: Some("buildbox:/srv/dv/alpha".to_string()),
                machine: None,
                path: None,
                project: Some("alpha".to_string()),
                pool: Some("claude".to_string()),
                model_kind: Some("claude-opus".to_string()),
                effort: None,
                make_active: wt_active,
            })
            .unwrap();
        }
        db.set_worker_profile("w1-linux-alpha", None, Some("high"))
            .unwrap();
        db.register_worker(
            Some("w3-linux-alpha".to_string()),
            vec![],
            true,
            &ids_cfg,
            None,
            vec![],
            None,
        )
        .unwrap();

        // Worker on `beta` (idle) and orphan worker on `solo` (idle, no coordinator).
        for id in ["w1-linux-beta", "stray-linux-solo"] {
            db.register_worker(
                Some(id.to_string()),
                vec![],
                true,
                &ids_cfg,
                None,
                vec![],
                None,
            )
            .unwrap();
        }

        // Tasks: T-1 working by w1-linux-alpha, T-2 assigned to w3-linux-alpha.
        db.with_conn(|conn| {
            let now = crate::db::now_ms();
            conn.execute(
                "INSERT INTO tasks (id, title, status, worker_id, priority, created_at, updated_at)
                 VALUES ('T-1', 'Build widget', 'working', 'w1-linux-alpha', 5, ?1, ?1)",
                rusqlite::params![now],
            )?;
            conn.execute(
                "INSERT INTO tasks (id, title, status, worker_id, priority, created_at, updated_at)
                 VALUES ('T-2', 'Queued item', 'assigned', 'w3-linux-alpha', 5, ?1, ?1)",
                rusqlite::params![now],
            )?;
            Ok(())
        })
        .unwrap();

        // A seat that gave its Remote Control link shows its name as that link.
        db.set_worker_remote_url(
            "w1-linux-beta",
            Some("https://antigravity.google.com/r/abc-v2?p=c%2Fdef"),
        )
        .unwrap();

        let server = DashboardServer::new(Arc::clone(&db), 0, states_cfg);
        let html = api_active_workers(State(server)).await.0;
        assert!(
            html.contains(r#"<a class="remote-link" href="https://antigravity.google.com/r/abc-v2?p=c%2Fdef" target="_blank""#)
                && html.contains(">w1-linux-beta</a>"),
            "html={}",
            html
        );
        assert!(
            !html.contains(">w1-linux-alpha</a>"),
            "no link given: plain name"
        );
        println!("=== ACTIVE WORKERS HTML ===\n{}\n=== END ===", html);

        // Two coordinators on `alpha` appear in order, before `beta`, before `No coordinator`.
        let pos_alpha = html
            .find("orc1-linux-alpha")
            .expect("missing orc1-linux-alpha");
        let pos_alpha2 = html
            .find("orc2-linux-alpha")
            .expect("missing orc2-linux-alpha");
        let pos_w1_a = html.find("w1-linux-alpha").expect("missing w1-linux-alpha");
        let pos_beta = html.find("orc-box-beta").expect("missing orc-box-beta");
        let pos_w1_b = html.find("w1-linux-beta").expect("missing w1-linux-beta");
        let pos_orphan_hdr = html
            .find("No coordinator")
            .expect("missing No coordinator group");
        let pos_stray = html
            .find("stray-linux-solo")
            .expect("missing stray-linux-solo");

        assert!(pos_alpha < pos_alpha2 && pos_alpha2 < pos_w1_a);
        assert!(pos_w1_a < pos_beta && pos_beta < pos_w1_b);
        assert!(pos_w1_b < pos_orphan_hdr && pos_orphan_hdr < pos_stray);

        // States, model/effort, worktree roles, and coordinator counts.
        assert!(html.contains("working T-1: Build widget"), "html={}", html);
        assert!(html.contains("assigned T-2"), "html={}", html);
        assert!(html.contains("idle"), "html={}", html);
        assert!(html.contains("claude-opus"), "html={}", html);
        assert!(html.contains("high"), "html={}", html);
        assert!(html.contains("active"), "html={}", html);
        assert!(html.contains("standby"), "html={}", html);
        assert!(
            html.contains("1 working / 1 assigned / 1 idle"),
            "html={}",
            html
        );
        assert!(html.contains("0 working / 1 idle"), "html={}", html);
    }

    #[tokio::test]
    async fn api_finding_grade_edits_pins_unpins_and_validates() {
        use axum::body::to_bytes;

        let db = Arc::new(Database::open_in_memory().unwrap());
        let states_cfg = Arc::new(StatesConfig::default());
        let ids_cfg = crate::config::IdsConfig::default();
        db.create_task(
            Some("F-API-1".to_string()),
            "Dashboard editable finding".to_string(),
            None,
            None,
            None,
            Some(5),
            None,
            None,
            None,
            None,
            None,
            &states_cfg,
            &ids_cfg,
        )
        .unwrap();
        db.grade_task(
            "F-API-1",
            "orc1",
            &crate::db::grades::GradeInput {
                project: Some("task".into()),
                class: Some("soon".into()),
                set: Some("opus/neon".into()),
                effort: Some("medium".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let server = DashboardServer::new(Arc::clone(&db), 0, states_cfg);

        // GET /api/findings returns pinned: [] initially.
        let resp = api_findings(
            State(server.clone()),
            Query(std::collections::HashMap::new()),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body["findings"][0]["pinned"], serde_json::json!([]));

        // POST /api/findings/{task_id}/grade edits fields, pins them, and records graded_by owner.
        let req: DashboardGradeRequest = serde_json::from_value(serde_json::json!({
            "class": "release",
            "effort": "high",
            "sanitizer": "asan+ubsan"
        }))
        .unwrap();
        let resp = api_finding_grade(
            State(server.clone()),
            Path("F-API-1".to_string()),
            Json(req),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let row: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(row["class"], "release");
        assert_eq!(row["effort"], "high");
        assert_eq!(row["sanitizer"], "asan+ubsan");
        assert_eq!(row["graded_by"], "owner");
        assert_eq!(
            row["pinned"],
            serde_json::json!(["class", "effort", "sanitizer"])
        );

        // Clearing sanitizer to "" pins sanitizer as unset.
        let req: DashboardGradeRequest =
            serde_json::from_value(serde_json::json!({ "sanitizer": "" })).unwrap();
        let resp = api_finding_grade(
            State(server.clone()),
            Path("F-API-1".to_string()),
            Json(req),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let row: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert!(row.get("sanitizer").is_none(), "{}", row);
        assert_eq!(
            row["pinned"],
            serde_json::json!(["class", "effort", "sanitizer"])
        );

        // Unpinning `class` removes only `class` from pinned.
        let req: DashboardGradeRequest =
            serde_json::from_value(serde_json::json!({ "unpin": ["class"] })).unwrap();
        let resp = api_finding_grade(
            State(server.clone()),
            Path("F-API-1".to_string()),
            Json(req),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let row: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(row["pinned"], serde_json::json!(["effort", "sanitizer"]));

        // Invalid class returns 400.
        let req: DashboardGradeRequest =
            serde_json::from_value(serde_json::json!({ "class": "bogus" })).unwrap();
        let resp = api_finding_grade(
            State(server.clone()),
            Path("F-API-1".to_string()),
            Json(req),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);

        // Unknown task returns 404.
        let req: DashboardGradeRequest =
            serde_json::from_value(serde_json::json!({ "class": "nit" })).unwrap();
        let resp =
            api_finding_grade(State(server), Path("NO-SUCH-TASK".to_string()), Json(req)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
    }

    async fn http_req(addr: SocketAddr, method: &str, path: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let raw = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        s.write_all(raw.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf).into_owned();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, body.to_string())
    }

    #[tokio::test]
    async fn groups_and_what_they_said_are_served() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.with_conn(|c| {
            Ok(c.execute_batch(
                "INSERT INTO workers (id, tags, max_claims, registered_at, last_heartbeat) VALUES
                     ('orc-x', '[\"coordinator\"]', 1, 1, 1), ('a-x', '[]', 1, 1, 1), ('b-x', '[]', 1, 1, 1);
                 INSERT INTO tasks (id, title, status, priority, created_at, updated_at) VALUES ('t-1', 'T', 'working', 5, 1, 1);",
            )?)
        })
        .unwrap();
        let change = crate::db::groups::GroupChange {
            brief: Some("Design <it>".into()),
            members: vec![("a-x".into(), Some("writes".into())), ("b-x".into(), None)],
            tasks: Some(vec!["t-1".into()]),
            ..Default::default()
        };
        db.collaborate("orc-x", Some("g one"), &change).unwrap();
        db.group_post("a-x", None, &[], "hello").unwrap();
        let server = DashboardServer::new(Arc::clone(&db), 0, Arc::new(StatesConfig::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(server)).await;
        });
        assert_eq!(http_req(addr, "GET", "/groups/g%20one").await.0, 200);
        let (_, all) = http_req(addr, "GET", "/api/groups").await;
        assert!(all.contains("\"messages\":1"), "{all}");
        let (_, one) = http_req(addr, "GET", "/api/groups/g%20one").await;
        assert!(
            one.contains("\"text\":\"hello\"") && one.contains("\"part\":\"writes\""),
            "{one}"
        );
        assert_eq!(http_req(addr, "GET", "/api/groups/none").await.0, 404);
        let (_, page) = http_req(addr, "GET", "/tasks/t-1").await;
        assert!(page.contains("/groups/g one") && page.contains("Worked on together"));
        task.abort();
    }

    #[tokio::test]
    async fn notices_page_serves_menu_and_api_cancels_from_list() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let states_cfg = Arc::new(StatesConfig::default());
        let now = now_ms();
        let n1 = db
            .schedule_notice(
                &["orc-beta".to_string()],
                &[],
                "orc-alpha",
                "03:00: start the ASan run",
                true,
                now + 3_600_000,
                None,
            )
            .unwrap();
        let n2 = db
            .schedule_notice(
                &["coordinators".to_string()],
                &[],
                "orc-alpha",
                "daily quota review",
                false,
                now + 7_200_000,
                Some("daily"),
            )
            .unwrap();

        let server = DashboardServer::new(Arc::clone(&db), 0, states_cfg);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(server)).await;
        });

        // GET /notices answers 200 and holds the shared menu.
        let (status, html) = http_req(addr, "GET", "/notices").await;
        assert_eq!(status, 200);
        for href in [
            "href=\"/\"",
            "href=\"/workers\"",
            "href=\"/tasks\"",
            "href=\"/findings\"",
            "href=\"/notices\"",
            "href=\"/graph\"",
            "href=\"/activity\"",
            "href=\"/file-marks\"",
            "href=\"/metrics\"",
            "href=\"/quota\"",
            "href=\"/settings\"",
            "href=\"/sql\"",
        ] {
            assert!(html.contains(href), "missing {} in /notices", href);
        }

        // Every template keeps the Notices link right after Findings.
        for (name, tpl) in [
            ("base", templates::BASE_TEMPLATE),
            ("index", templates::INDEX_TEMPLATE),
            ("workers", templates::WORKERS_TEMPLATE),
            ("tasks", templates::TASKS_TEMPLATE),
            ("task_detail", templates::TASK_DETAIL_TEMPLATE),
            ("activity", templates::ACTIVITY_TEMPLATE),
            ("findings", templates::FINDINGS_TEMPLATE),
            ("notices", templates::NOTICES_TEMPLATE),
            ("groups", templates::GROUPS_TEMPLATE),
            ("machines", templates::MACHINES_TEMPLATE),
            ("seat", templates::SEAT_TEMPLATE),
            ("file_marks", templates::FILE_MARKS_TEMPLATE),
            ("metrics", templates::METRICS_TEMPLATE),
            ("dep_graph", templates::DEP_GRAPH_TEMPLATE),
            ("sql_query", templates::SQL_QUERY_TEMPLATE),
            ("quota", templates::QUOTA_TEMPLATE),
            ("settings", templates::SETTINGS_TEMPLATE),
        ] {
            let pf = tpl
                .find("href=\"/findings\"")
                .unwrap_or_else(|| panic!("{} missing /findings nav link", name));
            let pn = tpl
                .find("href=\"/notices\"")
                .unwrap_or_else(|| panic!("{} missing /notices nav link", name));
            let pg = tpl
                .find("href=\"/graph\"")
                .unwrap_or_else(|| panic!("{} missing /graph nav link", name));
            assert!(
                tpl.contains("href=\"/machines\""),
                "{} missing /machines nav link",
                name
            );
            assert!(
                pf < pn && pn < pg,
                "{}: /notices must sit between /findings and /graph",
                name
            );
        }

        // GET /api/notices/scheduled lists both scheduled notices.
        let (status, body) = http_req(addr, "GET", "/api/notices/scheduled").await;
        assert_eq!(status, 200);
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["count"], 2, "{}", body);

        // DELETE /api/notices/scheduled/{id} cancels n1 and removes it from the scheduled list.
        let (status, body) =
            http_req(addr, "DELETE", &format!("/api/notices/scheduled/{}", n1.id)).await;
        assert_eq!(status, 200, "{}", body);
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["ok"], true);
        assert_eq!(del["cancelled"]["status"], "cancelled");

        let (status, body) = http_req(addr, "GET", "/api/notices/scheduled").await;
        assert_eq!(status, 200);
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["count"], 1, "{}", body);
        assert_eq!(j["notices"][0]["id"], n2.id);

        // ?all=true still includes the cancelled notice, and cancelling again returns 400.
        let (status, body) = http_req(addr, "GET", "/api/notices/scheduled?all=true").await;
        assert_eq!(status, 200);
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["count"], 2, "{}", body);

        let (status, _) =
            http_req(addr, "DELETE", &format!("/api/notices/scheduled/{}", n1.id)).await;
        assert_eq!(status, 400);

        task.abort();
    }

    /// Links read from tmux: a registered seat takes its pane's link; a tmux seat not registered gets a row.
    #[test]
    fn tmux_links_reach_registered_and_unregistered_seats() {
        let w = |id: &str, url: Option<&str>| crate::db::dashboard::DashboardWorker {
            id: id.into(),
            current_thought: None,
            claim_count: 0,
            is_coordinator: false,
            model_kind: None,
            effort: None,
            worktree_id: None,
            is_worktree_active: false,
            active_task_id: None,
            active_task_title: None,
            active_task_status: None,
            remote_url: url.map(Into::into),
            tmux_only: false,
            waiting_on: None,
        };
        let links: std::collections::HashMap<String, String> = [
            ("opus1-linux-x", "https://claude.ai/code/session_01new"),
            (
                "neon1-box-x",
                "https://antigravity.google.com/r/a-v2?p=c%2Fb",
            ),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        let out = with_tmux_links(
            vec![
                w(
                    "opus1-linux-x",
                    Some("https://claude.ai/code/session_01old"),
                ),
                w("orc-box-x", None),
            ],
            &links,
        );
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[0].remote_url.as_deref(),
            Some("https://claude.ai/code/session_01old"),
            "the link the seat sent wins over its pane's"
        );
        assert!(out[1].remote_url.is_none());
        assert!(out[2].tmux_only && out[2].id == "neon1-box-x");
        let html = render_active_workers_html(&out);
        assert!(html.contains(">neon1-box-x</a>") && html.contains("in tmux, not connected"));
        assert!(html.contains("https://claude.ai/code/session_01old"));
        let out = with_tmux_links(vec![w("opus1-linux-x", None)], &links);
        assert_eq!(
            out[0].remote_url.as_deref(),
            Some("https://claude.ai/code/session_01new"),
            "none sent: the pane's"
        );
    }

    #[tokio::test]
    async fn dashboard_sql_and_delete_routes_refuse_deleting_findings() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let states_cfg = Arc::new(StatesConfig::default());
        let ids_cfg = crate::config::IdsConfig::default();

        for (id, title) in [("F-KEEP", "Protected finding"), ("T-PLAIN", "Plain task")] {
            db.create_task(
                Some(id.to_string()),
                title.to_string(),
                None,
                None,
                None,
                Some(5),
                None,
                None,
                None,
                None,
                None,
                &states_cfg,
                &ids_cfg,
            )
            .unwrap();
        }
        db.grade_task(
            "F-KEEP",
            "orc1",
            &crate::db::grades::GradeInput {
                project: Some("task".into()),
                class: Some("release".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let server = DashboardServer::new(Arc::clone(&db), 0, states_cfg);

        // DELETE FROM task_grades through POST /api/sql/execute is refused naming the rule, and the row stays.
        let html = api_sql_execute(
            State(server.clone()),
            Form(SqlQueryForm {
                sql: "DELETE FROM task_grades WHERE task_id = 'F-KEEP'".to_string(),
                limit: Some(100),
            }),
        )
        .await
        .0;
        assert!(html.contains("error-message"), "html={}", html);
        assert!(
            html.contains("findings are kept; cancel instead"),
            "html={}",
            html
        );
        assert!(db.current_grade("F-KEEP").unwrap().is_some());

        // DROP TABLE task_grade_pins is also refused naming the rule.
        let html = api_sql_execute(
            State(server.clone()),
            Form(SqlQueryForm {
                sql: "DROP TABLE task_grade_pins".to_string(),
                limit: Some(100),
            }),
        )
        .await
        .0;
        assert!(
            html.contains("findings are kept; cancel instead"),
            "html={}",
            html
        );

        // A SELECT still works and returns the finding row.
        let html = api_sql_execute(
            State(server.clone()),
            Form(SqlQueryForm {
                sql: "SELECT task_id, class FROM task_grades WHERE task_id = 'F-KEEP'".to_string(),
                limit: Some(100),
            }),
        )
        .await
        .0;
        assert!(!html.contains("error-message"), "html={}", html);
        assert!(
            html.contains("F-KEEP") && html.contains("release"),
            "html={}",
            html
        );

        // Dashboard bulk delete refuses the graded finding ( naming the rule ) and leaves it intact,
        // while allowing deletion of an ungraded task.
        let bulk = api_tasks_bulk(
            State(server.clone()),
            Json(BulkOperationRequest {
                action: "delete".to_string(),
                task_ids: vec!["F-KEEP".to_string()],
                status: None,
            }),
        )
        .await
        .0;
        assert!(!bulk.success);
        assert_eq!(bulk.affected, 0);
        assert!(
            bulk.error
                .as_deref()
                .unwrap_or("")
                .contains("findings are kept; cancel instead"),
            "{:?}",
            bulk
        );
        assert!(db.get_finding("F-KEEP").unwrap().is_some());

        let bulk_plain = api_tasks_bulk(
            State(server),
            Json(BulkOperationRequest {
                action: "delete".to_string(),
                task_ids: vec!["T-PLAIN".to_string()],
                status: None,
            }),
        )
        .await
        .0;
        assert!(bulk_plain.success);
        assert_eq!(bulk_plain.affected, 1);
    }
}

#[cfg(test)]
mod truncate_tests {
    use super::{truncate_start, truncate_string};

    #[test]
    fn truncation_never_splits_a_character() {
        let title =
            "Q2 - the λ-calculus reading: every rule, its reason, and the day it was learned";
        let t = truncate_string(title, 50);
        assert_eq!(t.chars().count(), 50);
        assert!(t.ends_with("..."));
        assert_eq!(truncate_string("short", 50), "short");
        let path = "/data/dv/λ/ünïcode/a/very/long/path/to/some/file/in/the/tree.rs";
        let p = truncate_start(path, 40);
        assert_eq!(p.chars().count(), 40);
        assert!(p.starts_with("...") && p.ends_with("tree.rs"));
    }
}
