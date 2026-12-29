use crate::core::log::log_line;
use crate::core::model::{RemoteHost, ThreadSample, clean_title, stamp_ms};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(3);
const POLL_TIMEOUT: Duration = Duration::from_secs(18);

// Pure POSIX shell + remote system `sqlite3 -json` (zero Python dependency).
const REMOTE_SHELL_SCRIPT: &str = r#"
h="$HOME/.codex"
db_sig() {
  for f in state_5.sqlite state_5.sqlite-wal state_5.sqlite-shm thread_history_1.sqlite thread_history_1.sqlite-wal thread_history_1.sqlite-shm; do
    p="$h/$f"
    if [ -e "$p" ]; then
      s=$(stat -f '%m:%z' "$p" 2>/dev/null || stat -c '%Y:%s' "$p" 2>/dev/null || echo '1:0')
      printf '%s|' "$s"
    else
      printf '0|'
    fi
  done
}
db_uri() {
  p="$1"
  if [ -e "${p}-shm" ]; then
    printf 'file://%s?mode=ro' "$p"
  elif [ ! -e "${p}-wal" ] || [ ! -s "${p}-wal" ]; then
    printf 'file://%s?mode=ro&immutable=1' "$p"
  else
    printf 'file://%s?mode=ro' "$p"
  fi
}
run_query() {
  su="$1"
  hu="$2"
  /usr/bin/sqlite3 -json "$su" "ATTACH DATABASE '$hu' AS h;
SELECT t.id, t.cwd, t.updated_at_ms, t.source,
  substr(coalesce(nullif(trim(t.name),''), t.title, ''), 1, 160) AS title,
  t.project_id,
  (SELECT created_at_ms FROM h.thread_items WHERE thread_id=t.id AND item_type='userMessage' ORDER BY rollout_ordinal DESC LIMIT 1) AS prompt_ms,
  (SELECT coalesce(i.completed_at_ms, tt.completed_at*1000, i.created_at_ms)
     FROM h.thread_turns tt JOIN h.thread_items i
       ON i.thread_id=tt.thread_id AND i.turn_id=tt.turn_id AND i.item_id=tt.final_agent_item_id
     WHERE tt.thread_id=t.id AND tt.status='completed' AND i.item_type='agentMessage'
       AND tt.first_user_item_id IS NOT NULL
       AND coalesce(json_extract(i.item_json,'$.phase'),'final_answer')='final_answer'
     ORDER BY tt.rollout_ordinal DESC LIMIT 1) AS reply_ms,
  (SELECT status FROM h.thread_turns WHERE thread_id=t.id ORDER BY rollout_ordinal DESC LIMIT 1) AS turn_status,
  (SELECT started_at FROM h.thread_turns WHERE thread_id=t.id ORDER BY rollout_ordinal DESC LIMIT 1) AS turn_started
FROM threads t
WHERE t.archived=0 AND t.attached_thread_parent_id IS NULL
  AND (t.thread_source IN ('user','chatgpt_handoff','realtime_voice') OR t.thread_source IS NULL)
  AND t.source IN ('vscode','cli');"
}
last_sig=""
last_ts=0
while IFS= read -r cmd; do
  now=$(date +%s)
  sig=$(db_sig)
  age=$((now - last_ts))
  if [ "$cmd" != "force" ] && [ -n "$last_sig" ] && [ "$sig" = "$last_sig" ] && [ "$age" -lt 60 ]; then
    echo "NOCHANGE"
    continue
  fi
  su=$(db_uri "$h/state_5.sqlite")
  hu=$(db_uri "$h/thread_history_1.sqlite")
  if ! out=$(run_query "$su" "$hu" 2>&1); then
    if [ ! -e "$h/state_5.sqlite-shm" ] || [ ! -e "$h/thread_history_1.sqlite-shm" ]; then
      su2="file://$h/state_5.sqlite?mode=ro"
      hu2="file://$h/thread_history_1.sqlite?mode=ro"
      [ ! -e "$h/state_5.sqlite-shm" ] && su2="${su2}&immutable=1"
      [ ! -e "$h/thread_history_1.sqlite-shm" ] && hu2="${hu2}&immutable=1"
      if ! out=$(run_query "$su2" "$hu2" 2>&1); then
        printf 'ERR %s\n' "$(printf '%s' "$out" | tr '\n' ' ' | cut -c1-220)"
        continue
      fi
    else
      printf 'ERR %s\n' "$(printf '%s' "$out" | tr '\n' ' ' | cut -c1-220)"
      continue
    fi
  fi
  last_sig="$sig"
  last_ts="$now"
  if [ -z "$out" ]; then
    echo "[]"
  else
    printf '%s\n' "$out" | tr '\n' ' '
    echo ""
  fi
