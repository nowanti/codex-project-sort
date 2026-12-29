use crate::core::model::CHATGPT_APP_PATH;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub fn default_port_file() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join("Library/Application Support/Codex/DevToolsActivePort"))
}

/// Launches `/Applications/ChatGPT.app` through macOS LaunchServices (`open -na`)
/// with `--remote-debugging-port=0` so ChatGPT remains its own TCC responsible process.
pub fn launch_chatgpt(profile_dir: Option<&Path>) -> io::Result<()> {
    let mut cmd = Command::new("/usr/bin/open");
    cmd.args(["-na", CHATGPT_APP_PATH]);

    if let Some(profile) = profile_dir {
        cmd.args([
            "--env",
            &format!("CODEX_HOME={}", profile.join("home").display()),
        ]);
    } else if let Ok(codex_home) = std::env::var("CODEX_HOME")
        && !codex_home.is_empty()
    {
        cmd.args(["--env", &format!("CODEX_HOME={codex_home}")]);
    }

    if let Ok(sock) = std::env::var("SSH_AUTH_SOCK")
        && !sock.is_empty()
    {
        cmd.args(["--env", &format!("SSH_AUTH_SOCK={sock}")]);
    }

    cmd.args(["--args", "--remote-debugging-port=0"]);
    if let Some(profile) = profile_dir {
        cmd.arg(format!("--user-data-dir={}/profile", profile.display()));
        cmd.arg("--no-first-run");
    }

    let status = cmd.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "open exited with status {status}"
        )))
    }
}

pub fn process_has_debug_port(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(out) = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
    else {
        return false;
    };
    out.status.success() && String::from_utf8_lossy(&out.stdout).contains("--remote-debugging-port")
}

pub fn process_ppid(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    let out = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "ppid="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<i32>().ok()
}

pub fn find_isolated_chatgpt_pid(profile_dir: &Path) -> Option<i32> {
    let needle = format!("--user-data-dir={}/profile", profile_dir.display());
    let main_bin = format!("{CHATGPT_APP_PATH}/Contents/MacOS/ChatGPT");
    let out = Command::new("/bin/ps")
        .args(["-ax", "-o", "pid=,ppid=,command="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if !line.contains(&needle) || line.contains("--type=") || !line.contains(&main_bin) {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let Some(pid_str) = parts.next()
            && let Ok(pid) = pid_str.parse::<i32>()
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

fn list_isolated_pids(profile_dir: &Path) -> Vec<i32> {
    let needle = format!("--user-data-dir={}/profile", profile_dir.display());
    let Ok(out) = Command::new("/bin/ps")
        .args(["-ax", "-o", "pid=,command="])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains(&needle))
        .filter_map(|line| line.split_whitespace().next()?.parse::<i32>().ok())
        .filter(|&pid| pid > 0)
        .collect()
}

pub fn kill_isolated_chatgpt(profile_dir: &Path) {
    let pids = list_isolated_pids(profile_dir);
    for &pid in &pids {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if list_isolated_pids(profile_dir).is_empty() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    for pid in list_isolated_pids(profile_dir) {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}
