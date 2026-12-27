use crate::core::bridge::{CdpClient, ProjectBridge};
use crate::core::countdown::DesktopPhase;
use crate::core::model::{BridgeStatus, default_codex_home};
use crate::core::watcher::collect_once;
use crate::platform::macos::lifecycle::desktop_phase;
use crate::platform::macos::pipe_process::{spawn_chatgpt, spawn_pipe_keeper};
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

    let cleanup = |mut child: std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_dir_all(&dir);
    };

    let proc = spawn_chatgpt(Some(&dir)).map_err(|e| {
        let _ = fs::remove_dir_all(&dir);
        format!("spawn chatgpt: {e}")
    })?;
    let pid = proc.pid;
    let since = crate::platform::macos::lifecycle::process_start(pid).unwrap_or(0);
    let session = crate::core::countdown::DesktopSession { pid, since };

    // Wait up to 90s for ChatGPT isolated instance to mount routes.
    let deadline = Instant::now() + Duration::from_secs(90);
    while desktop_phase(session) != DesktopPhase::Ready {
        if Instant::now() >= deadline {
            cleanup(proc.child);
            return Err("timed out waiting for isolated ChatGPT to become ready".to_string());
        }
        thread::sleep(Duration::from_secs(1));
    }

    // 1. Verify full environment inheritance (SSH_AUTH_SOCK preserved).
    let ps_out = Command::new("/bin/ps")
        .args(["eww", "-p", &pid.to_string(), "-o", "command="])
        .output()
        .map_err(|e| format!("ps failed: {e}"))?;
    let ps_env = String::from_utf8_lossy(&ps_out.stdout);
    if !ps_env.contains(&format!("SSH_AUTH_SOCK={fake_sock}")) {
        cleanup(proc.child);
        return Err("ChatGPT child process did NOT inherit SSH_AUTH_SOCK".to_string());
    }
    println!("env inheritance verified: SSH_AUTH_SOCK preserved");

    // 2. Collect real local + remote hosts snapshot via Rust watcher.
    let snap = collect_once(&default_codex_home(), since, 12).map_err(|e| format!("collect_once: {e}"))?;
    let prompt_ids: Vec<String> = (0..snap.prompt.len()).map(|i| format!("project-{i}")).collect();
    let map: std::collections::HashMap<&String, &String> =
        snap.prompt.iter().zip(prompt_ids.iter()).collect();
    let response_ids: Vec<String> = snap
        .response
        .iter()
        .filter_map(|id| map.get(id).copied().cloned())
        .collect();

    // Clone debugging pipe before handing originals to CdpClient so we can test keepalive handoff.
    let keep_write = proc
        .write_pipe
        .try_clone()
        .map_err(|e| format!("clone write_pipe: {e}"))?;
    let keep_read = proc
        .read_pipe
        .try_clone()
        .map_err(|e| format!("clone read_pipe: {e}"))?;

    // 3. Attach via pure-Rust CDP client and inject sidebar fixture.
    let client = CdpClient::new(proc.write_pipe, proc.read_pipe);
    let windows = match client.windows() {
        Ok(w) => w,
        Err(e) => {
            client.shutdown();
            cleanup(proc.child);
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
        cleanup(proc.child);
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
            cleanup(proc.child);
            return Err(format!("expected Verified for {label}, got {st:?}"));
        }
        // Read DOM through same CDP session before closing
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
            cleanup(proc.child);
            return Err(format!("DOM mismatch for {label}"));
        }
        println!("display order matched {label} {}", ids.len());
    }

    // Verify dispose restores original order before shutting down CDP.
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
    let mut keeper = spawn_pipe_keeper(pid, keep_write, keep_read)
        .map_err(|e| format!("spawn_pipe_keeper: {e}"))?;
    bridge.close();
    if restored != saved {
        let _ = keeper.kill();
        let _ = keeper.wait();
        cleanup(proc.child);
        return Err(format!("expected restored order {saved:?}, got {restored:?}"));
    }
    println!("restored");

    // 4. Verify ChatGPT stays alive after main process closes all its own pipe FDs.
    thread::sleep(Duration::from_millis(2500));
    if crate::platform::macos::lifecycle::process_start(pid).is_none() {
        let _ = keeper.kill();
        let _ = keeper.wait();
        let _ = fs::remove_dir_all(&dir);
        return Err("ChatGPT exited after pipe keeper handoff".to_string());
    }
    if keeper.try_wait().map_err(|e| format!("keeper try_wait: {e}"))?.is_some() {
        cleanup(proc.child);
        return Err("pipe keeper exited prematurely while ChatGPT is still running".to_string());
    }
    println!("keepalive verified: ChatGPT stayed alive with pipe keeper");

    // 5. Verify keeper exits cleanly on EOF once ChatGPT exits.
    cleanup(proc.child);
    let keeper_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if keeper.try_wait().map_err(|e| format!("keeper wait: {e}"))?.is_some() {
            println!("keeper auto-exited cleanly");
            break;
        }
        if Instant::now() >= keeper_deadline {
            let _ = keeper.kill();
            let _ = keeper.wait();
            return Err("pipe keeper did not exit after ChatGPT closed".to_string());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
