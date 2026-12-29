use crate::core::model::BUNDLE_ID;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub fn default_plist_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(format!("Library/LaunchAgents/{BUNDLE_ID}.plist")))
}

pub fn current_exec_path() -> io::Result<PathBuf> {
    std::env::current_exe()
}

pub fn is_enabled_at(plist_path: &Path, expected_exec: &Path) -> bool {
    let Ok(val) = plist::Value::from_file(plist_path) else {
        return false;
    };
    let Some(dict) = val.as_dictionary() else {
        return false;
    };
    let run_at_load = dict
        .get("RunAtLoad")
        .and_then(plist::Value::as_boolean)
        .unwrap_or(false);
    if !run_at_load {
        return false;
    }
    let Some(args) = dict.get("ProgramArguments").and_then(plist::Value::as_array) else {
        return false;
    };
    let Some(first) = args.first().and_then(plist::Value::as_string) else {
        return false;
    };
    Path::new(first) == expected_exec
}

pub fn set_enabled_at(plist_path: &Path, exec_path: &Path, enabled: bool) -> io::Result<()> {
    if !enabled {
        match fs::remove_file(plist_path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut dict = plist::Dictionary::new();
    dict.insert("Label".to_string(), plist::Value::String(BUNDLE_ID.to_string()));
    dict.insert(
        "ProgramArguments".to_string(),
        plist::Value::Array(vec![plist::Value::String(
            exec_path.to_string_lossy().into_owned(),
        )]),
    );
    dict.insert("RunAtLoad".to_string(), plist::Value::Boolean(true));
    let file_name = plist_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "launch-agent.plist".to_string());
    let tmp_path = plist_path.with_file_name(format!("{file_name}.tmp.{}", std::process::id()));
    let write_res = plist::Value::Dictionary(dict)
        .to_file_xml(&tmp_path)
        .map_err(|e| io::Error::other(format!("write launch agent failed: {e}")));
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Ok(file) = fs::OpenOptions::new().read(true).open(&tmp_path) {
        let _ = file.sync_all();
    }
    if let Err(err) = fs::rename(&tmp_path, plist_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn is_enabled() -> bool {
    let (Some(plist_path), Ok(exec_path)) = (default_plist_path(), current_exec_path()) else {
        return false;
    };
    is_enabled_at(&plist_path, &exec_path)
}

pub fn set_enabled(enabled: bool) -> io::Result<()> {
    let plist_path = default_plist_path()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME unavailable"))?;
    let exec_path = current_exec_path()?;
    set_enabled_at(&plist_path, &exec_path, enabled)
}
