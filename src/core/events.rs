use crate::core::config::{FileSig, file_uri_ro, files_signature};
use crate::core::model::{ThreadSample, clean_title, stamp_ms};
use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn wal_sidecars(path: &Path) -> (PathBuf, PathBuf) {
    let base = path.as_os_str().to_string_lossy();
    (
        PathBuf::from(format!("{base}-shm")),
        PathBuf::from(format!("{base}-wal")),
    )
}

fn prefer_immutable(path: &Path) -> bool {
    let (shm, wal) = wal_sidecars(path);
    if shm.exists() {
        return false;
    }
    match fs::metadata(wal) {
        Ok(meta) => meta.len() == 0,
        Err(_) => true,
    }
}

fn can_fallback_immutable(path: &Path) -> bool {
    let (shm, _) = wal_sidecars(path);
    !shm.exists()
}

pub fn open_codex_dbs_ro(codex_home: &Path) -> Result<Connection, String> {
    let state_path = codex_home.join("state_5.sqlite");
    let hist_path = codex_home.join("thread_history_1.sqlite");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let state_imm = prefer_immutable(&state_path);
    let conn = match Connection::open_with_flags(file_uri_ro(&state_path, state_imm), flags) {
        Ok(c) => c,
        Err(e) if !state_imm && can_fallback_immutable(&state_path) => {
            Connection::open_with_flags(file_uri_ro(&state_path, true), flags)
                .map_err(|e2| format!("open state_5.sqlite failed: {e2} (initial: {e})"))?
        }
        Err(e) => return Err(format!("open state_5.sqlite failed: {e}")),
    };
    let _ = conn.busy_timeout(Duration::from_secs(3));

    let hist_imm = prefer_immutable(&hist_path);
    let attach_res = conn.execute("ATTACH DATABASE ?1 AS h", [file_uri_ro(&hist_path, hist_imm)]);
    if let Err(e) = attach_res {
        if !hist_imm && can_fallback_immutable(&hist_path) {
            conn.execute("ATTACH DATABASE ?1 AS h", [file_uri_ro(&hist_path, true)])
                .map_err(|e2| format!("attach thread_history_1.sqlite failed: {e2} (initial: {e})"))?;
        } else {
            return Err(format!("attach thread_history_1.sqlite failed: {e}"));
        }
    }
    Ok(conn)
}

pub fn db_signature(codex_home: &Path) -> FileSig {
    files_signature(
        codex_home,
        &[
            "state_5.sqlite",
            "state_5.sqlite-wal",
            "state_5.sqlite-shm",
            "thread_history_1.sqlite",
            "thread_history_1.sqlite-wal",
            "thread_history_1.sqlite-shm",
        ],
    )
}

pub fn active_since(started_sec: i64, codex_home: &Path) -> Result<bool, String> {
    let conn = open_codex_dbs_ro(codex_home)?;
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM h.thread_turns current \
             LEFT JOIN threads t ON t.id=current.thread_id \
             WHERE (t.id IS NULL OR (t.archived=0 AND t.source='vscode')) \
               AND current.status='inProgress' AND COALESCE(current.started_at, t.updated_at)>=?1 \
               AND NOT EXISTS (SELECT 1 FROM h.thread_turns newer \
                               WHERE newer.thread_id=current.thread_id \
                                 AND newer.rollout_ordinal>current.rollout_ordinal) \
             LIMIT 1",
            [started_sec],
            |row| row.get(0),
        )
        .ok();
    Ok(found.is_some())
}

type CacheKey = (i64, Option<i64>, Option<String>);

pub struct LocalCollector {
    cache: HashMap<String, (CacheKey, i64, i64)>,
    last_sig: Option<FileSig>,
    last_scan: Option<Instant>,
    pub last_rows: Vec<ThreadSample>,
}

