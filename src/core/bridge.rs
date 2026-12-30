use crate::core::model::BridgeStatus;
use crate::core::ws::{self, WsWriter};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FAST_INTERVAL: Duration = Duration::from_millis(1600);
const IDLE_INTERVAL: Duration = Duration::from_secs(30);
const CMD_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECT_ATTEMPTS: u32 = 3;
const CONNECT_RETRY_BASE: Duration = Duration::from_millis(1500);
const UNSUPPORTED_COOLDOWN: Duration = Duration::from_secs(60);
const BINDING_NAME: &str = "__codexProjectSortNotify";

pub const SIDEBAR_JS: &str = include_str!("../../assets/sidebar.js");

pub fn parse_port_file_content(raw: &str) -> Option<(u16, String)> {
    let mut lines = raw.lines();
    let port_str = lines.next()?.trim();
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    let ws_path = lines.next()?.trim();
    if !ws_path.starts_with("/devtools/browser/") || ws_path.chars().any(char::is_whitespace) {
        return None;
    }
    Some((port, ws_path.to_string()))
}

pub fn read_port_file(path: &Path) -> Option<(u16, String)> {
    let raw = fs::read_to_string(path).ok()?;
    parse_port_file_content(&raw)
}

pub(crate) type WakeCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Default)]
pub(crate) struct ConnectRetryState {
    pub attempts: u32,
    pub next_retry_at: Option<Instant>,
}

impl ConnectRetryState {
    pub fn is_exhausted(&self) -> bool {
        self.attempts >= MAX_CONNECT_ATTEMPTS
    }

    pub fn should_wait(&self, now: Instant) -> bool {
        self.next_retry_at.is_some_and(|at| now < at)
    }

    pub fn record_failure(&mut self, now: Instant) -> bool {
        self.attempts = self.attempts.saturating_add(1);
        if self.attempts < MAX_CONNECT_ATTEMPTS {
            let factor = 1u32 << (self.attempts - 1);
            self.next_retry_at = Some(now + CONNECT_RETRY_BASE * factor);
            false
        } else {
            self.next_retry_at = Some(now + UNSUPPORTED_COOLDOWN);
            true
        }
    }

    pub fn reset(&mut self) {
        self.attempts = 0;
        self.next_retry_at = None;
    }
}

#[derive(Clone)]
pub struct CdpAbortHandle {
    writer: Arc<Mutex<WsWriter>>,
    closed: Arc<AtomicBool>,
}

impl CdpAbortHandle {
    pub fn abort(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut w) = self.writer.lock() {
            w.close();
        }
    }
}

pub struct CdpClient {
    seq: AtomicU64,
    writer: Arc<Mutex<WsWriter>>,
    pending: Arc<Mutex<HashMap<u64, Sender<Result<Value, String>>>>>,
    detached: Arc<Mutex<Vec<String>>>,
    invalidated: Arc<Mutex<Vec<String>>>,
    closed: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
}

impl CdpClient {
    pub fn connect_simple(port: u16, ws_path: &str) -> Result<Self, String> {
        Self::connect(port, ws_path, None)
    }

