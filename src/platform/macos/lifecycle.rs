use crate::core::countdown::{DesktopPhase, DesktopSession, UpdatePlan};
use crate::core::model::{CHATGPT_APP_PATH, CHATGPT_BUNDLE_ID};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn process_start(pid: i32) -> Option<i64> {
    if pid <= 0 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast::<c_void>(),
            size,
        )
    };
    if ret == size && info.pbi_pid as i32 == pid && info.pbi_start_tvsec > 0 {
        Some(info.pbi_start_tvsec as i64)
    } else {
        None
    }
}

pub fn singleton_lock_held_at(lock_path: &Path) -> bool {
    let Ok(target) = fs::read_link(lock_path) else {
        return false;
    };
    let Some(target_str) = target.to_str() else {
        return false;
    };
    let Some((_, pid_str)) = target_str.rsplit_once('-') else {
        return false;
    };
    let Ok(pid) = pid_str.parse::<i32>() else {
        return false;
    };
    pid > 0 && process_start(pid).is_some()
}

pub fn is_codex_singleton_lock_held() -> bool {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return false;
    };
    singleton_lock_held_at(&home.join("Library/Application Support/Codex/SingletonLock"))
}

pub struct SingleInstanceLock {
    _file: File,
}

impl SingleInstanceLock {
    pub fn try_acquire(lock_path: &Path) -> io::Result<Option<Self>> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if ret == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN)
        {
            Ok(None)
        } else {
            Err(err)
        }
    }

    pub fn try_acquire_default() -> io::Result<Option<Self>> {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "HOME unavailable"));
        };
        Self::try_acquire(&home.join("Library/Application Support/CodexProjectSort/app.lock"))
    }
}

#[derive(Clone, Copy)]
struct PhaseCacheEntry {
    modified_ns: u128,
    size: u64,
    phase: DesktopPhase,
}

static PHASE_CACHE: LazyLock<Mutex<HashMap<DesktopSession, HashMap<PathBuf, PhaseCacheEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn utc_day_string(epoch_secs: i64) -> String {
    let mut t = epoch_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        if !libc::gmtime_r(&mut t, &mut tm).is_null() {
            return format!(
                "{:04}/{:02}/{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday
            );
        }
    }
    "1970/01/01".to_string()
}