impl Default for LocalCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalCollector {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            last_sig: None,
            last_scan: None,
            last_rows: Vec::new(),
        }
    }

    /// Returns Ok(true) if fresh rows were scanned and changed, Ok(false) if skipped or unchanged.
    pub fn poll(&mut self, codex_home: &Path, force: bool) -> Result<bool, String> {
        let sig = db_signature(codex_home);
        let now = Instant::now();
        if !force
            && self.last_sig.as_ref() == Some(&sig)
            && self
                .last_scan
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(60))
        {
            return Ok(false);
        }

        let rows = self.collect(codex_home)?;
        self.last_sig = Some(sig);
        self.last_scan = Some(now);
        let changed = rows != self.last_rows;
        self.last_rows = rows;
        Ok(changed)
    }

    pub fn collect(&mut self, codex_home: &Path) -> Result<Vec<ThreadSample>, String> {
        let conn = open_codex_dbs_ro(codex_home)?;
        let cols: HashSet<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(threads)")
                .map_err(|e| format!("pragma threads failed: {e}"))?;
            stmt.query_map([], |row| row.get::<_, String>(1))
                .map_err(|e| format!("read threads columns failed: {e}"))?
                .filter_map(Result::ok)
                .collect()
        };
        let name_expr = if cols.contains("name") { "t.name" } else { "NULL" };
        let project_expr = if cols.contains("project_id") {
            "t.project_id"
        } else {
            "NULL"
        };

        let query = format!(
            "SELECT t.id, t.cwd, t.updated_at_ms, t.source, {name_expr}, t.title, {project_expr}, \
               (SELECT rollout_ordinal FROM h.thread_items WHERE thread_id=t.id ORDER BY rollout_ordinal DESC LIMIT 1), \
               (SELECT final_agent_item_id FROM h.thread_turns WHERE thread_id=t.id ORDER BY rollout_ordinal DESC LIMIT 1), \
               (SELECT status FROM h.thread_turns WHERE thread_id=t.id ORDER BY rollout_ordinal DESC LIMIT 1), \
               (SELECT started_at FROM h.thread_turns WHERE thread_id=t.id ORDER BY rollout_ordinal DESC LIMIT 1) \
             FROM threads t \
             WHERE t.archived=0 AND t.attached_thread_parent_id IS NULL \
               AND (t.thread_source IN ('user','chatgpt_handoff','realtime_voice') OR t.thread_source IS NULL) \
               AND t.source IN ('vscode','cli')"
        );

        let mut prompt_stmt = conn
            .prepare(
                "SELECT created_at_ms FROM h.thread_items \
                 WHERE thread_id=?1 AND item_type='userMessage' \
                 ORDER BY rollout_ordinal DESC LIMIT 1",
            )
            .map_err(|e| format!("prepare prompt query failed: {e}"))?;
        let mut reply_stmt = conn
            .prepare(
                "SELECT coalesce(i.completed_at_ms, t.completed_at*1000, i.created_at_ms) \
                 FROM h.thread_turns t JOIN h.thread_items i \
                   ON i.thread_id=t.thread_id AND i.turn_id=t.turn_id AND i.item_id=t.final_agent_item_id \
                 WHERE t.thread_id=?1 AND t.status='completed' AND i.item_type='agentMessage' \
                   AND t.first_user_item_id IS NOT NULL \
                   AND coalesce(json_extract(i.item_json,'$.phase'),'final_answer')='final_answer' \
                 ORDER BY t.rollout_ordinal DESC LIMIT 1",
            )
            .map_err(|e| format!("prepare reply query failed: {e}"))?;

        let mut stmt = conn
            .prepare(&query)
            .map_err(|e| format!("prepare threads query failed: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<i64>>(10)?.unwrap_or(0),
                ))
            })
            .map_err(|e| format!("query threads failed: {e}"))?;

        let mut next_cache = HashMap::new();
        let mut results = Vec::new();
        for item in rows {
            let (
                id,
                cwd,
                updated_at_ms,
                source,
                name,
                title,
                db_project_id,
                recent_ord,
                completed_id,
                turn_status,
                turn_started_sec,
            ) = item.map_err(|e| format!("read thread row failed: {e}"))?;

            let ck: CacheKey = (updated_at_ms, recent_ord, completed_id);
            let (prompt_ms, reply_ms) = if let Some((old_ck, p, r)) = self.cache.get(&id)
                && *old_ck == ck
            {
                (*p, *r)
            } else {
                let p = prompt_stmt
                    .query_row([&id], |r| r.get::<_, Option<i64>>(0))
                    .ok()
                    .flatten()
                    .map(stamp_ms)
                    .unwrap_or(0);
                let r = reply_stmt
                    .query_row([&id], |r| r.get::<_, Option<i64>>(0))
                    .ok()
                    .flatten()
                    .map(stamp_ms)
                    .unwrap_or(0);
                (p, r)
            };

            next_cache.insert(id.clone(), (ck, prompt_ms, reply_ms));
            if prompt_ms > 0 || reply_ms > 0 || turn_status.as_deref() == Some("inProgress") {
                results.push(ThreadSample {
                    id,
                    cwd,
                    prompt_ms,
                    reply_ms,
                    title: clean_title(name.as_deref(), title.as_deref()),
                    db_project_id,
                    source,
                    turn_status,
                    turn_started_sec,
                    updated_at_ms,
                });
            }
        }
        self.cache = next_cache;
        Ok(results)
    }
}
