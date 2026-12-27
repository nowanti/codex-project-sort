use crate::core::config::{FileSig, GlobalConfig, settings_signature};
use crate::core::events::LocalCollector;
use crate::core::log::log_line;
use crate::core::model::{ProjectInfo, RemoteHost, SortMode, ThreadSample, WatcherSnapshot};
use crate::core::ranking::{RootIndex, attach, busy_status, order_projects, recent_sessions};
use crate::core::remote::{RemoteEvent, RemoteWorker};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub enum WatcherCmd {
    UpdateSince(i64),
    Refresh,
    Wake,
    Shutdown,
}

pub struct WatcherHandle {
    cmd_tx: Sender<WatcherCmd>,
    join: Option<JoinHandle<()>>,
}

impl WatcherHandle {
    pub fn spawn<F, E>(
        codex_home: PathBuf,
        initial_since: i64,
        on_snapshot: F,
        on_error: E,
    ) -> Self
    where
        F: Fn(WatcherSnapshot) + Send + 'static,
        E: Fn() + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let join = thread::Builder::new()
            .name("project-watcher".to_string())
            .spawn(move || {
                run_loop(&codex_home, initial_since, cmd_rx, on_snapshot, on_error);
            })
            .ok();
        Self { cmd_tx, join }
    }

    pub fn update_since(&self, since: i64) {
        let _ = self.cmd_tx.send(WatcherCmd::UpdateSince(since));
    }

    pub fn refresh(&self) {
        let _ = self.cmd_tx.send(WatcherCmd::Refresh);
    }

    pub fn wake(&self) {
        let _ = self.cmd_tx.send(WatcherCmd::Wake);
    }

    pub fn stop(mut self) {
        let _ = self.cmd_tx.send(WatcherCmd::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn now_epoch_sec() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn build_snapshot(
    config: &GlobalConfig,
    projects: &HashMap<String, ProjectInfo>,
    index: &RootIndex,
    wanted: &HashSet<String>,
    received: &HashSet<String>,
    samples: &HashMap<String, Vec<ThreadSample>>,
    desktop_since: i64,
) -> WatcherSnapshot {
    let now_sec = now_epoch_sec();
    let available: HashMap<String, Vec<ThreadSample>> = samples
        .iter()
        .filter(|(host, _)| wanted.contains(*host) && received.contains(*host))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let events = attach(config, projects, &available, index);
    let prompt: Vec<String> = order_projects(config, projects, &events, SortMode::Prompt)
        .into_iter()
        .filter(|pid| projects.get(pid).is_some_and(|pr| received.contains(&pr.host)))
        .collect();
    let response: Vec<String> = order_projects(config, projects, &events, SortMode::Response)
        .into_iter()
        .filter(|pid| projects.get(pid).is_some_and(|pr| received.contains(&pr.host)))
        .collect();
    let recent_prompt = recent_sessions(
        config,
        projects,
        &available,
        index,
        SortMode::Prompt,
        desktop_since,
        now_sec,
        10,
    );
    let recent_response = recent_sessions(
        config,
        projects,
        &available,
        index,
        SortMode::Response,
        desktop_since,
        now_sec,
        10,
    );
    let busy = busy_status(&available, desktop_since, now_sec);
    let missing = wanted.iter().filter(|h| !received.contains(*h)).count();
    WatcherSnapshot {
        prompt,
        response,
        missing,
        busy,
        recent_prompt,
        recent_response,
    }
}

fn run_loop<F, E>(
    codex_home: &Path,
    initial_since: i64,
    cmd_rx: Receiver<WatcherCmd>,
    on_snapshot: F,
    on_error: E,
) where
    F: Fn(WatcherSnapshot),
    E: Fn(),
{
    let (remote_tx, remote_rx) = mpsc::channel::<RemoteEvent>();
    let mut workers: HashMap<String, RemoteWorker> = HashMap::new();
    let mut local = LocalCollector::new();
    let mut samples: HashMap<String, Vec<ThreadSample>> = HashMap::new();
    let mut received: HashSet<String> = HashSet::new();
    let mut config: Option<GlobalConfig> = None;
    let mut projects: HashMap<String, ProjectInfo> = HashMap::new();
    let mut hosts: HashMap<String, RemoteHost> = HashMap::new();
    let mut wanted: HashSet<String> = HashSet::new();
    let mut root_index = RootIndex::build(&projects);
    let mut last_settings_sig: Option<FileSig> = None;
    let mut last_evaluated_sig: Option<FileSig> = None;
    let mut previous_snap: Option<WatcherSnapshot> = None;
    let mut desktop_since = initial_since;
    let mut last_local_poll: Option<Instant> = None;
    let mut force_settings = true;
    let mut force_local = true;

    log_line(&format!("watch started (one=false, since={initial_since})"));

    loop {
        let mut recompute = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WatcherCmd::Shutdown => {
                    for (_, worker) in workers.drain() {
                        worker.stop();
                    }
                    return;
                }
                WatcherCmd::UpdateSince(since) => {
                    if desktop_since != since {
                        desktop_since = since;
                        last_evaluated_sig = None;
                        recompute = true;
                    }
                }
                WatcherCmd::Refresh => {
                    force_settings = true;
                    force_local = true;
                    for worker in workers.values() {
                        worker.request_force();
                    }
                }
                WatcherCmd::Wake => {
                    force_settings = true;
                    force_local = true;
                    for worker in workers.values() {
                        worker.wake();
                    }
                }
            }
        }

        // 1. Reload global state only when signature changes or forced.
        let sig = settings_signature(codex_home);
        if force_settings || config.is_none() || last_settings_sig.as_ref() != Some(&sig) {
            force_settings = false;
            match GlobalConfig::read(codex_home) {
                Ok(new_cfg) => {
                    let (new_projects, new_hosts) = new_cfg.inventory();
                    let new_wanted: HashSet<String> =
                        new_projects.values().map(|p| p.host.clone()).collect();
                    let to_remove: Vec<String> = workers
                        .keys()
                        .filter(|h| !new_wanted.contains(*h))
                        .cloned()
                        .collect();
                    for host_id in to_remove {
                        if let Some(w) = workers.remove(&host_id) {
                            w.stop();
                        }
                        received.remove(&host_id);
                    }
                    for host_id in &new_wanted {
                        if host_id == "local" {
                            continue;
                        }
                        let Some(host_info) = new_hosts.get(host_id) else {
                            continue;
                        };
                        let needs_spawn = match workers.get(host_id) {
                            None => true,
                            Some(existing) if existing.conn_sig != host_info.conn_signature() => {
                                log_line(&format!(
                                    "host config changed for {}, reconnecting",
                                    host_info.label()
                                ));
                                if let Some(old) = workers.remove(host_id) {
                                    old.stop();
                                }
                                received.remove(host_id);
                                true
                            }
                            Some(_) => false,
                        };
                        if needs_spawn {
                            let w = RemoteWorker::spawn(
                                host_info.clone(),
                                remote_tx.clone(),
                                false,
                            );
                            workers.insert(host_id.clone(), w);
                        }
                    }
                    root_index = RootIndex::build(&new_projects);
                    config = Some(new_cfg);
                    projects = new_projects;
                    hosts = new_hosts;
                    wanted = new_wanted;
                    last_settings_sig = Some(sig);
                    last_evaluated_sig = None;
                    recompute = true;
                }
                Err(err) => {
                    log_line(&format!("settings read skipped: {err}"));
                    if config.is_none() {
                        on_error();
                    }
                }
            }
        }

        // 2. Poll local DB every 1.5s (skips SQLite open if file signature unchanged).
        let should_poll_local = force_local
            || last_local_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(1500));
        if should_poll_local && wanted.contains("local") {
            let forced = force_local;
            force_local = false;
            last_local_poll = Some(Instant::now());
            match local.poll(codex_home, forced) {
                Ok(changed) => {
                    let was_new = received.insert("local".to_string());
                    if was_new {
                        log_line("worker local connected");
                    }
                    if was_new || changed {
                        samples.insert("local".to_string(), local.last_rows.clone());
                        recompute = true;
                    }
                }
                Err(err) => {
                    log_line(&format!("worker local error: {err}"));
                    on_error();
                }
            }
        }

        // 3. Drain remote worker events.
        while let Ok(ev) = remote_rx.try_recv() {
            match ev {
                RemoteEvent::Snapshot { host_id, rows } => {
                    received.insert(host_id.clone());
                    let prev = samples.get(&host_id);
                    if prev != Some(&rows) {
                        samples.insert(host_id, rows);
                        recompute = true;
                    }
                }
                RemoteEvent::Disconnected { host_id } => {
                    if received.remove(&host_id) {
                        recompute = true;
                    }
                }
                RemoteEvent::Attempted { .. } => {}
            }
        }

        // 4. Emit snapshot when changed; always record last_evaluated_sig so unchanged snapshots never spin.
        if (recompute || last_evaluated_sig != last_settings_sig)
            && let Some(cfg) = config.as_ref()
            && received.contains("local")
        {
            let snap = build_snapshot(
                cfg,
                &projects,
                &root_index,
                &wanted,
                &received,
                &samples,
                desktop_since,
            );
            last_evaluated_sig = last_settings_sig.clone();
            if previous_snap.as_ref() != Some(&snap) {
                previous_snap = Some(snap.clone());
                on_snapshot(snap);
            }
        }

        let _ = hosts;
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn collect_once(
    codex_home: &Path,
    desktop_since: i64,
    deadline_secs: u64,
) -> Result<WatcherSnapshot, String> {
    let config = GlobalConfig::read(codex_home)?;
    let (projects, hosts) = config.inventory();
    let wanted: HashSet<String> = projects.values().map(|p| p.host.clone()).collect();
    let root_index = RootIndex::build(&projects);
    let mut samples: HashMap<String, Vec<ThreadSample>> = HashMap::new();
    let mut received: HashSet<String> = HashSet::new();
    let mut attempted: HashSet<String> = HashSet::new();

    let (remote_tx, remote_rx) = mpsc::channel::<RemoteEvent>();
    let mut workers: Vec<RemoteWorker> = Vec::new();
    for host_id in &wanted {
        if host_id == "local" {
            continue;
        }
        if let Some(info) = hosts.get(host_id) {
            workers.push(RemoteWorker::spawn(info.clone(), remote_tx.clone(), true));
        } else {
            attempted.insert(host_id.clone());
        }
    }

    if wanted.contains("local") {
        let mut local = LocalCollector::new();
        let rows = local.collect(codex_home)?;
        samples.insert("local".to_string(), rows);
        received.insert("local".to_string());
        attempted.insert("local".to_string());
    }

    let deadline = Instant::now() + Duration::from_secs(deadline_secs);
    while attempted.len() < wanted.len() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match remote_rx.recv_timeout(rem.min(Duration::from_millis(300))) {
            Ok(RemoteEvent::Snapshot { host_id, rows }) => {
                samples.insert(host_id.clone(), rows);
                received.insert(host_id);
            }
            Ok(RemoteEvent::Attempted { host_id }) => {
                attempted.insert(host_id);
            }
            Ok(RemoteEvent::Disconnected { host_id }) => {
                received.remove(&host_id);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    for worker in workers {
        worker.stop();
    }

    Ok(build_snapshot(
        &config,
        &projects,
        &root_index,
        &wanted,
        &received,
        &samples,
        desktop_since,
    ))
}
