use crate::core::config::GlobalConfig;
use crate::core::model::{
    BusyState, ProjectInfo, RecentSession, SessionStatus, SortMode, ThreadSample, normalize_path,
};
use std::collections::{HashMap, HashSet};

pub struct RootIndex {
    exact: HashMap<(String, String), HashSet<String>>,
    sorted_by_host: HashMap<String, Vec<String>>,
}

impl RootIndex {
    pub fn build(projects: &HashMap<String, ProjectInfo>) -> Self {
        let mut exact: HashMap<(String, String), HashSet<String>> = HashMap::new();
        for (pid, pr) in projects {
            for root in &pr.roots {
                if root.is_empty() {
                    continue;
                }
                let norm = normalize_path(root);
                exact
                    .entry((pr.host.clone(), norm))
                    .or_default()
                    .insert(pid.clone());
            }
        }
        let mut sorted_by_host: HashMap<String, Vec<String>> = HashMap::new();
        for (host, root) in exact.keys() {
            sorted_by_host
                .entry(host.clone())
                .or_default()
                .push(root.clone());
        }
        for roots in sorted_by_host.values_mut() {
            roots.sort_by_key(|r| std::cmp::Reverse(r.len()));
        }
        Self {
            exact,
            sorted_by_host,
        }
    }
}

pub fn resolve_project<'a>(
    sample: &ThreadSample,
    host: &str,
    config: &GlobalConfig,
    projects: &'a HashMap<String, ProjectInfo>,
    index: &RootIndex,
) -> Option<&'a ProjectInfo> {
    if config.projectless_thread_ids.contains(&sample.id) {
        return None;
    }
    if let Some(pid) = config.thread_assignments.get(&sample.id) {
        return projects.get(pid).filter(|pr| pr.host == host);
    }
    if let Some(pid) = sample.db_project_id.as_deref()
        && let Some(pr) = projects.get(pid)
        && pr.host == host
    {
        return Some(pr);
    }
    if sample.cwd.is_empty() {
        return None;
    }
    let norm_cwd = normalize_path(&sample.cwd);
    if let Some(opts) = index.exact.get(&(host.to_string(), norm_cwd.clone())) {
        if opts.len() == 1 {
            let pid = opts.iter().next()?;
            return projects.get(pid);
        }
        return None;
    }
    if let Some(candidates) = index.sorted_by_host.get(host) {
        for root in candidates {
            let matches = (root == "/" && norm_cwd.starts_with('/'))
                || (norm_cwd.len() > root.len()
                    && norm_cwd.starts_with(root.as_str())
                    && norm_cwd.as_bytes()[root.len()] == b'/');
            if matches {
                let opts = index.exact.get(&(host.to_string(), root.clone()))?;
                if opts.len() == 1 {
                    let pid = opts.iter().next()?;
                    return projects.get(pid);
                }
                return None;
            }
        }
    }
    None
}

pub fn attach<'a>(
    config: &GlobalConfig,
    projects: &'a HashMap<String, ProjectInfo>,
    samples_by_host: &HashMap<String, Vec<ThreadSample>>,
    index: &RootIndex,
) -> HashMap<String, (i64, i64)> {
    let mut events: HashMap<String, (i64, i64)> = HashMap::new();
    for (host, rows) in samples_by_host {
        for row in rows {
            let Some(pr) = resolve_project(row, host, config, projects, index) else {
                continue;
            };
            let entry = events.entry(pr.id.clone()).or_insert((0, 0));
            if row.prompt_ms > entry.0 {
                entry.0 = row.prompt_ms;
            }
            if row.reply_ms > entry.1 {
                entry.1 = row.reply_ms;
            }
        }
    }
    events
}

pub fn order_projects(
    config: &GlobalConfig,
    projects: &HashMap<String, ProjectInfo>,
    events: &HashMap<String, (i64, i64)>,
    mode: SortMode,
) -> Vec<String> {
    let mut available: Vec<String> = config
        .project_order
        .iter()
        .filter(|pid| projects.contains_key(*pid) && !config.protected_project_ids.contains(*pid))
        .cloned()
        .collect();
    available.sort_by_key(|pid| {
        let pair = events.get(pid).copied().unwrap_or((0, 0));
        let ts = match mode {
            SortMode::Prompt => pair.0,
            SortMode::Response => pair.1,
        };
        std::cmp::Reverse(ts)
    });
    available
}

