use serde_json::Value;
use std::collections::HashMap;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/nowanti/codex-project-sort/releases/latest";
pub const TRUSTED_DOWNLOAD_PREFIX: &str =
    "https://github.com/nowanti/codex-project-sort/releases/download/";
pub const AUTO_CHECK_INTERVAL_SECS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRelease {
    pub version: String,
    pub tag: String,
    pub html_url: String,
    pub notes: String,
    pub asset_name: String,
    pub download_url: String,
    pub sha256: Option<String>,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate { current: String, latest: String },
    Available(AppRelease),
}

pub fn parse_version(raw: &str) -> Option<Vec<u64>> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in stripped.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(seg.parse::<u64>().ok()?);
    }
    Some(parts)
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_version(current), parse_version(candidate)) else {
        return false;
    };
    let len = cur.len().max(cand.len());
    for i in 0..len {
        let a = *cur.get(i).unwrap_or(&0);
        let b = *cand.get(i).unwrap_or(&0);
        if b != a {
            return b > a;
        }
    }
    false
}

pub fn should_auto_check(last_check_epoch: i64, now_epoch: i64) -> bool {
    last_check_epoch <= 0 || now_epoch.saturating_sub(last_check_epoch) >= AUTO_CHECK_INTERVAL_SECS
}

pub fn summarize_release_notes(body: &str, max_lines: usize, max_chars: usize) -> String {
    let mut lines = Vec::new();
    for raw in body.lines() {
        let mut line = raw.trim();
        if line.is_empty() || line.starts_with("<!--") || line.starts_with("```") {
            continue;
        }
        if line.starts_with("### ")
            || line.starts_with("## ")
            || line.starts_with("# ")
        {
            if line.contains("校验") || line.contains("安装") || line.contains("Full Changelog") {
                continue;
            }
            line = line.trim_start_matches('#').trim();
        }
        if line.to_ascii_lowercase().contains("sha-256")
            || line.starts_with("Full Changelog:")
            || line.starts_with("**Full Changelog**:")
        {
            continue;
        }
        let cleaned = line.replace("**", "");
        let cleaned = cleaned.trim();
        if !cleaned.is_empty() {
            lines.push(cleaned.to_string());
        }
        if lines.len() >= max_lines {
            break;
        }
    }
    let joined = lines.join("\n");
    let chars: Vec<char> = joined.chars().collect();
    if chars.len() <= max_chars {
        joined
    } else {
        let mut out: String = chars.into_iter().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn parse_sha256_digest(raw: Option<&str>) -> Option<String> {
    let digest = raw?.trim();
    let hex = digest
        .strip_prefix("sha256:")
        .or_else(|| digest.strip_prefix("SHA256:"))?;
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

pub fn parse_latest_release(
    raw_json: &str,
    current_version: &str,
    target_arch: &str,
) -> Result<UpdateCheckOutcome, String> {
    let data: Value =
        serde_json::from_str(raw_json).map_err(|e| format!("解析版本信息失败：{e}"))?;
    if data.get("draft").and_then(Value::as_bool) == Some(true)
        || data.get("prerelease").and_then(Value::as_bool) == Some(true)
    {
        return Err("最新发行版不是正式版本".to_string());
    }
    let tag = data
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "版本信息缺少版本号".to_string())?;
    let latest = tag
        .strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag)
        .to_string();
    if parse_version(&latest).is_none() {
        return Err(format!("无法识别版本号：{tag}"));
    }
    if !is_newer_version(current_version, &latest) {
        return Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.to_string(),
            latest,
        });
    }

    let suffixes: Vec<String> = match target_arch {
        "aarch64" | "arm64" => vec!["-macos-arm64.zip".into(), "-macos-aarch64.zip".into()],
        other => vec![format!("-macos-{other}.zip").to_ascii_lowercase()],
    };
    let assets = data
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "新版本缺少可下载的安装包".to_string())?;
    let asset = assets
        .iter()
        .find(|a| {
            a.get("name").and_then(Value::as_str).is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                suffixes.iter().any(|s| lower.ends_with(s))
            })
        })
        .ok_or_else(|| format!("新版本 v{latest} 尚未提供 {target_arch} 安装包"))?;

    let asset_name = asset
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let download_url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !download_url.starts_with(TRUSTED_DOWNLOAD_PREFIX) {
        return Err("安装包下载地址不受信任".to_string());
    }
    let sha256 = parse_sha256_digest(asset.get("digest").and_then(Value::as_str));
    let size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
    let html_url = data
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let notes = data
        .get("body")
        .and_then(Value::as_str)
        .map(|b| summarize_release_notes(b, 6, 260))
        .unwrap_or_default();

    Ok(UpdateCheckOutcome::Available(AppRelease {
        version: latest,
        tag: tag.to_string(),
        html_url,
        notes,
        asset_name,
        download_url,
        sha256,
        size,
    }))
}

pub fn parse_scutil_proxy(output: &str) -> Option<String> {
    let mut map: HashMap<&str, &str> = HashMap::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if !key.is_empty() && !val.is_empty() {
            map.insert(key, val);
        }
    }

    let endpoint = |enable_key: &str, host_key: &str, port_key: &str, scheme: &str| {
        if map.get(enable_key).copied() != Some("1") {
            return None;
        }
        let host = map.get(host_key).copied().filter(|h| !h.is_empty())?;
        let port = map.get(port_key).copied()?.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        Some(format!("{scheme}://{host}:{port}"))
    };

    endpoint("HTTPSEnable", "HTTPSProxy", "HTTPSPort", "http")
        .or_else(|| endpoint("HTTPEnable", "HTTPProxy", "HTTPPort", "http"))
        .or_else(|| endpoint("SOCKSEnable", "SOCKSProxy", "SOCKSPort", "socks5h"))
}
