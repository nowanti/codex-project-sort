use crate::core::model::{ProjectInfo, RemoteHost};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

pub type FileSig = Vec<(bool, u128, u64)>;

pub fn file_uri_ro(path: &Path, immutable: bool) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file://");
    for byte in raw.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(*byte as char);
            }
            b => {
                encoded.push('%');
                encoded.push_str(&format!("{b:02X}"));
            }
        }
    }
    if immutable {
        encoded.push_str("?mode=ro&immutable=1");
    } else {
        encoded.push_str("?mode=ro");
    }
    encoded
}

pub fn files_signature(base: &Path, names: &[&str]) -> FileSig {
    names
        .iter()
        .map(|name| {
            let p = base.join(name);
            match fs::metadata(p) {
                Ok(meta) => {
                    let mtime_ns = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    (true, mtime_ns, meta.len())
                }
                Err(_) => (false, 0, 0),
            }
        })
        .collect()
}

pub fn settings_signature(codex_home: &Path) -> FileSig {
    files_signature(
        codex_home,
        &[
            ".codex-global-state.sqlite",
            ".codex-global-state.sqlite-wal",
            ".codex-global-state.sqlite-journal",
        ],
    )
}

#[derive(Debug, Clone, Default)]
pub struct GlobalConfig {
    pub local_projects: Option<Value>,
    pub remote_projects: Option<Value>,
    pub project_order: Vec<String>,
    pub remote_connections: Option<Value>,
    pub thread_assignments: HashMap<String, String>,
    pub projectless_thread_ids: HashSet<String>,
    pub protected_project_ids: HashSet<String>,
    pub unread_by_host: HashMap<String, HashSet<String>>,
}

impl GlobalConfig {
    pub fn read(codex_home: &Path) -> Result<Self, String> {
        let db_path = codex_home.join(".codex-global-state.sqlite");
        let uri = file_uri_ro(&db_path, false);
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&uri, flags)
            .map_err(|e| format!("open global state failed: {e}"))?;
        let _ = conn.busy_timeout(Duration::from_secs(3));
        conn.execute_batch("BEGIN")
            .map_err(|e| format!("begin global state failed: {e}"))?;

        let keys = [
            "local-projects",
            "remote-projects",
            "project-order",
            "codex-managed-remote-connections",
            "thread-project-assignments",
            "projectless-thread-ids",
            "sidebar-custom-sections-v3",
            "unified-sidebar-pinned-order-v1",
            "pinned-project-ids",
            "electron-thread-read-state-v1",
        ];