done
"#;

pub fn backoff_seconds(is_local: bool, failures: u32) -> u64 {
    let count = failures.max(1);
    if is_local {
        (2u64 * u64::from(count)).min(15)
    } else {
        let exp = (count - 1).min(6);
        (5u64 * (1u64 << exp)).min(300)
    }
}

#[derive(Debug, Deserialize)]
struct RawRemoteRow {
    id: String,
    cwd: Option<String>,
    updated_at_ms: Option<i64>,
    source: Option<String>,
    title: Option<String>,
    project_id: Option<String>,
    prompt_ms: Option<i64>,
    reply_ms: Option<i64>,
    turn_status: Option<String>,
    turn_started: Option<i64>,
}

pub fn parse_remote_json(line: &str) -> Result<Vec<ThreadSample>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Ok(Vec::new());
    }
    let raw: Vec<RawRemoteRow> =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid remote json: {e}"))?;
    let mut rows = Vec::with_capacity(raw.len());
    for item in raw {
        let prompt_ms = stamp_ms(item.prompt_ms.unwrap_or(0));
        let reply_ms = stamp_ms(item.reply_ms.unwrap_or(0));
        if prompt_ms == 0 && reply_ms == 0 && item.turn_status.as_deref() != Some("inProgress") {
            continue;
        }
        rows.push(ThreadSample {
            id: item.id,
            cwd: item.cwd.unwrap_or_default(),
            prompt_ms,
            reply_ms,
            title: clean_title(None, item.title.as_deref()),
            db_project_id: item.project_id,
            source: item.source.unwrap_or_else(|| "vscode".to_string()),
            turn_status: item.turn_status,
            turn_started_sec: item.turn_started.unwrap_or(0),
            updated_at_ms: item.updated_at_ms.unwrap_or(0),
        });
    }
    Ok(rows)
}

#[derive(Debug)]
pub enum RemoteEvent {
    Snapshot { host_id: String, rows: Vec<ThreadSample> },
    Disconnected { host_id: String },
    Attempted { host_id: String },
}

#[derive(Default)]
struct ControlState {
    stop: bool,
    wake_seq: u64,
    force_seq: u64,
}

pub(crate) struct WorkerControl {
    state: Mutex<ControlState>,
    cv: Condvar,
}

impl WorkerControl {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(ControlState::default()),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop
    }

    pub(crate) fn snapshot_seqs(&self) -> (u64, u64) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.wake_seq, st.force_seq)
    }

    pub(crate) fn signal_stop(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.stop = true;
        self.cv.notify_all();
    }

    pub(crate) fn signal_wake(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.wake_seq = st.wake_seq.saturating_add(1);
        self.cv.notify_all();
    }

    pub(crate) fn signal_force(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.force_seq = st.force_seq.saturating_add(1);
        self.cv.notify_all();
    }

    pub(crate) fn wait_timeout(
        &self,
        duration: Duration,
        seen_wake: &mut u64,
        seen_force: &mut u64,
    ) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stop {
            return true;
        }
        if st.wake_seq != *seen_wake || st.force_seq != *seen_force {
            *seen_wake = st.wake_seq;
            *seen_force = st.force_seq;
            return false;
        }
        let (next, _) = self
            .cv
            .wait_timeout(st, duration)
            .unwrap_or_else(|e| e.into_inner());
        *seen_wake = next.wake_seq;
        *seen_force = next.force_seq;
        next.stop
    }
}

