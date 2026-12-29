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