pub fn is_turn_active(
    host: &str,
    sample: &ThreadSample,
    desktop_since_sec: i64,
    now_sec: f64,
) -> bool {
    if sample.turn_status.as_deref() != Some("inProgress") {
        return false;
    }
    let mut ts = if sample.turn_started_sec > 0 {
        sample.turn_started_sec
    } else if sample.updated_at_ms > 0 {
        sample.updated_at_ms / 1000
    } else {
        0
    };
    if ts >= 100_000_000_000 {
        ts /= 1000;
    }
    if host == "local" && sample.source == "cli" {
        if sample.updated_at_ms <= 0 {
            return false;
        }
        let age = now_sec - (sample.updated_at_ms as f64 / 1000.0);
        age <= 1800.0 && (ts == 0 || (now_sec - ts as f64) <= 21_600.0)
    } else {
        desktop_since_sec > 0 && ts >= desktop_since_sec
    }
}

pub fn recent_sessions(
    config: &GlobalConfig,
    projects: &HashMap<String, ProjectInfo>,
    samples_by_host: &HashMap<String, Vec<ThreadSample>>,
    index: &RootIndex,
    mode: SortMode,
    desktop_since_sec: i64,
    now_sec: f64,
    limit: usize,
) -> Vec<RecentSession> {
    let mut items: Vec<(i64, i64, String, RecentSession)> = Vec::new();
    for (host, rows) in samples_by_host {
        let host_unread = config.unread_by_host.get(host);
        for row in rows {
            let Some(pr) = resolve_project(row, host, config, projects, index) else {
                continue;
            };
            let running = is_turn_active(host, row, desktop_since_sec, now_sec);
            if row.prompt_ms <= 0 && row.reply_ms <= 0 && !running {
                continue;
            }
            let status = if running {
                SessionStatus::Running
            } else if host_unread.is_some_and(|set| set.contains(&row.id)) {
                SessionStatus::Unread
            } else {
                SessionStatus::Idle
            };
            let mut sort_ts = match mode {
                SortMode::Prompt => {
                    if row.prompt_ms > 0 {
                        row.prompt_ms
                    } else {
                        row.reply_ms
                    }
                }
                SortMode::Response => {
                    if running {
                        row.prompt_ms.max(row.reply_ms)
                    } else if row.reply_ms > 0 {
                        row.reply_ms
                    } else {
                        row.prompt_ms
                    }
                }
            };
            if sort_ts <= 0 && running {
                sort_ts = row.updated_at_ms;
            }
            let title = if row.title.is_empty() {
                pr.name.clone()
            } else {
                row.title.clone()
            };
            items.push((
                sort_ts.max(0),
                row.updated_at_ms.max(0),
                row.id.clone(),
                RecentSession {
                    id: row.id.clone(),
                    host: host.clone(),
                    machine: pr.machine.clone(),
                    project: pr.name.clone(),
                    title,
                    status,
                    prompt_at: row.prompt_ms.max(0),
                    reply_at: row.reply_ms.max(0),
                },
            ));
        }
    }
    items.sort_by(|a, b| (b.0, b.1, &b.2).cmp(&(a.0, a.1, &a.2)));
    items.into_iter().take(limit).map(|x| x.3).collect()
}

pub fn busy_status(
    samples_by_host: &HashMap<String, Vec<ThreadSample>>,
    desktop_since_sec: i64,
    now_sec: f64,
) -> BusyState {
    let mut state = BusyState::default();
    for (host, rows) in samples_by_host {
        for row in rows {
            if host == "local" && row.source != "vscode" {
                continue;
            }
            if is_turn_active(host, row, desktop_since_sec, now_sec) {
                if host == "local" {
                    state.local = true;
                } else {
                    state.remote = true;
                }
                if state.local && state.remote {
                    return state;
                }
            }
        }
    }
    state
}