        let mut map: HashMap<String, Option<Value>> = HashMap::new();
        {
            let mut stmt = conn
                .prepare("SELECT value FROM settings WHERE key=?")
                .map_err(|e| format!("prepare settings query failed: {e}"))?;
            for key in keys {
                let rows = stmt
                    .query_map([key], |row| row.get::<_, String>(0))
                    .map_err(|e| format!("query setting {key} failed: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("collect setting {key} failed: {e}"))?;
                if rows.len() > 1 {
                    return Err(format!("multiple settings rows for key {key}"));
                }
                let parsed = match rows.into_iter().next() {
                    Some(raw) => Some(
                        serde_json::from_str::<Value>(&raw)
                            .map_err(|e| format!("parse setting {key} failed: {e}"))?,
                    ),
                    None => None,
                };
                map.insert(key.to_string(), parsed);
            }
        }
        let _ = conn.execute_batch("COMMIT");

        let project_order = extract_string_vec(map.get("project-order").and_then(Option::as_ref));
        let projectless_thread_ids =
            extract_string_vec(map.get("projectless-thread-ids").and_then(Option::as_ref))
                .into_iter()
                .collect();

        let mut thread_assignments = HashMap::new();
        if let Some(Some(Value::Object(obj))) = map.get("thread-project-assignments") {
            for (tid, val) in obj {
                if let Some(pid) = val.get("projectId").and_then(Value::as_str) {
                    thread_assignments.insert(tid.clone(), pid.to_string());
                }
            }
        }

        let mut protected_project_ids: HashSet<String> =
            extract_string_vec(map.get("pinned-project-ids").and_then(Option::as_ref))
                .into_iter()
                .collect();
        let mut special = extract_string_vec(
            map.get("unified-sidebar-pinned-order-v1")
                .and_then(Option::as_ref),
        );
        if let Some(Some(Value::Object(groups))) = map.get("sidebar-custom-sections-v3") {
            for group in groups.values() {
                if let Some(sections) = group.get("sections").and_then(Value::as_array) {
                    for section in sections {
                        if let Some(items) = section.get("itemKeys").and_then(Value::as_array) {
                            for item in items {
                                if let Some(s) = item.as_str() {
                                    special.push(s.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        for key in special {
            if let Some(rest) = key.strip_prefix("codex:project:") {
                protected_project_ids.insert(rest.to_string());
            }
        }

        let unread_by_host = parse_unread_by_host(
            map.get("electron-thread-read-state-v1")
                .and_then(Option::as_ref),
        );

        Ok(Self {
            local_projects: map.remove("local-projects").flatten(),
            remote_projects: map.remove("remote-projects").flatten(),
            project_order,
            remote_connections: map.remove("codex-managed-remote-connections").flatten(),
            thread_assignments,
            projectless_thread_ids,
            protected_project_ids,
            unread_by_host,
        })
    }

    pub fn inventory(&self) -> (HashMap<String, ProjectInfo>, HashMap<String, RemoteHost>) {
        let mut projects = HashMap::new();
        if let Some(Value::Object(map)) = &self.local_projects {
            for val in map.values() {
                let Some(id) = val.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let name = val
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_string();
                let roots = extract_string_vec(val.get("rootPaths"));
                projects.insert(
                    id.to_string(),
                    ProjectInfo {
                        id: id.to_string(),
                        name,
                        roots,
                        host: "local".to_string(),
                        machine: "本机".to_string(),
                    },
                );
            }
        }

        let mut hosts = HashMap::new();
        if let Some(Value::Array(arr)) = &self.remote_connections {
            for val in arr {
                let Some(host_id) = val.get("hostId").and_then(Value::as_str) else {
                    continue;
                };
                if host_id.is_empty() {
                    continue;
                }
                let alias = val
                    .get("alias")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let hostname = val
                    .get("hostname")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let display_name = val
                    .get("displayName")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| alias.clone())
                    .or_else(|| hostname.clone())
                    .unwrap_or_else(|| host_id.to_string());
                let ssh_port = val
                    .get("sshPort")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok());
                hosts.insert(
                    host_id.to_string(),
                    RemoteHost {
                        host_id: host_id.to_string(),
                        display_name,
                        alias,
                        hostname,
                        ssh_port,
                    },
                );
            }
        }

        if let Some(Value::Array(arr)) = &self.remote_projects {
            for val in arr {
                let Some(host) = val.get("hostId").and_then(Value::as_str) else {
                    continue;
                };
                let Some(host_info) = hosts.get(host) else {
                    continue;
                };
                let Some(id) = val.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let name = val
                    .get("label")
                    .and_then(Value::as_str)
                    .or_else(|| val.get("name").and_then(Value::as_str))
                    .unwrap_or(id)
                    .to_string();
                let roots = val
                    .get("remotePath")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| vec![s.to_string()])
                    .unwrap_or_default();
                projects.insert(
                    id.to_string(),
                    ProjectInfo {
                        id: id.to_string(),
                        name,
                        roots,
                        host: host.to_string(),
                        machine: host_info.label().to_string(),
                    },
                );
            }
        }

        (projects, hosts)
    }
}

pub fn parse_unread_by_host(raw: Option<&Value>) -> HashMap<String, HashSet<String>> {
    let mut result: HashMap<String, HashSet<String>> = HashMap::new();
    let Some(Value::Object(by_identity)) = raw.and_then(|v| v.get("unreadByIdentity")) else {
        return result;
    };
    for host_map in by_identity.values() {
        let Some(Value::Object(entries)) = Some(host_map) else {
            continue;
        };
        for (host_exec_key, tids) in entries {
            let Some((host_key, _hash)) = host_exec_key.rsplit_once(':') else {
                continue;
            };
            let Some(arr) = tids.as_array() else {
                continue;
            };
            let set = result.entry(host_key.to_string()).or_default();
            for tid in arr {
                if let Some(s) = tid.as_str() {
                    set.insert(s.to_string());
                }
            }
        }
    }
    result
}

fn extract_string_vec(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(arr)) = value else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}
