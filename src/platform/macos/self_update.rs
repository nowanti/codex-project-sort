use crate::core::model::BUNDLE_ID;
use crate::core::self_update::{
    AppRelease, CURRENT_VERSION, LATEST_RELEASE_API, UpdateCheckOutcome, parse_latest_release,
    parse_scutil_proxy,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn has_proxy_env() -> bool {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
}

fn detect_system_proxy() -> Option<String> {
    if has_proxy_env() {
        return None;
    }
    let out = Command::new("/usr/sbin/scutil")
        .arg("--proxy")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_scutil_proxy(&String::from_utf8_lossy(&out.stdout))
}

fn curl_base_cmd() -> Command {
    let mut cmd = Command::new("/usr/bin/curl");
    cmd.args(["-H", &format!("User-Agent: codex-project-sort/{CURRENT_VERSION}")]);
    if let Some(proxy) = detect_system_proxy() {
        cmd.args(["--proxy", &proxy]);
    }
    cmd
}

fn concise_stderr(bytes: &[u8], fallback: &str) -> String {
    let raw = String::from_utf8_lossy(bytes);
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(fallback);
    line.chars().take(160).collect()
}

pub fn check_for_updates() -> Result<UpdateCheckOutcome, String> {
    let out = curl_base_cmd()
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "20",
            "-H",
            "Accept: application/vnd.github+json",
            LATEST_RELEASE_API,
        ])
        .output()
        .map_err(|e| format!("无法执行下载工具：{e}"))?;
    if !out.status.success() {
        return Err(concise_stderr(&out.stderr, "连接 GitHub 失败"));
    }
    let body = String::from_utf8_lossy(&out.stdout);
    parse_latest_release(&body, CURRENT_VERSION, std::env::consts::ARCH)
}

pub fn current_app_bundle() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let bundle = exe
        .ancestors()
        .nth(3)
        .ok_or_else(|| "当前不是从 .app 应用包启动，无法原地自动更新".to_string())?
        .to_path_buf();
    if bundle.extension().and_then(|e| e.to_str()) != Some("app")
        || !bundle.join("Contents/Info.plist").is_file()
    {
        return Err("当前不是从 .app 应用包启动，无法原地自动更新".to_string());
    }
    Ok(bundle)
}

pub struct StagedUpdate {
    pub stage_root: PathBuf,
    pub staged_app: PathBuf,
    pub target_app: PathBuf,
    pub version: String,
}

fn find_extracted_app(extract_dir: &Path) -> Result<PathBuf, String> {
    let preferred = extract_dir.join("Codex 项目排序.app");
    if preferred.is_dir() {
        return Ok(preferred);
    }
    let entries = fs::read_dir(extract_dir).map_err(|e| format!("读取解压目录失败：{e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.extension().and_then(|e| e.to_str()) == Some("app") {
            return Ok(path);
        }
    }
    Err("安装包中未找到应用程序".to_string())
}

fn verify_bundle_identity(app_path: &Path) -> Result<(), String> {
    let bin = app_path.join("Contents/MacOS/codex-project-sort");
    if !bin.is_file() {
        return Err("安装包缺少主程序".to_string());
    }
    let info_path = app_path.join("Contents/Info.plist");
    let val = plist::Value::from_file(&info_path).map_err(|e| format!("读取安装包信息失败：{e}"))?;
    let id = val
        .as_dictionary()
        .and_then(|d| d.get("CFBundleIdentifier"))
        .and_then(plist::Value::as_string);
    if id != Some(BUNDLE_ID) {
        return Err("安装包标识不匹配".to_string());
    }
    Ok(())
}

