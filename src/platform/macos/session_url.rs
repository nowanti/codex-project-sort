use crate::core::model::{CHATGPT_APP_PATH, RecentSession};
use block2::RcBlock;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSError, NSString, NSURL};
use std::ptr::NonNull;

fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char);
            }
            b => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

pub fn build_session_url(session: &RecentSession) -> Option<String> {
    if session.id.is_empty() {
        return None;
    }
    if session.host == "local" {
        Some(format!("codex://threads/{}", session.id))
    } else {
        Some(format!(
            "codex://threads/{}?hostId={}",
            session.id,
            percent_encode_component(&session.host)
        ))
    }
}

pub fn open_url_in_chatgpt(url_str: &str, on_error: impl Fn() + Send + 'static) {
    let Some(target_url) = NSURL::URLWithString(&NSString::from_str(url_str)) else {
        on_error();
        return;
    };
    let app_url = NSURL::fileURLWithPath(&NSString::from_str(CHATGPT_APP_PATH));
    let urls = NSArray::from_retained_slice(&[target_url]);
    let config = NSWorkspaceOpenConfiguration::configuration();
    config.setActivates(true);
    let completion = RcBlock::new(
        move |_app: *mut NSRunningApplication, err: *mut NSError| {
            if !err.is_null() {
                on_error();
            }
        },
    );
    let workspace = NSWorkspace::sharedWorkspace();
    unsafe {
        let block_ptr: NonNull<_> = NonNull::from(&*completion);
        workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
            &urls,
            &app_url,
            &config,
            Some(block_ptr.as_ref()),
        );
    }
}
