use crate::core::config::{GlobalConfig, parse_unread_by_host};
use crate::core::countdown::{
    Activity, CountdownAction, DesktopPhase, DesktopSession, RestartCountdown, UpdatePlan,
    permits_restart,
};
use crate::core::events::{LocalCollector, active_since, db_signature, open_codex_dbs_ro};
use crate::core::model::{ProjectInfo, RecentSession, SessionStatus, SortMode, ThreadSample};
use crate::core::ranking::{RootIndex, attach, busy_status, order_projects, recent_sessions};
use crate::core::remote::{backoff_seconds, parse_remote_json};
use rusqlite::Connection;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codex-sort-unit-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn wal_readonly_without_shm_and_signature() {
    let dir = temp_dir("wal");
    let state_path = dir.join("state_5.sqlite");
    let hist_path = dir.join("thread_history_1.sqlite");

    {
        let s = Connection::open(&state_path).unwrap();
        s.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE threads(
               id, cwd, updated_at, updated_at_ms, archived, attached_thread_parent_id,
               thread_source, source, name, title, project_id
             );
             INSERT INTO threads VALUES('t1','/repo',1000,1000000,0,NULL,'user','vscode','主标题\n换行','备用标题',NULL);",
        )
        .unwrap();
        let h = Connection::open(&hist_path).unwrap();
        h.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE thread_turns(
               thread_id, turn_id, rollout_ordinal, status, started_at, completed_at,
               first_user_item_id, final_agent_item_id
             );
             CREATE TABLE thread_items(
               thread_id, turn_id, item_id, item_type, rollout_ordinal,
               created_at_ms, completed_at_ms, item_json
             );
             INSERT INTO thread_turns VALUES('t1','turn1',1,'inProgress',1000,NULL,'u1',NULL);
             INSERT INTO thread_items VALUES('t1','turn1','u1','userMessage',1,1000000,NULL,'{}');",
        )
        .unwrap();
    }

    for suffix in ["-shm", "-wal"] {
        let _ = fs::remove_file(dir.join(format!("state_5.sqlite{suffix}")));
        let _ = fs::remove_file(dir.join(format!("thread_history_1.sqlite{suffix}")));
    }

    let sig1 = db_signature(&dir);
    let _conn = open_codex_dbs_ro(&dir).unwrap();
    let mut collector = LocalCollector::new();
    assert!(collector.poll(&dir, false).unwrap());
    assert_eq!(collector.last_rows.len(), 1);
    assert_eq!(collector.last_rows[0].title, "主标题 换行");
    assert_eq!(collector.last_rows[0].turn_status.as_deref(), Some("inProgress"));
    assert_eq!(db_signature(&dir), sig1);
    // Second poll skips DB read cleanly
    assert!(!collector.poll(&dir, false).unwrap());

    assert!(active_since(500, &dir).unwrap());
    assert!(!active_since(2000, &dir).unwrap());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn attribution_protected_slots_unread_and_status_priority() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let desktop_since = now - 300;

    let unread = parse_unread_by_host(Some(&json!({
        "version": 1,
        "unreadByIdentity": {
            "acct": {
                "local:hash1": ["t-run", "t-unread"],
                "remote-ssh-codex-managed:vm1:hash2": ["t-remote-unread"]
            }
        }
    })));
    assert_eq!(
        unread.get("local").unwrap(),
        &HashSet::from(["t-run".to_string(), "t-unread".to_string()])
    );

    let config = GlobalConfig {
        project_order: vec!["p1".into(), "p2".into(), "r1".into(), "pin".into()],
        protected_project_ids: HashSet::from(["pin".into()]),
        thread_assignments: HashMap::from([("t-assigned".into(), "p2".into())]),
        projectless_thread_ids: HashSet::from(["t-none".into()]),
        unread_by_host: unread,
        ..Default::default()
    };

    let projects = HashMap::from([
        (
            "p1".into(),
            ProjectInfo {
                id: "p1".into(),
                name: "alpha".into(),
                roots: vec!["/work/alpha".into()],
                host: "local".into(),
                machine: "本机".into(),
            },
        ),
        (
            "p2".into(),
            ProjectInfo {
                id: "p2".into(),
                name: "sub".into(),
                roots: vec!["/work/alpha/sub".into()],
                host: "local".into(),
                machine: "本机".into(),
            },
        ),
        (
            "pin".into(),
            ProjectInfo {
                id: "pin".into(),
                name: "pinned".into(),
                roots: vec!["/pin".into()],
                host: "local".into(),
                machine: "本机".into(),
            },
        ),
        (
            "dup1".into(),
            ProjectInfo {
                id: "dup1".into(),
                name: "dup".into(),
                roots: vec!["/dup".into()],
                host: "local".into(),
                machine: "本机".into(),
            },
        ),
        (
            "dup2".into(),
            ProjectInfo {
                id: "dup2".into(),
                name: "dup".into(),
                roots: vec!["/dup".into()],
                host: "local".into(),
                machine: "本机".into(),
            },
        ),
        (
            "r1".into(),
            ProjectInfo {
                id: "r1".into(),
                name: "bridge".into(),
                roots: vec!["/srv/bridge".into()],
                host: "remote-ssh-codex-managed:vm1".into(),
                machine: "DevBox".into(),
            },
        ),
    ]);

    let sample = |id: &str, cwd: &str, p: i64, r: i64, db_pid: Option<&str>, src: &str, st: Option<&str>, sa: i64, upd: i64| ThreadSample {
        id: id.into(),
        cwd: cwd.into(),
        prompt_ms: p,
        reply_ms: r,
        title: id.into(),
        db_project_id: db_pid.map(str::to_string),
        source: src.into(),
        turn_status: st.map(str::to_string),
        turn_started_sec: sa,
        updated_at_ms: upd,
    };

    let samples = HashMap::from([
        (
            "local".into(),
            vec![
                sample("t-run", "/work/alpha/nested", (now - 10) * 1000, (now - 50) * 1000, None, "vscode", Some("inProgress"), now - 20, (now - 10) * 1000),
                sample("t-stale", "/work/alpha/sub/pkg", (now - 60) * 1000, (now - 55) * 1000, None, "vscode", Some("inProgress"), now - 99999, (now - 60) * 1000),
                sample("t-unread", "/other", (now - 40) * 1000, (now - 30) * 1000, Some("p1"), "vscode", Some("completed"), now - 50, (now - 30) * 1000),
                sample("t-assigned", "/other", (now - 25) * 1000, (now - 5) * 1000, None, "vscode", Some("completed"), now - 25, (now - 5) * 1000),
                sample("t-none", "/work/alpha", now * 1000, now * 1000, None, "vscode", Some("completed"), now, now * 1000),
                sample("t-dup", "/dup", now * 1000, now * 1000, None, "vscode", Some("completed"), now, now * 1000),
                sample("t-pin", "/pin", now * 1000, now * 1000, None, "vscode", Some("completed"), now, now * 1000),
            ],
        ),
        (
            "remote-ssh-codex-managed:vm1".into(),
            vec![sample(
                "t-remote-unread",
                "/srv/bridge/app",
                (now - 35) * 1000,
                (now - 20) * 1000,
                None,
                "vscode",
                Some("completed"),
                now - 40,
                (now - 20) * 1000,
            )],
        ),
    ]);

    let idx = RootIndex::build(&projects);
    let ev = attach(&config, &projects, &samples, &idx);
    assert!(!ev.contains_key("dup1"));
    assert!(!ev.contains_key("dup2"));
    assert_eq!(order_projects(&config, &projects, &ev, SortMode::Prompt), vec!["p1", "p2", "r1"]);
    assert_eq!(order_projects(&config, &projects, &ev, SortMode::Response), vec!["p2", "r1", "p1"]);

    let recent = recent_sessions(&config, &projects, &samples, &idx, SortMode::Response, desktop_since, now as f64, 10);
    let by_id: HashMap<&str, &RecentSession> = recent.iter().map(|s| (s.id.as_str(), s)).collect();
    assert_eq!(by_id["t-run"].status, SessionStatus::Running);
    assert_eq!(by_id["t-run"].project, "alpha");
    assert_eq!(by_id["t-stale"].status, SessionStatus::Idle);
    assert_eq!(by_id["t-stale"].project, "sub");
    assert_eq!(by_id["t-unread"].status, SessionStatus::Unread);
    assert_eq!(by_id["t-assigned"].project, "sub");
    assert_eq!(by_id["t-remote-unread"].status, SessionStatus::Unread);
    assert_eq!(by_id["t-remote-unread"].machine, "DevBox");
    assert!(!by_id.contains_key("t-none"));
    assert!(!by_id.contains_key("t-dup"));

    let b = busy_status(&samples, desktop_since, now as f64);
    assert!(b.local && !b.remote);
}