pub struct RemoteWorker {
    pub conn_sig: (Option<String>, Option<String>, Option<u16>),
    ctrl: Arc<WorkerControl>,
    handle: Option<JoinHandle<()>>,
}

impl RemoteWorker {
    pub fn spawn(host: RemoteHost, events_tx: mpsc::Sender<RemoteEvent>, one_shot: bool) -> Self {
        Self::spawn_with_callback(host, one_shot, move |ev| {
            let _ = events_tx.send(ev);
        })
    }

    pub fn spawn_with_callback<F>(host: RemoteHost, one_shot: bool, on_event: F) -> Self
    where
        F: Fn(RemoteEvent) + Send + 'static,
    {
        let conn_sig = host.conn_signature();
        let ctrl = Arc::new(WorkerControl::new());
        let worker_ctrl = Arc::clone(&ctrl);
        let handle = thread::Builder::new()
            .name(format!("remote-{}", host.label()))
            .spawn(move || {
                run_remote_loop(host, worker_ctrl, on_event, one_shot);
            })
            .ok();
        Self {
            conn_sig,
            ctrl,
            handle,
        }
    }

    pub fn wake(&self) {
        self.ctrl.signal_wake();
    }

    pub fn request_force(&self) {
        self.ctrl.signal_force();
    }

    pub fn stop(mut self) {
        self.ctrl.signal_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

type SshHandle = (
    Child,
    ChildStdin,
    Receiver<Option<String>>,
    Arc<Mutex<String>>,
    Option<JoinHandle<()>>,
);

fn spawn_ssh(host: &RemoteHost) -> Result<SshHandle, String> {
    let dest = host
        .destination()
        .ok_or_else(|| "missing ssh destination".to_string())?;
    let mut cmd = Command::new("/usr/bin/ssh");
    cmd.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=2",
    ]);
    if let Some(port) = host.ssh_port {
        cmd.args(["-p", &port.to_string()]);
    }
    cmd.args(["--", dest, "sh -s"]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("spawn ssh failed: {e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "missing ssh stdin".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing ssh stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "missing ssh stderr".to_string())?;

    stdin
        .write_all(REMOTE_SHELL_SCRIPT.as_bytes())
        .and_then(|_| stdin.flush())
        .map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            format!("write remote script failed: {e}")
        })?;

    let (line_tx, line_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = line_tx.send(None);
                    break;
                }
                Ok(_) => {
                    if line_tx.send(Some(std::mem::take(&mut line))).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = line_tx.send(None);
                    break;
                }
            }
        }
    });

    let err_buf = Arc::new(Mutex::new(String::new()));
    let err_buf_clone = Arc::clone(&err_buf);
    let label = host.label().to_string();
    let stderr_handle = thread::Builder::new()
        .name(format!("remote-stderr-{label}"))
        .spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut chunk = [0u8; 1024];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..n]);
                for line in text.lines() {
                    let s = line.trim();
                    if !s.is_empty() {
                        let short: String = s.chars().take(240).collect();
                        log_line(&format!("worker {label} stderr: {short}"));
                        if let Ok(mut buf) = err_buf_clone.lock() {
                            if !buf.is_empty() {
                                buf.push(' ');
                            }
                            buf.push_str(&short);
                            if buf.len() > 400 {
                                let tail: String = buf.chars().rev().take(300).collect();
                                *buf = tail.chars().rev().collect();
                            }
                        }
                    }
                }
            }
        })
        .ok();

    Ok((child, stdin, line_rx, err_buf, stderr_handle))
}