    pub fn connect(
        port: u16,
        ws_path: &str,
        on_wake: Option<WakeCallback>,
    ) -> Result<Self, String> {
        let (ws_writer, mut ws_reader) = ws::connect_loopback(port, ws_path, CONNECT_TIMEOUT)
            .map_err(|e| format!("connect cdp websocket: {e}"))?;
        let writer = Arc::new(Mutex::new(ws_writer));
        let pending: Arc<Mutex<HashMap<u64, Sender<Result<Value, String>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let detached: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let invalidated: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let w_clone = Arc::clone(&writer);
        let p_clone = Arc::clone(&pending);
        let d_clone = Arc::clone(&detached);
        let i_clone = Arc::clone(&invalidated);
        let c_clone = Arc::clone(&closed);

        let reader_thread = thread::Builder::new()
            .name("cdp-reader".to_string())
            .spawn(move || {
                loop {
                    let frame = match ws_reader.read_message(&w_clone) {
                        Ok(Some(bytes)) => bytes,
                        Ok(None) | Err(_) => break,
                    };
                    if frame.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_slice::<Value>(&frame) else {
                        continue;
                    };
                    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                        let tx = p_clone.lock().ok().and_then(|mut map| map.remove(&id));
                        if let Some(tx) = tx {
                            if let Some(err) = msg.get("error") {
                                let m = err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("cdp error")
                                    .to_string();
                                let _ = tx.send(Err(m));
                            } else {
                                let res = msg.get("result").cloned().unwrap_or(Value::Null);
                                let _ = tx.send(Ok(res));
                            }
                        }
                    } else if let Some(method) = msg.get("method").and_then(Value::as_str) {
                        let mut should_wake = false;
                        match method {
                            "Target.detachedFromTarget" => {
                                if let Some(sid) = msg
                                    .get("params")
                                    .and_then(|p| p.get("sessionId"))
                                    .and_then(Value::as_str)
                                    && let Ok(mut list) = d_clone.lock()
                                {
                                    list.push(sid.to_string());
                                    should_wake = true;
                                }
                            }
                            "Target.targetCreated" | "Target.targetInfoChanged" => {
                                if let Some(info) =
                                    msg.get("params").and_then(|p| p.get("targetInfo"))
                                {
                                    let kind = info
                                        .get("type")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let url = info
                                        .get("url")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    if kind == "page" && url.starts_with("app://-/") {
                                        should_wake = true;
                                    }
                                }
                            }
                            "Target.targetDestroyed" => {
                                should_wake = true;
                            }
                            "Runtime.executionContextDestroyed"
                            | "Runtime.executionContextsCleared" => {
                                if let Some(sid) = msg.get("sessionId").and_then(Value::as_str)
                                    && let Ok(mut list) = i_clone.lock()
                                {
                                    list.push(sid.to_string());
                                    should_wake = true;
                                }
                            }
                            "Runtime.bindingCalled" => {
                                let name = msg
                                    .get("params")
                                    .and_then(|p| p.get("name"))
                                    .and_then(Value::as_str);
                                if name == Some(BINDING_NAME)
                                    && msg.get("sessionId").and_then(Value::as_str).is_some()
                                {
                                    should_wake = true;
                                }
                            }
                            _ => {}
                        }
                        if should_wake && let Some(wake) = &on_wake {
                            wake();
                        }
                    }
                }
                c_clone.store(true, Ordering::SeqCst);
                if let Ok(mut map) = p_clone.lock() {
                    for (_, tx) in map.drain() {
                        let _ = tx.send(Err("closed".to_string()));
                    }
                }
                if let Some(wake) = &on_wake {
                    wake();
                }
            })
            .ok();

        Ok(Self {
            seq: AtomicU64::new(0),
            writer,
            pending,
            detached,
            invalidated,
            closed,
            reader_thread,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn abort_handle(&self) -> CdpAbortHandle {
        CdpAbortHandle {
            writer: Arc::clone(&self.writer),
            closed: Arc::clone(&self.closed),
        }
    }

    pub fn drain_detached(&self) -> Vec<String> {
        self.detached
            .lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default()
    }

    pub fn drain_invalidated(&self) -> Vec<String> {
        self.invalidated
            .lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default()
    }

    pub fn enable_target_discovery(&self) {
        let _ = self.send("Target.setDiscoverTargets", json!({ "discover": true }), None);
    }

    pub fn send(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        if self.is_closed() {
            return Err("closed".to_string());
        }
        let id = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .map_err(|_| "pending lock poisoned".to_string())?
            .insert(id, tx);

        let mut payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            payload["sessionId"] = Value::String(sid.to_string());
        }
        let bytes = serde_json::to_vec(&payload).map_err(|e| format!("encode cdp: {e}"))?;

        let write_res = self
            .writer
            .lock()
            .map_err(|_| "writer lock poisoned".to_string())
            .and_then(|mut w| w.send_text(&bytes).map_err(|e| format!("write cdp: {e}")));
        if let Err(err) = write_res {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            self.closed.store(true, Ordering::SeqCst);
            return Err(err);
        }

        match rx.recv_timeout(CMD_TIMEOUT) {
            Ok(res) => res,
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err("timeout".to_string())
            }
        }
    }

    pub fn windows(&self) -> Result<Vec<(String, String)>, String> {
        let res = self.send("Target.getTargets", json!({}), None)?;
        let Some(arr) = res.get("targetInfos").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for t in arr {
            let kind = t.get("type").and_then(Value::as_str).unwrap_or("");
            let url = t.get("url").and_then(Value::as_str).unwrap_or("");
            if kind == "page"
                && url.starts_with("app://-/")
                && let Some(tid) = t.get("targetId").and_then(Value::as_str)
            {
                out.push((tid.to_string(), url.to_string()));
            }
        }
        Ok(out)
    }