pub fn desktop_phase(session: DesktopSession) -> DesktopPhase {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return DesktopPhase::Starting;
    };
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let mut days = HashSet::new();
    days.insert(utc_day_string(session.since));
    days.insert(utc_day_string(now_sec));

    let token = format!("-{}-t0-", session.pid);
    let logs_root = home.join("Library/Logs/com.openai.codex");
    let mut current = DesktopPhase::Starting;

    for day in days {
        let dir = logs_root.join(day);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("log") {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.contains(&token) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let created_sec = meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if created_sec < session.since {
                continue;
            }
            let modified_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let size = meta.len();

            let cached = PHASE_CACHE.lock().ok().and_then(|map| {
                map.get(&session)
                    .and_then(|m| m.get(&path))
                    .filter(|e| e.modified_ns == modified_ns && e.size == size)
                    .map(|e| e.phase)
            });

            let file_phase = if let Some(p) = cached {
                p
            } else if let Ok(content) = fs::read_to_string(&path) {
                let p = DesktopPhase::from_log(&content);
                if let Ok(mut map) = PHASE_CACHE.lock() {
                    if map.len() > 4 && !map.contains_key(&session) {
                        map.clear();
                    }
                    map.entry(session).or_default().insert(
                        path,
                        PhaseCacheEntry {
                            modified_ns,
                            size,
                            phase: p,
                        },
                    );
                }
                p
            } else {
                continue;
            };

            match file_phase {
                DesktopPhase::Updating => return DesktopPhase::Updating,
                DesktopPhase::Ready => current = DesktopPhase::Ready,
                DesktopPhase::Starting => {}
            }
        }
    }
    current
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerState {
    Inactive,
    Active,
    Preparing,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanDecision {
    Wait,
    Launch,
    YieldToApp,
    Stop,
}

pub fn plan_decide(
    plan: UpdatePlan,
    state: &SparkleState,
    old_running: bool,
    another_running: bool,
    connected: bool,
) -> PlanDecision {
    if another_running {
        return PlanDecision::YieldToApp;
    }
    if old_running || connected || state.installer != InstallerState::Inactive {
        return PlanDecision::Wait;
    }
    match plan {
        UpdatePlan::Restart(build) => {
            if state.installed == Some(build) {
                PlanDecision::Launch
            } else {
                PlanDecision::Stop
            }
        }
        UpdatePlan::Install(build) => {
            if state.installed == Some(build) {
                PlanDecision::Launch
            } else {
                PlanDecision::Wait
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparkleState {
    pub installed: Option<i64>,
    pub staged: Option<i64>,
    pub installer: InstallerState,
}

impl SparkleState {
    pub fn build_at(app_bundle: &Path) -> Option<i64> {
        let info_path = app_bundle.join("Contents/Info.plist");
        let val = plist::Value::from_file(info_path).ok()?;
        let dict = val.as_dictionary()?;
        if dict.get("CFBundleIdentifier")?.as_string()? != CHATGPT_BUNDLE_ID {
            return None;
        }
        dict.get("CFBundleVersion")?.as_string()?.parse::<i64>().ok()
    }

    pub fn staged_build_in(directory: &Path) -> Option<i64> {
        let mut builds = HashSet::new();
        walk_staged_apps(directory, &mut builds);
        if builds.len() == 1 {
            builds.into_iter().next()
        } else {
            None
        }
    }

    pub fn parse_jobs(listing: &str) -> InstallerState {
        let labels: HashSet<&str> = listing
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?;
                let _status = fields.next()?;
                let label = fields.next()?;
                if fields.next().is_some() {
                    return None;
                }
                if pid.parse::<i64>().is_ok() {
                    Some(label)
                } else {
                    None
                }
            })
            .collect();
        let agent = labels.contains("com.openai.codex-sparkle-progress");
        let installer = labels.contains("com.openai.codex-sparkle-updater");
        if agent && installer {
            InstallerState::Active
        } else if agent || installer {
            InstallerState::Preparing
        } else {
            InstallerState::Inactive
        }
    }

    pub fn installer_state() -> InstallerState {
        let Ok(out) = Command::new("/bin/launchctl").arg("list").output() else {
            return InstallerState::Unknown;
        };
        if !out.status.success() || out.stdout.is_empty() {
            return InstallerState::Unknown;
        }
        Self::parse_jobs(&String::from_utf8_lossy(&out.stdout))
    }

    pub fn read(app_bundle: &Path) -> Self {
        let staged_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|h| h.join("Library/Caches/com.openai.codex/org.sparkle-project.Sparkle/Installation"));
        Self {
            installed: Self::build_at(app_bundle),
            staged: staged_dir
                .as_deref()
                .and_then(Self::staged_build_in),
            installer: Self::installer_state(),
        }
    }

    pub fn read_default() -> Self {
        Self::read(Path::new(CHATGPT_APP_PATH))
    }

    pub fn plan(self) -> Option<UpdatePlan> {
        let installed = self.installed?;
        if self.installer == InstallerState::Inactive && self.staged.is_none() {
            return Some(UpdatePlan::Restart(installed));
        }
        if self.installer == InstallerState::Active
            && let Some(staged) = self.staged
            && staged > installed
        {
            return Some(UpdatePlan::Install(staged));
        }
        None
    }
}

fn walk_staged_apps(dir: &Path, builds: &mut HashSet<i64>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) == Some("app") {
            if let Some(build) = SparkleState::build_at(&path) {
                builds.insert(build);
            }
            continue;
        }
        if path.is_dir() {
            walk_staged_apps(&path, builds);
        }
    }
}

// CoreGraphics screen availability check (console active, unlocked, display awake).
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
    fn CGDisplayIsAsleep(display: u32) -> i32;
    fn CGMainDisplayID() -> u32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const libc::c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFBooleanGetValue(boolean: *const c_void) -> bool;
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

unsafe fn dict_bool(dict: *const c_void, key: &str) -> Option<bool> {
    let c_key = std::ffi::CString::new(key).ok()?;
    let cf_key = unsafe { CFStringCreateWithCString(std::ptr::null(), c_key.as_ptr(), K_CF_STRING_ENCODING_UTF8) };
    if cf_key.is_null() {
        return None;
    }
    let val = unsafe { CFDictionaryGetValue(dict, cf_key) };
    unsafe { CFRelease(cf_key) };
    if val.is_null() {
        None
    } else {
        Some(unsafe { CFBooleanGetValue(val) })
    }
}

pub fn screen_available() -> bool {
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return false;
        }
        let on_console = dict_bool(dict, "kCGSSessionOnConsoleKey") == Some(true);
        let locked = dict_bool(dict, "CGSSessionScreenIsLocked") == Some(true);
        CFRelease(dict);
        if !on_console || locked {
            return false;
        }
        CGDisplayIsAsleep(CGMainDisplayID()) == 0
    }
}