#[test]
fn backoff_and_remote_json_parsing() {
    assert_eq!(
        (1..=8).map(|n| backoff_seconds(false, n)).collect::<Vec<_>>(),
        vec![5, 10, 20, 40, 80, 160, 300, 300]
    );
    assert_eq!(
        [1, 2, 10].into_iter().map(|n| backoff_seconds(true, n)).collect::<Vec<_>>(),
        vec![2, 4, 15]
    );
    assert!(parse_remote_json("[]").unwrap().is_empty());
    let parsed = parse_remote_json(
        r#"[{"id":"a","cwd":"/x","updated_at_ms":1000,"source":"vscode","title":"hello\nworld","project_id":null,"prompt_ms":100,"reply_ms":null,"turn_status":"inProgress","turn_started":1700000000}]"#,
    )
    .unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].title, "hello world");
    assert_eq!(parsed[0].prompt_ms, 100_000);
}

#[test]
fn countdown_and_restart_guards() {
    let cur = DesktopSession { pid: 100, since: 120 };
    let other = DesktopSession { pid: 100, since: 121 };
    let mut cd = RestartCountdown::default();

    assert_eq!(cd.tick(Some(cur), Some(UpdatePlan::Restart(1)), DesktopPhase::Ready, Activity::Busy, true), CountdownAction::Hide);
    assert_eq!(cd.tick(Some(cur), Some(UpdatePlan::Install(2)), DesktopPhase::Ready, Activity::Idle, true), CountdownAction::Hide);
    for n in (1..=10).rev() {
        assert_eq!(cd.tick(Some(cur), Some(UpdatePlan::Restart(1)), DesktopPhase::Ready, Activity::Idle, true), CountdownAction::Show(n));
    }
    assert_eq!(
        cd.tick(Some(cur), Some(UpdatePlan::Restart(1)), DesktopPhase::Ready, Activity::Idle, true),
        CountdownAction::Restart(crate::core::countdown::RestartRequest { session: cur, plan: UpdatePlan::Restart(1) })
    );
    cd.postpone(other);
    assert_eq!(cd.tick(Some(other), Some(UpdatePlan::Restart(1)), DesktopPhase::Ready, Activity::Idle, true), CountdownAction::Hide);
    assert!(permits_restart(cur, true, Some(cur), DesktopPhase::Ready, Activity::Idle));
    assert!(!permits_restart(cur, false, Some(cur), DesktopPhase::Ready, Activity::Idle));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sparkle_session_url_and_login_item() {
    use crate::platform::macos::lifecycle::{InstallerState, PlanDecision, SparkleState, plan_decide};
    use crate::platform::macos::login_item::{is_enabled_at, set_enabled_at};
    use crate::platform::macos::session_url::build_session_url;
    use crate::platform::macos::ui::truncated_title;

    assert_eq!(SparkleState::parse_jobs("1800\t0\tcom.openai.codex-sparkle-updater\n1801\t0\tcom.openai.codex-sparkle-progress\n"), InstallerState::Active);
    assert_eq!(SparkleState::parse_jobs("1800\t0\tcom.openai.codex-sparkle-updater\n"), InstallerState::Preparing);
    assert_eq!(SparkleState::parse_jobs("-\t0\tcom.openai.codex-sparkle-progress\n"), InstallerState::Inactive);

    let st = SparkleState { installed: Some(48034), staged: None, installer: InstallerState::Inactive };
    assert_eq!(st.plan(), Some(UpdatePlan::Restart(48034)));
    assert_eq!(plan_decide(UpdatePlan::Restart(48034), &st, false, false, false), PlanDecision::Launch);
    assert_eq!(plan_decide(UpdatePlan::Restart(48034), &st, false, true, false), PlanDecision::YieldToApp);
    assert_eq!(plan_decide(UpdatePlan::Install(49000), &st, false, false, false), PlanDecision::Wait);

    let local = RecentSession {
        id: "tid-1".into(), host: "local".into(), machine: "本机".into(),
        project: "tm".into(), title: "hi".into(), status: SessionStatus::Idle, prompt_at: 1, reply_at: 2,
    };
    let remote = RecentSession {
        id: "tid-2".into(), host: "remote-ssh-codex-managed:host-1".into(), machine: "DevBox".into(),
        project: "桥".into(), title: "hi".into(), status: SessionStatus::Unread, prompt_at: 1, reply_at: 2,
    };
    assert_eq!(build_session_url(&local).as_deref(), Some("codex://threads/tid-1"));
    assert_eq!(build_session_url(&remote).as_deref(), Some("codex://threads/tid-2?hostId=remote-ssh-codex-managed%3Ahost-1"));
    assert!(truncated_title("一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十", 26).ends_with('…'));

    let dir = temp_dir("login-item");
    let plist_path = dir.join("test.plist");
    let exec_path = PathBuf::from("/Applications/Codex 项目排序.app/Contents/MacOS/codex-project-sort");
    assert!(!is_enabled_at(&plist_path, &exec_path));
    set_enabled_at(&plist_path, &exec_path, true).unwrap();
    assert!(is_enabled_at(&plist_path, &exec_path));
    let leftovers: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
    set_enabled_at(&plist_path, &exec_path, false).unwrap();
    assert!(!is_enabled_at(&plist_path, &exec_path));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bridge_status_rank_and_retry_state() {
    use crate::core::bridge::ConnectRetryState;
    use crate::core::model::BridgeStatus;
    use std::time::{Duration, Instant};

    assert!(BridgeStatus::Verified.rank() > BridgeStatus::Sorted.rank());
    assert!(BridgeStatus::Sorted.rank() > BridgeStatus::Manual.rank());
    assert!(BridgeStatus::Manual.rank() > BridgeStatus::Mismatch.rank());
    assert!(BridgeStatus::Mismatch.rank() > BridgeStatus::Unsupported.rank());
    assert!(BridgeStatus::Unsupported.rank() > BridgeStatus::Waiting.rank());

    let t0 = Instant::now();
    let mut retry = ConnectRetryState::default();
    assert!(!retry.is_exhausted());
    assert!(!retry.should_wait(t0));

    assert!(!retry.record_failure(t0));
    assert!(!retry.is_exhausted());
    assert!(retry.should_wait(t0 + Duration::from_millis(500)));
    assert!(!retry.should_wait(t0 + Duration::from_millis(1600)));

    assert!(!retry.record_failure(t0));
    assert!(retry.should_wait(t0 + Duration::from_millis(2500)));
    assert!(!retry.should_wait(t0 + Duration::from_millis(3100)));

    assert!(retry.record_failure(t0));
    assert!(retry.is_exhausted());
    assert!(retry.should_wait(t0 + Duration::from_secs(30)));
    assert!(!retry.should_wait(t0 + Duration::from_secs(61)));

    retry.reset();
    assert!(!retry.is_exhausted());
    assert!(!retry.should_wait(t0));
    assert_eq!(retry.attempts, 0);
}

#[test]
fn remote_control_force_wakeup_no_loss() {
    use crate::core::remote::WorkerControl;
    use std::time::{Duration, Instant};

    let ctrl = WorkerControl::new();
    let (mut seen_wake, mut seen_force) = ctrl.snapshot_seqs();

    ctrl.signal_force();
    let t0 = Instant::now();
    assert!(!ctrl.wait_timeout(Duration::from_secs(5), &mut seen_wake, &mut seen_force));
    assert!(t0.elapsed() < Duration::from_millis(250));
    assert_eq!(seen_force, 1);

    ctrl.signal_wake();
    let t1 = Instant::now();
    assert!(!ctrl.wait_timeout(Duration::from_secs(5), &mut seen_wake, &mut seen_force));
    assert!(t1.elapsed() < Duration::from_millis(250));
    assert_eq!(seen_wake, 1);

    ctrl.signal_stop();
    let t2 = Instant::now();
    assert!(ctrl.wait_timeout(Duration::from_secs(5), &mut seen_wake, &mut seen_force));
    assert!(t2.elapsed() < Duration::from_millis(250));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_singleton_lock_and_single_instance_guard() {
    use crate::platform::macos::lifecycle::{SingleInstanceLock, singleton_lock_held_at};
    use std::os::unix::fs::symlink;

    let dir = temp_dir("locks");
    let singleton = dir.join("SingletonLock");
    assert!(!singleton_lock_held_at(&singleton));

    symlink(format!("local-{}", std::process::id()), &singleton).unwrap();
    assert!(singleton_lock_held_at(&singleton));
    let _ = fs::remove_file(&singleton);

    symlink("local-99999999", &singleton).unwrap();
    assert!(!singleton_lock_held_at(&singleton));

    let app_lock = dir.join("app.lock");
    let first = SingleInstanceLock::try_acquire(&app_lock).unwrap();
    assert!(first.is_some());
    let second = SingleInstanceLock::try_acquire(&app_lock).unwrap();
    assert!(second.is_none());
    drop(first);
    let third = SingleInstanceLock::try_acquire(&app_lock).unwrap();
    assert!(third.is_some());
    drop(third);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parse_port_file_validation() {
    use crate::core::bridge::parse_port_file_content;

    assert_eq!(
        parse_port_file_content("49664\n/devtools/browser/abc-123\n"),
        Some((49664, "/devtools/browser/abc-123".to_string()))
    );
    assert_eq!(
        parse_port_file_content("12345\r\n/devtools/browser/xyz"),
        Some((12345, "/devtools/browser/xyz".to_string()))
    );
    assert_eq!(parse_port_file_content("0\n/devtools/browser/abc"), None);
    assert_eq!(parse_port_file_content("49664\n/not-browser/abc"), None);
    assert_eq!(parse_port_file_content("49664\n"), None);
    assert_eq!(
        parse_port_file_content("49664\n/devtools/browser/a b"),
        None
    );
}

#[test]
fn ws_loopback_framing_ping_fragmented_and_close() {
    use crate::core::ws;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    fn read_client_frame(stream: &mut impl Read) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).unwrap();
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len_code = hdr[1] & 0x7F;
        let len = if len_code < 126 {
            len_code as usize
        } else if len_code == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).unwrap();
            u16::from_be_bytes(ext) as usize
        } else {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).unwrap();
            u64::from_be_bytes(ext) as usize
        };
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).unwrap();
        }
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).unwrap();
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        (opcode, payload)
    }

    fn write_server_frame(stream: &mut impl Write, fin: bool, opcode: u8, payload: &[u8]) {
        let first = if fin { 0x80 | opcode } else { opcode };
        stream.write_all(&[first]).unwrap();
        let len = payload.len();
        if len < 126 {
            stream.write_all(&[len as u8]).unwrap();
        } else if len <= u16::MAX as usize {
            stream.write_all(&[126]).unwrap();
            stream.write_all(&(len as u16).to_be_bytes()).unwrap();
        } else {
            stream.write_all(&[127]).unwrap();
            stream.write_all(&(len as u64).to_be_bytes()).unwrap();
        }
        stream.write_all(payload).unwrap();
        stream.flush().unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0);
            if line == "\r\n" {
                break;
            }
        }
        let mut raw = reader.into_inner();
        raw.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Accept: dummy\r\n\r\n",
        )
        .unwrap();
        raw.flush().unwrap();

        let (op, data) = read_client_frame(&mut raw);
        assert_eq!(op, 0x1);
        assert_eq!(data, b"hello");

        write_server_frame(&mut raw, true, 0x9, b"pi");
        let (pong_op, pong_data) = read_client_frame(&mut raw);
        assert_eq!(pong_op, 0xA);
        assert_eq!(pong_data, b"pi");

        write_server_frame(&mut raw, false, 0x1, b"foo");
        write_server_frame(&mut raw, true, 0x0, b"bar");

        let large = vec![b'x'; 70_000];
        write_server_frame(&mut raw, true, 0x1, &large);

        write_server_frame(&mut raw, true, 0x8, &[]);
    });

    let (writer, mut reader) =
        ws::connect_loopback(port, "/devtools/browser/test", Duration::from_secs(3)).unwrap();
    let writer = Arc::new(Mutex::new(writer));
    writer.lock().unwrap().send_text(b"hello").unwrap();

    assert_eq!(
        reader.read_message(&writer).unwrap().as_deref(),
        Some(b"foobar".as_slice())
    );
    let large_msg = reader.read_message(&writer).unwrap().unwrap();
    assert_eq!(large_msg.len(), 70_000);
    assert!(large_msg.iter().all(|&b| b == b'x'));
    assert_eq!(reader.read_message(&writer).unwrap(), None);

    writer.lock().unwrap().close();
    server.join().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn macos_header_action_resolution() {
    use crate::platform::macos::lifecycle::{InstallerState, SparkleState};
    use crate::platform::macos::ui::{HeaderAction, resolve_header_action};

    let inactive = SparkleState {
        installed: Some(100),
        staged: None,
        installer: InstallerState::Inactive,
    };
    let update_ready = SparkleState {
        installed: Some(100),
        staged: Some(101),
        installer: InstallerState::Active,
    };
    let installing_active = SparkleState {
        installed: Some(100),
        staged: None,
        installer: InstallerState::Active,
    };
    let installing_prep = SparkleState {
        installed: Some(100),
        staged: Some(101),
        installer: InstallerState::Preparing,
    };

    assert_eq!(
        resolve_header_action(false, Some(inactive), false),
        HeaderAction::Launch
    );
    assert_eq!(
        resolve_header_action(false, Some(update_ready), true),
        HeaderAction::Launch
    );
    assert_eq!(
        resolve_header_action(true, None, false),
        HeaderAction::Restart
    );
    assert_eq!(
        resolve_header_action(true, Some(inactive), false),
        HeaderAction::Restart
    );
    assert_eq!(
        resolve_header_action(true, Some(inactive), true),
        HeaderAction::ForceRestart
    );
    assert_eq!(
        resolve_header_action(true, Some(update_ready), false),
        HeaderAction::Update
    );
    assert_eq!(
        resolve_header_action(true, Some(update_ready), true),
        HeaderAction::Update
    );
    assert_eq!(
        resolve_header_action(true, Some(installing_active), false),
        HeaderAction::Updating
    );
    assert_eq!(
        resolve_header_action(true, Some(installing_active), true),
        HeaderAction::Updating
    );
    assert_eq!(
        resolve_header_action(true, Some(installing_prep), true),
        HeaderAction::Updating
    );
    assert!(!HeaderAction::Updating.spec().2);
}