fn kill_child(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn run_remote_loop<F>(
    host: RemoteHost,
    ctrl: Arc<WorkerControl>,
    on_event: F,
    one_shot: bool,
) where
    F: Fn(RemoteEvent),
{
    let label = host.label().to_string();
    let mut failures: u32 = 0;
    let (mut seen_wake, mut seen_force) = ctrl.snapshot_seqs();

    while !ctrl.is_stopped() {
        let fail_reason = match spawn_ssh(&host) {
            Err(err) => err,
            Ok((child, mut stdin, line_rx, err_buf, stderr_handle)) => {
                let mut connected = false;
                let mut force_next = true;
                let reason = loop {
                    if ctrl.is_stopped() {
                        kill_child(child);
                        if let Some(h) = stderr_handle {
                            let _ = h.join();
                        }
                        on_event(RemoteEvent::Disconnected {
                            host_id: host.host_id.clone(),
                        });
                        return;
                    }
                    let cmd = if force_next { "force\n" } else { "poll\n" };
                    force_next = false;
                    if let Err(e) = stdin.write_all(cmd.as_bytes()).and_then(|_| stdin.flush()) {
                        kill_child(child);
                        break format!("broken pipe: {e}");
                    }
                    let deadline = Instant::now() + POLL_TIMEOUT;
                    let response = loop {
                        if ctrl.is_stopped() {
                            kill_child(child);
                            if let Some(h) = stderr_handle {
                                let _ = h.join();
                            }
                            on_event(RemoteEvent::Disconnected {
                                host_id: host.host_id.clone(),
                            });
                            return;
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break Err("poll timeout".to_string());
                        }
                        match line_rx.recv_timeout(rem.min(Duration::from_millis(300))) {
                            Ok(Some(line)) => break Ok(line),
                            Ok(None) => break Err("connection closed".to_string()),
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                break Err("stdout closed".to_string());
                            }
                        }
                    };

                    match response {
                        Err(reason) => {
                            kill_child(child);
                            break reason;
                        }
                        Ok(line) => {
                            let trimmed = line.trim();
                            if trimmed == "NOCHANGE" {
                                // unchanged
                            } else if let Some(err) = trimmed.strip_prefix("ERR ") {
                                kill_child(child);
                                break err.to_string();
                            } else {
                                match parse_remote_json(trimmed) {
                                    Ok(rows) => {
                                        if !connected {
                                            connected = true;
                                            log_line(&format!("worker {label} connected"));
                                        }
                                        failures = 0;
                                        on_event(RemoteEvent::Snapshot {
                                            host_id: host.host_id.clone(),
                                            rows,
                                        });
                                        on_event(RemoteEvent::Attempted {
                                            host_id: host.host_id.clone(),
                                        });
                                        if one_shot {
                                            kill_child(child);
                                            if let Some(h) = stderr_handle {
                                                let _ = h.join();
                                            }
                                            return;
                                        }
                                    }
                                    Err(err) => {
                                        kill_child(child);
                                        break err;
                                    }
                                }
                            }
                        }
                    }

                    let prev_force = seen_force;
                    if ctrl.wait_timeout(POLL_INTERVAL, &mut seen_wake, &mut seen_force) {
                        kill_child(child);
                        if let Some(h) = stderr_handle {
                            let _ = h.join();
                        }
                        on_event(RemoteEvent::Disconnected {
                            host_id: host.host_id.clone(),
                        });
                        return;
                    }
                    if seen_force != prev_force {
                        force_next = true;
                    }
                };
                drop(stdin);
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                let stderr_text = err_buf
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                if stderr_text.is_empty() {
                    reason
                } else {
                    stderr_text
                }
            }
        };

        on_event(RemoteEvent::Disconnected {
            host_id: host.host_id.clone(),
        });
        on_event(RemoteEvent::Attempted {
            host_id: host.host_id.clone(),
        });

        failures = failures.saturating_add(1);
        let delay = backoff_seconds(false, failures);
        let short_reason: String = fail_reason.chars().take(240).collect();
        log_line(&format!(
            "worker {label} failed #{failures} (retry in {delay}s): {short_reason}"
        ));
        if one_shot {
            return;
        }
        let wake_before = seen_wake;
        let stop = ctrl.wait_timeout(Duration::from_secs(delay), &mut seen_wake, &mut seen_force);
        if stop {
            return;
        }
        if seen_wake != wake_before {
            failures = 0;
        }
    }
}