pub fn download_and_stage_update(release: &AppRelease) -> Result<StagedUpdate, String> {
    let target_app = current_app_bundle()?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let stage_root = std::env::temp_dir().join(format!(
        "codex-project-sort-update-{}-{now_ms}",
        std::process::id()
    ));
    let extract_dir = stage_root.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("创建临时目录失败：{e}"))?;

    let result = (|| {
        let zip_path = stage_root.join(&release.asset_name);
        let dl = curl_base_cmd()
            .args(["-fSL", "--connect-timeout", "15", "--max-time", "120", "-o"])
            .arg(&zip_path)
            .arg(&release.download_url)
            .output()
            .map_err(|e| format!("无法下载安装包：{e}"))?;
        if !dl.status.success() {
            return Err(format!(
                "下载安装包失败：{}",
                concise_stderr(&dl.stderr, "网络错误")
            ));
        }

        if let Some(expected) = &release.sha256 {
            let sum_out = Command::new("/usr/bin/shasum")
                .args(["-a", "256"])
                .arg(&zip_path)
                .output()
                .map_err(|e| format!("无法校验安装包：{e}"))?;
            if !sum_out.status.success() {
                return Err("校验安装包失败".to_string());
            }
            let actual = String::from_utf8_lossy(&sum_out.stdout)
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if actual != expected.to_ascii_lowercase() {
                return Err("安装包校验失败（SHA-256 不匹配）".to_string());
            }
        }

        let unzip = Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&zip_path)
            .arg(&extract_dir)
            .output()
            .map_err(|e| format!("无法解压安装包：{e}"))?;
        if !unzip.status.success() {
            return Err(format!(
                "解压安装包失败：{}",
                concise_stderr(&unzip.stderr, "压缩包损坏")
            ));
        }

        let staged_app = find_extracted_app(&extract_dir)?;
        verify_bundle_identity(&staged_app)?;

        let _ = Command::new("/usr/bin/xattr")
            .args(["-cr"])
            .arg(&staged_app)
            .status();
        let sign = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&staged_app)
            .output()
            .map_err(|e| format!("签名新版本失败：{e}"))?;
        if !sign.status.success() {
            return Err(format!(
                "签名新版本失败：{}",
                concise_stderr(&sign.stderr, "codesign error")
            ));
        }
        let verify = Command::new("/usr/bin/codesign")
            .arg("--verify")
            .arg(&staged_app)
            .output()
            .map_err(|e| format!("校验新版本签名失败：{e}"))?;
        if !verify.status.success() {
            return Err("新版本签名校验未通过".to_string());
        }

        Ok(StagedUpdate {
            stage_root: stage_root.clone(),
            staged_app,
            target_app,
            version: release.version.clone(),
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&stage_root);
    }
    result
}

pub fn spawn_apply_and_relaunch(staged: &StagedUpdate, current_pid: u32) -> Result<(), String> {
    let script = r#"
pid="$1"; target="$2"; staged="$3"; root="$4"
i=0
while [ "$i" -lt 60 ]; do
  if ! kill -0 "$pid" 2>/dev/null; then break; fi
  sleep 0.25
  i=$((i + 1))
done
parent="$(dirname "$target")"
base="$(basename "$target")"
new_app="$parent/.${base}.new.$$"
bak_app="$parent/.${base}.old.$$"
rm -rf "$new_app" "$bak_app"
if ! /usr/bin/ditto "$staged" "$new_app"; then
  rm -rf "$new_app" "$root"
  exit 1
fi
if [ -d "$target" ]; then
  if ! mv "$target" "$bak_app"; then
    rm -rf "$new_app" "$root"
    exit 1
  fi
fi
if ! mv "$new_app" "$target"; then
  [ -d "$bak_app" ] && mv "$bak_app" "$target"
  rm -rf "$new_app" "$root"
  exit 1
fi
rm -rf "$bak_app" "$root"
/usr/bin/xattr -cr "$target" 2>/dev/null || true
/usr/bin/codesign --force --sign - "$target" 2>/dev/null || true
/usr/bin/open -a "$target"
"#;

    Command::new("/bin/sh")
        .args(["-c", script, "--", &current_pid.to_string()])
        .arg(&staged.target_app)
        .arg(&staged.staged_app)
        .arg(&staged.stage_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动更新脚本失败：{e}"))?;
    Ok(())
}
