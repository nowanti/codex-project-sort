use crate::core::model::CHATGPT_APP_PATH;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::io::{FromRawFd, IntoRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

pub struct DesktopProcess {
    pub child: Child,
    pub pid: i32,
    pub write_pipe: File,
    pub read_pipe: File,
}

fn ensure_above_stdio(fd: RawFd) -> io::Result<RawFd> {
    if fd > 4 {
        return Ok(fd);
    }
    let moved = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) };
    unsafe {
        libc::close(fd);
    }
    if moved < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(moved)
}

fn create_pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &fd in &fds {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    Ok((fds[0], fds[1]))
}

/// Spawns `/Applications/ChatGPT.app/Contents/MacOS/ChatGPT --remote-debugging-pipe`
/// with parent->child on FD 3 and child->parent on FD 4, inheriting full parent env
/// (including `SSH_AUTH_SOCK`).
pub fn spawn_chatgpt(profile_dir: Option<&Path>) -> io::Result<DesktopProcess> {
    let (to_child_r_raw, to_child_w) = create_pipe()?;
    let (from_child_r, from_child_w_raw) = create_pipe()?;

    // Ensure child-end FDs never collide with 3/4 before dup2 inside pre_exec.
    let to_child_r = ensure_above_stdio(to_child_r_raw)?;
    let from_child_w = ensure_above_stdio(from_child_w_raw)?;

    let exec_path = format!("{CHATGPT_APP_PATH}/Contents/MacOS/ChatGPT");
    let mut cmd = Command::new(exec_path);
    cmd.arg("--remote-debugging-pipe");
    if let Some(profile) = profile_dir {
        cmd.arg(format!("--user-data-dir={}/profile", profile.display()));
        cmd.arg("--no-first-run");
        cmd.env("CODEX_HOME", profile.join("home"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        cmd.current_dir(home);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(to_child_r, 3) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(from_child_w, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            // Clear FD_CLOEXEC on 3 and 4 so they survive exec into ChatGPT.
            libc::fcntl(3, libc::F_SETFD, 0);
            libc::fcntl(4, libc::F_SETFD, 0);
            if to_child_r != 3 && to_child_r != 4 {
                libc::close(to_child_r);
            }
            if from_child_w != 3 && from_child_w != 4 {
                libc::close(from_child_w);
            }
            Ok(())
        });
    }

    let child_res = cmd.spawn();
    unsafe {
        libc::close(to_child_r);
        libc::close(from_child_w);
    }
    match child_res {
        Ok(child) => {
            let pid = child.id() as i32;
            let write_pipe = unsafe { File::from_raw_fd(to_child_w) };
            let read_pipe = unsafe { File::from_raw_fd(from_child_r) };
            Ok(DesktopProcess {
                child,
                pid,
                write_pipe,
                read_pipe,
            })
        }
        Err(err) => {
            unsafe {
                libc::close(to_child_w);
                libc::close(from_child_r);
            }
            Err(err)
        }
    }
}

/// Spawns a detached, headless helper using the current executable (`--hold-pipe <pid>`)
/// to keep ChatGPT's `--remote-debugging-pipe` FDs (3 and 4) open after this app exits,
/// so ChatGPT keeps running until the user closes it.
pub fn spawn_pipe_keeper(chatgpt_pid: i32, write_pipe: File, read_pipe: File) -> io::Result<Child> {
    let w_raw = write_pipe.into_raw_fd();
    let r_raw = read_pipe.into_raw_fd();
    let w_fd = match ensure_above_stdio(w_raw) {
        Ok(fd) => fd,
        Err(err) => {
            unsafe {
                libc::close(r_raw);
            }
            return Err(err);
        }
    };
    let r_fd = match ensure_above_stdio(r_raw) {
        Ok(fd) => fd,
        Err(err) => {
            unsafe {
                libc::close(w_fd);
            }
            return Err(err);
        }
    };

    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            unsafe {
                libc::close(w_fd);
                libc::close(r_fd);
            }
            return Err(err);
        }
    };

    let mut cmd = Command::new(exe);
    cmd.args(["--hold-pipe", &chatgpt_pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    unsafe {
        cmd.pre_exec(move || {
            let _ = libc::setsid();
            if libc::dup2(w_fd, 3) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(r_fd, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::fcntl(3, libc::F_SETFD, 0);
            libc::fcntl(4, libc::F_SETFD, 0);
            if w_fd != 3 && w_fd != 4 {
                libc::close(w_fd);
            }
            if r_fd != 3 && r_fd != 4 {
                libc::close(r_fd);
            }
            Ok(())
        });
    }

    let spawn_res = cmd.spawn();
    unsafe {
        libc::close(w_fd);
        libc::close(r_fd);
    }
    spawn_res
}

/// Headless loop for `--hold-pipe`: keeps FD 3 open and drains FD 4 until EOF
/// (when ChatGPT exits), then terminates cleanly.
pub fn run_pipe_keeper() {
    let _keep_write = unsafe { File::from_raw_fd(3) };
    let mut read_end = unsafe { File::from_raw_fd(4) };
    let mut buf = [0u8; 4096];
    loop {
        match read_end.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}