#[test]
fn cdp_abort_unblocks_pending_send_immediately() {
    use crate::core::bridge::CdpClient;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0);
            if line == "\r\n" {
                break;
            }
        }
        let mut raw = reader.into_inner();
        raw.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Accept: dummy\r\n\r\n",
        )
        .unwrap();
        raw.flush().unwrap();
        // Hold the socket open without replying until the test finishes.
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let client = CdpClient::connect_simple(port, "/devtools/browser/hang").unwrap();
    let abort = client.abort_handle();
    let aborter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        abort.abort();
    });

    let start = Instant::now();
    let res = client.send("Target.getTargets", json!({}), None);
    let elapsed = start.elapsed();

    assert!(res.is_err());
    assert!(
        elapsed < Duration::from_secs(1),
        "expected abort to unblock send immediately, took {elapsed:?}"
    );

    aborter.join().unwrap();
    client.shutdown();
    let _ = done_tx.send(());
    server.join().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn ui_has_no_scrutinee_refcell_borrows() {
    let source = include_str!("platform/macos/ui.rs");
    for (lineno, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        let is_scrutinee = trimmed.starts_with("if let ")
            || trimmed.starts_with("while let ")
            || trimmed.starts_with("&& let ")
            || trimmed.starts_with("match ")
            || trimmed.contains(" if let ")
            || trimmed.contains(" match ");
        let has_borrow = trimmed.contains(".borrow(") || trimmed.contains(".borrow_mut(");
        assert!(
            !(is_scrutinee && has_borrow),
            "src/platform/macos/ui.rs:{}: RefCell borrow inside scrutinee stays alive across the body and panics on synchronous AppKit delegate callbacks; extract the value into a `let` binding before the branch:\n  {}",
            lineno + 1,
            trimmed,
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_cancel_tracking_pattern_allows_reentrant_borrow_mut() {
    use std::cell::RefCell;

    struct FakeState {
        menu: Option<u8>,
        menu_open: bool,
    }
    let state = RefCell::new(FakeState {
        menu: Some(1),
        menu_open: true,
    });
    let menu = state.borrow().menu;
    if let Some(_menu) = menu {
        // Simulates NSMenuDelegate::menuDidClose: firing synchronously.
        state.borrow_mut().menu_open = false;
    }
    assert!(!state.borrow().menu_open);
}

#[test]
fn self_update_version_comparison_and_daily_interval() {
    use crate::core::self_update::{
        AUTO_CHECK_INTERVAL_SECS, is_newer_version, parse_version, should_auto_check,
    };

    assert_eq!(parse_version("v26.1230.3"), Some(vec![26, 1230, 3]));
    assert_eq!(parse_version("26.1230.3"), Some(vec![26, 1230, 3]));
    assert_eq!(parse_version("v1.0.0-beta.1"), None);
    assert_eq!(parse_version(""), None);

    assert!(is_newer_version("26.1229.1", "26.1230.1"));
    assert!(is_newer_version("26.1230.2", "v26.1230.10"));
    assert!(!is_newer_version("26.1230.3", "26.1230.3"));
    assert!(!is_newer_version("26.1230.3", "26.1230.2"));
    assert!(!is_newer_version("26.1230.3", "26.1230.4-rc1"));

    assert!(should_auto_check(0, 1000));
    assert!(!should_auto_check(1000, 1000 + AUTO_CHECK_INTERVAL_SECS - 1));
    assert!(should_auto_check(1000, 1000 + AUTO_CHECK_INTERVAL_SECS));
}

#[test]
fn self_update_release_json_parsing_and_security_checks() {
    use crate::core::self_update::{UpdateCheckOutcome, parse_latest_release};

    let sample = r###"{
        "tag_name": "v26.1231.1",
        "html_url": "https://github.com/nowanti/codex-project-sort/releases/tag/v26.1231.1",
        "draft": false,
        "prerelease": false,
        "body": "## 更新说明\n- **新增** 自动检查更新\nSHA-256: abc\nFull Changelog: https://example.com",
        "assets": [
            {
                "name": "codex-project-sort-v26.1231.1-macos-arm64.zip",
                "browser_download_url": "https://github.com/nowanti/codex-project-sort/releases/download/v26.1231.1/codex-project-sort-v26.1231.1-macos-arm64.zip",
                "digest": "sha256:BE0F3EA726FE7EB3F05A5F6B1D86BA72BE0BEB0116BD4754367A746A5A7808A7",
                "size": 3000000
            }
        ]
    }"###;

    match parse_latest_release(sample, "26.1230.3", "aarch64").unwrap() {
        UpdateCheckOutcome::Available(rel) => {
            assert_eq!(rel.version, "26.1231.1");
            assert_eq!(
                rel.sha256.as_deref(),
                Some("be0f3ea726fe7eb3f05a5f6b1d86ba72be0beb0116bd4754367a746a5a7808a7")
            );
            assert!(rel.notes.contains("新增 自动检查更新"));
            assert!(!rel.notes.contains("SHA-256"));
            assert!(!rel.notes.contains("Full Changelog"));
        }
        other => panic!("expected Available, got {other:?}"),
    }

    assert_eq!(
        parse_latest_release(sample, "26.1231.1", "aarch64").unwrap(),
        UpdateCheckOutcome::UpToDate {
            current: "26.1231.1".into(),
            latest: "26.1231.1".into(),
        }
    );

    let untrusted = sample.replace(
        "https://github.com/nowanti/codex-project-sort/releases/download/",
        "https://evil.example.com/download/",
    );
    assert!(parse_latest_release(&untrusted, "26.1230.3", "aarch64").is_err());

    let prerelease = sample.replace("\"prerelease\": false", "\"prerelease\": true");
    assert!(parse_latest_release(&prerelease, "26.1230.3", "aarch64").is_err());
}

#[test]
fn self_update_scutil_proxy_parsing() {
    use crate::core::self_update::parse_scutil_proxy;

    let mac_proxy = r#"<dictionary> {
      HTTPEnable : 1
      HTTPPort : 7890
      HTTPProxy : 127.0.0.1
      HTTPSEnable : 1
      HTTPSPort : 7890
      HTTPSProxy : 127.0.0.1
      SOCKSEnable : 1
      SOCKSPort : 7890
      SOCKSProxy : 127.0.0.1
    }"#;
    assert_eq!(
        parse_scutil_proxy(mac_proxy).as_deref(),
        Some("http://127.0.0.1:7890")
    );

    let socks_only = r#"<dictionary> {
      HTTPEnable : 0
      HTTPSEnable : 0
      SOCKSEnable : 1
      SOCKSPort : 1080
      SOCKSProxy : 127.0.0.1
    }"#;
    assert_eq!(
        parse_scutil_proxy(socks_only).as_deref(),
        Some("socks5h://127.0.0.1:1080")
    );

    assert_eq!(parse_scutil_proxy("<dictionary> {\n  HTTPEnable : 0\n}"), None);
}

#[test]
fn sidebar_js_has_singleton_guard_and_no_microtask_loop() {
    let js = crate::core::bridge::SIDEBAR_JS;
    assert!(
        js.contains("__codexProjectSortActive"),
        "assets/sidebar.js must maintain a page-level singleton (__codexProjectSortActive) and dispose any previous instance before subscribing, otherwise orphaned instances ping-pong on unified-sidebar-project-order-v1"
    );
    assert!(
        js.contains("setTimeout"),
        "assets/sidebar.js must coalesce reactive refreshes via setTimeout macrotask so Chromium's event loop cannot be starved"
    );
    assert!(
        !js.contains("queueMicrotask"),
        "assets/sidebar.js must NOT use queueMicrotask inside signal subscriptions; duplicate or competing writers spin V8's microtask queue at 100% CPU and freeze ChatGPT"
    );
}
