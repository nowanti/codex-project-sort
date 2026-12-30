use crate::core::bridge::{CdpClient, ProjectBridge, read_port_file};
use crate::core::countdown::DesktopPhase;
use crate::core::model::{BridgeStatus, default_codex_home};
use crate::core::watcher::collect_once;
use crate::platform::macos::launcher::{
    find_isolated_chatgpt_pid, kill_isolated_chatgpt, launch_chatgpt, process_ppid,
};
use crate::platform::macos::lifecycle::{desktop_phase, process_start};
use serde_json::json;
use std::fs;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub fn run_desktop_self_test() -> Result<(), String> {
    let fake_sock = "/tmp/na-rust-sort-test-agent.sock";
    unsafe {
        std::env::set_var("SSH_AUTH_SOCK", fake_sock);
    }
    let dir = std::env::temp_dir().join(format!("na-rust-sort-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("home")).map_err(|e| format!("create tmp dir: {e}"))?;

    let cleanup = || {
        kill_isolated_chatgpt(&dir);
        let _ = fs::remove_dir_all(&dir);
    };

    if let Err(e) = launch_chatgpt(Some(&dir)) {
        cleanup();
        return Err(format!("launch chatgpt: {e}"));
    }

    let port_file = dir.join("profile/DevToolsActivePort");
    let launch_deadline = Instant::now() + Duration::from_secs(30);
    let (pid, port, ws_path) = loop {
        if let Some(p) = find_isolated_chatgpt_pid(&dir)
            && let Some((port, ws_path)) = read_port_file(&port_file)
        {
            break (p, port, ws_path);
        }
        if Instant::now() >= launch_deadline {
            cleanup();
            return Err("timed out waiting for isolated ChatGPT pid & DevToolsActivePort".into());
        }
        thread::sleep(Duration::from_millis(300));
    };

    // 1. Verify LaunchServices ownership (ppid == 1, no TCC inheritance from this app).
    let ppid = process_ppid(pid);
    if ppid != Some(1) {
        cleanup();
        return Err(format!("expected LaunchServices ppid=1, got {ppid:?}"));
    }
    println!("launchservices verified: ppid=1");

    let since = process_start(pid).unwrap_or(0);
    let session = crate::core::countdown::DesktopSession { pid, since };

    // Wait up to 90s for ChatGPT isolated instance to mount routes.
    let deadline = Instant::now() + Duration::from_secs(90);
    while desktop_phase(session) != DesktopPhase::Ready {
        if Instant::now() >= deadline {
            cleanup();
            return Err("timed out waiting for isolated ChatGPT to become ready".to_string());
        }
        thread::sleep(Duration::from_secs(1));
    }

    // 2. Verify environment forwarding (SSH_AUTH_SOCK preserved).
    let ps_out = Command::new("/bin/ps")
        .args(["eww", "-p", &pid.to_string(), "-o", "command="])
        .output()
        .map_err(|e| format!("ps failed: {e}"))?;
    let ps_env = String::from_utf8_lossy(&ps_out.stdout);
    if !ps_env.contains(&format!("SSH_AUTH_SOCK={fake_sock}")) {
        cleanup();
        return Err("ChatGPT child process did NOT inherit SSH_AUTH_SOCK".to_string());
    }
    println!("env inheritance verified: SSH_AUTH_SOCK preserved");

    // 3. Collect real local + remote hosts snapshot via Rust watcher.
    let snap =
        collect_once(&default_codex_home(), since, 12).map_err(|e| format!("collect_once: {e}"))?;
    let prompt_ids: Vec<String> = (0..snap.prompt.len())
        .map(|i| format!("project-{i}"))
        .collect();
    let map: std::collections::HashMap<&String, &String> =
        snap.prompt.iter().zip(prompt_ids.iter()).collect();
    let response_ids: Vec<String> = snap
        .response
        .iter()
        .filter_map(|id| map.get(id).copied().cloned())
        .collect();

    // 4. Attach via pure-Rust loopback WebSocket CDP client and inject sidebar fixture.
    let client = match CdpClient::connect_simple(port, &ws_path) {
        Ok(c) => c,
        Err(e) => {
            cleanup();
            return Err(format!("connect cdp ws: {e}"));
        }
    };
    let windows = match client.windows() {
        Ok(w) => w,
        Err(e) => {
            client.shutdown();
            cleanup();
            return Err(format!("cdp windows: {e}"));
        }
    };
    let target_id = windows
        .iter()
        .find(|(_, u)| u.ends_with("/index.html") || u.contains("/index.html?"))
        .or_else(|| windows.first())
        .map(|(t, _)| t.clone())
        .ok_or_else(|| "no app://-/ window found".to_string())?;
    let sid = client.attach(&target_id)?;

    let reversed: Vec<String> = prompt_ids
        .iter()
        .rev()
        .map(|k| format!("codex:project:{k}"))
        .collect();
    let rev_json = serde_json::to_string(&reversed).unwrap();
    let fixture_fn = format!(
        r#"function(){{
          for(const o of this){{
            if(Object.getOwnPropertyDescriptor(o,"key")?.value==="unified-sidebar-"+"project-order-v1" && Object.getOwnPropertyDescriptor(o,"value$")?.value?.set){{
              const sig=o.value$;
              const update=()=>{{
                document.querySelectorAll('[data-na-test]').forEach(x=>x.remove());
                for(const k of sig.get()||[]){{
                  const e=document.createElement('div');
                  e.dataset.naTest='yes';
                  e.dataset.appActionSidebarProjectId=k.slice(14);
                  e.hidden=true;
                  document.body.append(e);
                }}
              }};
              sig.subscribe(update);
              sig.set({rev_json});
              return true;
            }}
          }}
          return false;
        }}"#
    );
    let proto = client.send(
        "Runtime.evaluate",
        json!({ "expression": "Object.prototype", "objectGroup": "fixture" }),
        Some(&sid),
    )?;
    let proto_id = proto["result"]["objectId"]
        .as_str()
        .ok_or("missing proto id")?;
    let objs = client.send(
        "Runtime.queryObjects",
        json!({ "prototypeObjectId": proto_id, "objectGroup": "fixture" }),
        Some(&sid),
    )?;
    let objs_id = objs["objects"]["objectId"]
        .as_str()
        .ok_or("missing objects id")?;
    let injected = client.send(
        "Runtime.callFunctionOn",
        json!({
            "objectId": objs_id,
            "functionDeclaration": fixture_fn,
            "returnByValue": true
        }),
        Some(&sid),
    )?;
    let _ = client.send(
        "Runtime.releaseObjectGroup",
        json!({ "objectGroup": "fixture" }),
        Some(&sid),
    );
    if injected["result"]["value"].as_bool() != Some(true) {
        client.shutdown();
        cleanup();
        return Err("failed to inject sidebar fixture".to_string());
    }

    let read_dom = |c: &CdpClient| -> Result<Vec<String>, String> {
        let v = c.evaluate(
            &sid,
            r#"Array.from(document.querySelectorAll('[data-na-test]'), n => n.dataset.appActionSidebarProjectId)"#,
        )?;
        Ok(serde_json::from_value(v).unwrap_or_default())
    };
    let saved = read_dom(&client)?;
    let mut bridge = ProjectBridge::new(client);

    for (label, ids) in [
        ("response", &response_ids),
        ("prompt", &prompt_ids),
        ("response", &response_ids),
    ] {
        let st = bridge.tick(ids);
        if st != BridgeStatus::Verified {
            bridge.close();
            cleanup();
            return Err(format!("expected Verified for {label}, got {st:?}"));
        }
        let actual = bridge
            .client()
            .evaluate(
                &sid,
                r#"Array.from(document.querySelectorAll('[data-na-test]'), n => n.dataset.appActionSidebarProjectId)"#,
            )
            .ok()
            .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
            .unwrap_or_default();
        if actual != *ids {
            bridge.close();
            cleanup();
            return Err(format!("DOM mismatch for {label}"));
        }
        println!("display order matched {label} {}", ids.len());
    }

    // Double-mount regression check: mount a second sidebar.js instance while
    // the first is still alive and holding response_ids, apply prompt_ids on
    // the second, verify JS main thread stays responsive (no microtask freeze),
    // verify DOM matches prompt_ids, then dispose the second instance and check
    // that the original order is restored.
    let second_oid = bridge
        .client()
        .connect_view(&sid)
        .map_err(|e| format!("second connect_view: {e}"))?
        .ok_or_else(|| "second connect_view returned None".to_string())?;
    bridge
        .client()
        .invoke_view(&sid, &second_oid, "apply", Some(json!(prompt_ids)))
        .map_err(|e| format!("second apply: {e}"))?;
    thread::sleep(Duration::from_millis(300));
    let alive_check = bridge
        .client()
        .evaluate(&sid, "1 + 1")
        .map_err(|e| format!("responsiveness check after double-mount: {e}"))?;
    if alive_check.as_i64() != Some(2) {
        bridge.close();
        cleanup();
        return Err(format!(
            "renderer failed responsiveness check after double-mount: {alive_check:?}"
        ));
    }
    let second_dom: Vec<String> = bridge
        .client()
        .evaluate(
            &sid,
            r#"Array.from(document.querySelectorAll('[data-na-test]'), n => n.dataset.appActionSidebarProjectId)"#,
        )
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    if second_dom != prompt_ids {
        bridge.close();
        cleanup();
        return Err("DOM mismatch after double-mount apply".to_string());
    }
    let _ = bridge
        .client()
        .invoke_view(&sid, &second_oid, "dispose", None);
    let restored_after_double: Vec<String> = bridge
        .client()
        .evaluate(
            &sid,
            r#"Array.from(document.querySelectorAll('[data-na-test]'), n => n.dataset.appActionSidebarProjectId)"#,
        )
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    if restored_after_double != saved {
        bridge.close();
        cleanup();
        return Err(format!(
            "expected restored order {saved:?} after double-mount dispose, got {restored_after_double:?}"
        ));
    }
    println!("double-mount verified: old instance disposed, renderer responsive, order restored");

    // Verify dispose_views is safe/idempotent after double-mount and restores/keeps original order.
    bridge.dispose_views();
    let check_sid = bridge.client().attach(&target_id)?;
    let restored: Vec<String> = bridge
        .client()
        .evaluate(
            &check_sid,
            r#"Array.from(document.querySelectorAll('[data-na-test]'), n => n.dataset.appActionSidebarProjectId)"#,
        )
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    bridge.client().detach(&check_sid);
    bridge.close();
    if restored != saved {
        cleanup();
        return Err(format!("expected restored order {saved:?}, got {restored:?}"));
    }
    println!("restored");

    // 5. Verify ChatGPT stays alive after disconnecting (zero pipe keeper needed).
    thread::sleep(Duration::from_millis(2500));
    if process_start(pid).is_none() {
        cleanup();
        return Err("ChatGPT exited after WebSocket disconnect".to_string());
    }
    println!("stay-alive verified: ChatGPT stayed alive without pipe keeper");

    // 6. Verify seamless re-attach to the same DevToolsActivePort.
    let reattached = match CdpClient::connect_simple(port, &ws_path) {
        Ok(c) => c,
        Err(e) => {
            cleanup();
            return Err(format!("re-attach failed: {e}"));
        }
    };
    let re_windows = reattached.windows().unwrap_or_default();
    reattached.shutdown();
    if re_windows.is_empty() {
        cleanup();
        return Err("re-attach succeeded but found no app://-/ window".to_string());
    }
    println!("re-attach verified: {} window(s)", re_windows.len());

    cleanup();
    Ok(())
}