    pub fn attach(&self, target_id: &str) -> Result<String, String> {
        let res = self.send(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
        )?;
        let sid = res
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "missing sessionId".to_string())?;
        let _ = self.send("Runtime.enable", json!({}), Some(&sid));
        let _ = self.send(
            "Runtime.addBinding",
            json!({ "name": BINDING_NAME }),
            Some(&sid),
        );
        Ok(sid)
    }

    pub fn evaluate(&self, session_id: &str, expression: &str) -> Result<Value, String> {
        let res = self.send(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true
            }),
            Some(session_id),
        )?;
        if res.get("exceptionDetails").is_some() {
            return Err("view error".to_string());
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub fn connect_view(&self, session_id: &str) -> Result<Option<String>, String> {
        let group = "project-order-discovery";
        let result = (|| {
            let eval = self.send(
                "Runtime.evaluate",
                json!({ "expression": "Object.prototype", "objectGroup": group }),
                Some(session_id),
            )?;
            let proto_id = eval
                .get("result")
                .and_then(|r| r.get("objectId"))
                .and_then(Value::as_str)
                .ok_or_else(|| "missing Object.prototype objectId".to_string())?;
            let queried = self.send(
                "Runtime.queryObjects",
                json!({ "prototypeObjectId": proto_id, "objectGroup": group }),
                Some(session_id),
            )?;
            let objects_id = queried
                .get("objects")
                .and_then(|o| o.get("objectId"))
                .and_then(Value::as_str)
                .ok_or_else(|| "missing objects objectId".to_string())?;
            let mounted = self.send(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": objects_id,
                    "objectGroup": "project-order-view",
                    "functionDeclaration": SIDEBAR_JS,
                }),
                Some(session_id),
            )?;
            if mounted.get("exceptionDetails").is_some() {
                return Err("mount failed".to_string());
            }
            Ok(mounted
                .get("result")
                .and_then(|r| r.get("objectId"))
                .and_then(Value::as_str)
                .map(str::to_string))
        })();
        let _ = self.send(
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": group }),
            Some(session_id),
        );
        result
    }

    pub fn invoke_view(
        &self,
        session_id: &str,
        object_id: &str,
        method: &str,
        value: Option<Value>,
    ) -> Result<Value, String> {
        let args = match value {
            Some(v) => json!([{ "value": method }, { "value": v }]),
            None => json!([{ "value": method }]),
        };
        let res = self.send(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "returnByValue": true,
                "functionDeclaration": "function(m,v){return this[m](v)}",
                "arguments": args
            }),
            Some(session_id),
        )?;
        if res.get("exceptionDetails").is_some() {
            return Err("view unavailable".to_string());
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub fn detach(&self, session_id: &str) {
        let _ = self.send(
            "Target.detachFromTarget",
            json!({ "sessionId": session_id }),
            None,
        );
    }

    pub fn shutdown(mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut w) = self.writer.lock() {
            w.close();
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

struct ViewState {
    sid: String,
    object_id: Option<String>,
    retry: ConnectRetryState,
    last_key: Option<String>,
}

pub struct ProjectBridge {
    client: CdpClient,
    views: HashMap<String, ViewState>,
    discovery_enabled: bool,
}

impl ProjectBridge {
    pub fn new(client: CdpClient) -> Self {
        Self {
            client,
            views: HashMap::new(),
            discovery_enabled: false,
        }
    }

    pub fn client(&self) -> &CdpClient {
        &self.client
    }

    pub fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    pub fn tick(&mut self, ids: &[String]) -> BridgeStatus {
        if !self.discovery_enabled {
            self.discovery_enabled = true;
            self.client.enable_target_discovery();
        }
        for detached_sid in self.client.drain_detached() {
            self.views.retain(|_, v| v.sid != detached_sid);
        }
        for invalidated_sid in self.client.drain_invalidated() {
            for v in self.views.values_mut() {
                if v.sid == invalidated_sid {
                    v.object_id = None;
                    v.last_key = None;
                    v.retry.reset();
                }
            }
        }
        let Ok(targets) = self.client.windows() else {
            return if self.client.is_closed() {
                BridgeStatus::Unsupported
            } else {
                BridgeStatus::Waiting
            };
        };
        let live_ids: HashSet<&str> = targets.iter().map(|(tid, _)| tid.as_str()).collect();
        let stale_ids: Vec<String> = self
            .views
            .keys()
            .filter(|tid| !live_ids.contains(tid.as_str()))
            .cloned()
            .collect();
        for tid in stale_ids {
            if let Some(v) = self.views.remove(&tid) {
                self.client.detach(&v.sid);
            }
        }

        let ids_key = serde_json::to_string(ids).unwrap_or_default();
        let mut best = BridgeStatus::Waiting;

        for (target_id, _) in targets {
            let sid = if let Some(existing) = self.views.get(&target_id) {
                existing.sid.clone()
            } else {
                let Ok(new_sid) = self.client.attach(&target_id) else {
                    continue;
                };
                self.views.insert(
                    target_id.clone(),
                    ViewState {
                        sid: new_sid.clone(),
                        object_id: None,
                        retry: ConnectRetryState::default(),
                        last_key: None,
                    },
                );
                new_sid
            };

            let step = (|| -> Result<Option<BridgeStatus>, String> {
                let obj_id_opt = self
                    .views
                    .get(&target_id)
                    .and_then(|v| v.object_id.clone());
                let object_id = if let Some(oid) = obj_id_opt {
                    oid
                } else {
                    let ready = self.client.evaluate(
                        &sid,
                        "document.readyState==='complete' && !!document.querySelector('[data-app-action-sidebar-project-id]')",
                    )?;
                    if ready.as_bool() != Some(true) {
                        return Ok(None);
                    }
                    let now = Instant::now();
                    if let Some(v) = self.views.get(&target_id)
                        && v.retry.should_wait(now)
                    {
                        return Ok(if v.retry.is_exhausted() {
                            Some(BridgeStatus::Unsupported)
                        } else {
                            None
                        });
                    }
                    match self.client.connect_view(&sid)? {
                        Some(oid) => {
                            if let Some(v) = self.views.get_mut(&target_id) {
                                v.object_id = Some(oid.clone());
                                v.retry.reset();
                            }
                            oid
                        }
                        None => {
                            let exhausted = self
                                .views
                                .get_mut(&target_id)
                                .is_some_and(|v| v.retry.record_failure(Instant::now()));
                            return Ok(if exhausted {
                                Some(BridgeStatus::Unsupported)
                            } else {
                                None
                            });
                        }
                    }
                };

                let needs_apply = self
                    .views
                    .get(&target_id)
                    .and_then(|v| v.last_key.as_deref())
                    != Some(ids_key.as_str());
                if needs_apply {
                    self.client
                        .invoke_view(&sid, &object_id, "apply", Some(json!(ids)))?;
                    if let Some(v) = self.views.get_mut(&target_id) {
                        v.last_key = Some(ids_key.clone());
                    }
                    thread::sleep(Duration::from_millis(180));
                }

                let status_val = self.client.invoke_view(&sid, &object_id, "status", None)?;
                let manual = status_val
                    .get("manual")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let sorted = status_val
                    .get("sorted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let verified = status_val
                    .get("verified")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let matched = status_val
                    .get("matched")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let st = if manual {
                    BridgeStatus::Manual
                } else if !sorted {
                    BridgeStatus::Mismatch
                } else if verified {
                    BridgeStatus::Verified
                } else if matched > 0 {
                    BridgeStatus::Sorted
                } else {
                    BridgeStatus::Waiting
                };
                Ok(Some(st))
            })();

            match step {
                Ok(Some(st)) => {
                    if st.rank() > best.rank() {
                        best = st;
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    if self.views.remove(&target_id).is_some() {
                        crate::core::log::log_line(&format!(
                            "bridge view error (target={target_id}): {err}"
                        ));
                    }
                    let _ = self.client.send(
                        "Runtime.releaseObjectGroup",
                        json!({ "objectGroup": "project-order-view" }),
                        Some(&sid),
                    );
                    self.client.detach(&sid);
                }
            }
        }
        best
    }

    pub fn dispose_views(&mut self) {
        for (_, v) in self.views.drain() {
            if self.client.is_closed() {
                break;
            }
            if let Some(oid) = v.object_id {
                let _ = self.client.invoke_view(&v.sid, &oid, "dispose", None);
            }
            let _ = self.client.send(
                "Runtime.releaseObjectGroup",
                json!({ "objectGroup": "project-order-view" }),
                Some(&v.sid),
            );
            self.client.detach(&v.sid);
        }
    }

    pub fn close(mut self) {
        self.dispose_views();
        self.client.shutdown();
    }

    pub fn abort(self) {
        self.client.shutdown();
    }
}

pub enum BridgeCmd {
    Ready,
    Wake,
    Apply { ids: Vec<String>, missing: usize },
    Stop,
    Abort,
}

pub struct BridgeController {
    tx: Sender<BridgeCmd>,
    abort_handle: CdpAbortHandle,
    join: Option<JoinHandle<()>>,
}

impl BridgeController {
    pub fn start<F, C>(
        port: u16,
        ws_path: String,
        on_status: F,
        on_closed: C,
    ) -> Result<Self, String>
    where
        F: Fn(BridgeStatus, usize) + Send + 'static,
        C: FnOnce() + Send + 'static,
    {
        let (tx, rx): (Sender<BridgeCmd>, Receiver<BridgeCmd>) = mpsc::channel();
        let wake_tx = tx.clone();
        let wake_cb: WakeCallback = Arc::new(move || {
            let _ = wake_tx.send(BridgeCmd::Wake);
        });
        let client = CdpClient::connect(port, &ws_path, Some(wake_cb))?;
        let abort_handle = client.abort_handle();
        let join = thread::Builder::new()
            .name("bridge-controller".to_string())
            .spawn(move || {
                let mut bridge = ProjectBridge::new(client);
                let mut ready = false;
                let mut ids: Option<Vec<String>> = None;
                let mut missing: usize = 0;
                let mut last_status = BridgeStatus::Waiting;
                let mut last_emitted: Option<(BridgeStatus, usize)> = None;
                let mut on_closed = Some(on_closed);

                loop {
                    let wait = if ready && last_status == BridgeStatus::Verified {
                        IDLE_INTERVAL
                    } else {
                        FAST_INTERVAL
                    };
                    match rx.recv_timeout(wait) {
                        Ok(BridgeCmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                            bridge.close();
                            return;
                        }
                        Ok(BridgeCmd::Abort) => {
                            bridge.abort();
                            return;
                        }
                        Ok(BridgeCmd::Ready) => {
                            ready = true;
                        }
                        Ok(BridgeCmd::Wake) => {}
                        Ok(BridgeCmd::Apply {
                            ids: next_ids,
                            missing: next_missing,
                        }) => {
                            ids = Some(next_ids);
                            missing = next_missing;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    // Coalesce any queued commands.
                    while let Ok(extra) = rx.try_recv() {
                        match extra {
                            BridgeCmd::Stop => {
                                bridge.close();
                                return;
                            }
                            BridgeCmd::Abort => {
                                bridge.abort();
                                return;
                            }
                            BridgeCmd::Ready => {
                                ready = true;
                            }
                            BridgeCmd::Wake => {}
                            BridgeCmd::Apply {
                                ids: next_ids,
                                missing: next_missing,
                            } => {
                                ids = Some(next_ids);
                                missing = next_missing;
                            }
                        }
                    }

                    if bridge.is_closed() {
                        bridge.close();
                        if let Some(cb) = on_closed.take() {
                            cb();
                        }
                        return;
                    }
                    if ready && let Some(list) = ids.as_deref() {
                        let st = bridge.tick(list);
                        last_status = st;
                        if bridge.is_closed() {
                            bridge.close();
                            if let Some(cb) = on_closed.take() {
                                cb();
                            }
                            return;
                        }
                        if last_emitted != Some((st, missing)) {
                            last_emitted = Some((st, missing));
                            on_status(st, missing);
                        }
                    }
                }
            })
            .ok();
        Ok(Self {
            tx,
            abort_handle,
            join,
        })
    }

    pub fn mark_ready(&self) {
        let _ = self.tx.send(BridgeCmd::Ready);
    }

    pub fn apply(&self, ids: Vec<String>, missing: usize) {
        let _ = self.tx.send(BridgeCmd::Apply { ids, missing });
    }

    pub fn stop(mut self) {
        let _ = self.tx.send(BridgeCmd::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    pub fn abort(mut self) {
        self.abort_handle.abort();
        let _ = self.tx.send(BridgeCmd::Abort);
        if let Some(join) = self.join.take() {
            let _ = thread::Builder::new()
                .name("bridge-abort-join".to_string())
                .spawn(move || {
                    let _ = join.join();
                });
        }
    }
}
