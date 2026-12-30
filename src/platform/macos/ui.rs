use crate::core::bridge::{BridgeController, read_port_file};
use crate::core::countdown::{
    CountdownAction, DesktopPhase, DesktopSession, RestartCountdown, RestartRequest, UpdatePlan,
    permits_restart,
};
use crate::core::events::active_since;
use crate::core::log::log_line;
use crate::core::model::{
    APP_NAME, BridgeStatus, CHATGPT_BUNDLE_ID, RecentSession, SessionStatus, SortMode,
    WatcherSnapshot, default_codex_home,
};
use crate::core::self_update::{AppRelease, CURRENT_VERSION, UpdateCheckOutcome, should_auto_check};
use crate::core::watcher::WatcherHandle;
use crate::platform::macos::launcher::{
    default_port_file, launch_chatgpt, process_has_debug_port,
};
use crate::platform::macos::lifecycle::{
    InstallerState, PlanDecision, SingleInstanceLock, SparkleState, desktop_phase,
    is_codex_singleton_lock_held, plan_decide, process_start, screen_available,
};
use crate::platform::macos::login_item;
use crate::platform::macos::self_update::{
    check_for_updates, download_and_stage_update, spawn_apply_and_relaunch,
};
use crate::platform::macos::session_url::{build_session_url, open_url_in_chatgpt};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertSecondButtonReturn, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSAutoresizingMaskOptions, NSBackingStoreType, NSBezelStyle, NSButton,
    NSCellImagePosition, NSColor, NSControlSize, NSEvent, NSEventModifierFlags, NSFont, NSImage,
    NSImageSymbolConfiguration, NSLineBreakMode, NSMenu, NSMenuDelegate, NSMenuItem, NSPanel,
    NSRunningApplication, NSSquareStatusItemLength, NSStatusBar, NSStatusItem, NSTextAlignment,
    NSTextField, NSView, NSWindowCollectionBehavior, NSWindowStyleMask, NSWindowTitleVisibility,
    NSWorkspace, NSWorkspaceDidLaunchApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification, NSWorkspaceDidWakeNotification,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceSessionDidResignActiveNotification,
    NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSAttributedString, NSBundle, NSDictionary, NSDistributedNotificationCenter,
    NSMutableAttributedString, NSNotification, NSObject, NSObjectProtocol, NSRect, NSString,
    NSTimer, NSUserDefaults,
};
use std::cell::RefCell;
use std::ffi::c_void;
use std::fs;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const MAX_TITLE_CHARS: usize = 26;
const MAX_SESSION_ITEMS: usize = 10;
const GRACEFUL_RESTART_TIMEOUT: Duration = Duration::from_secs(5);
const FORCE_RESTART_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeaderAction {
    Launch,
    Restart,
    ForceRestart,
    Update,
    Updating,
}

impl HeaderAction {
    pub(crate) fn spec(self) -> (&'static str, &'static str, bool, &'static str) {
        match self {
            HeaderAction::Launch => ("启动", "play.fill", true, "启动 Codex 并排序"),
            HeaderAction::Restart => (
                "重启",
                "arrow.clockwise",
                true,
                "重启 Codex（卡死时 5 秒后自动强制结束；按住 Option 直接强制重启）",
            ),
            HeaderAction::ForceRestart => (
                "强制重启",
                "bolt.fill",
                true,
                "立即强制结束并重新启动 Codex",
            ),
            HeaderAction::Update => (
                "更新",
                "arrow.down.circle",
                true,
                "安装待生效更新并重启 Codex",
            ),
            HeaderAction::Updating => (
                "更新中",
                "arrow.down.circle",
                false,
                "Codex 正在安装更新，请稍候",
            ),
        }
    }
}

pub(crate) fn resolve_header_action(
    running: bool,
    install: Option<SparkleState>,
    option_held: bool,
) -> HeaderAction {
    if !running {
        return HeaderAction::Launch;
    }
    if install
        .and_then(SparkleState::plan)
        .is_some_and(UpdatePlan::is_update)
    {
        return HeaderAction::Update;
    }
    if install
        .is_some_and(|s| matches!(s.installer, InstallerState::Active | InstallerState::Preparing))
    {
        return HeaderAction::Updating;
    }
    if option_held {
        HeaderAction::ForceRestart
    } else {
        HeaderAction::Restart
    }
}

fn button_symbol(name: &str) -> Option<Retained<NSImage>> {
    let base = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        None,
    )?;
    let cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight(11.0, unsafe {
        objc2_app_kit::NSFontWeightMedium
    });
    let image = base.imageWithSymbolConfiguration(&cfg)?;
    image.setTemplate(true);
    Some(image)
}

fn is_target_alive(pid: i32, since: Option<i64>) -> bool {
    match since {
        Some(s) => process_start(pid) == Some(s),
        None => process_start(pid).is_some(),
    }
}

fn option_key_held() -> bool {
    NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Option)
}

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

fn run_on_main<F: FnOnce() + Send + 'static>(f: F) {
    unsafe extern "C" fn trampoline<F: FnOnce() + Send + 'static>(ctx: *mut c_void) {
        let f = unsafe { Box::from_raw(ctx as *mut F) };
        f();
    }
    let raw = Box::into_raw(Box::new(f)) as *mut c_void;
    unsafe {
        dispatch_async_f(&_dispatch_main_q, raw, trampoline::<F>);
    }
}

pub fn truncated_title(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= limit {
        collapsed
    } else {
        let mut out: String = chars.into_iter().take(limit).collect();
        out.push('…');
        out
    }
}

fn location_text(session: &RecentSession) -> String {
    if session.host == "local" {
        session.project.clone()
    } else {
        format!("{} · {}", session.project, session.machine)
    }
}

fn status_icon(status: SessionStatus) -> Option<Retained<NSImage>> {
    let (symbol, size, color) = match status {
        SessionStatus::Running => ("smallcircle.filled.circle", 11.0, NSColor::systemGreenColor()),
        SessionStatus::Unread => ("circle.fill", 9.5, NSColor::systemBlueColor()),
        SessionStatus::Idle => ("circle", 9.5, NSColor::tertiaryLabelColor()),
    };
    let base = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(symbol),
        Some(&NSString::from_str(status.label())),
    )?;
    let size_cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight(
        size,
        unsafe {
            if status == SessionStatus::Running {
                objc2_app_kit::NSFontWeightSemibold
            } else {
                objc2_app_kit::NSFontWeightRegular
            }
        },
    );
    let colors = objc2_foundation::NSArray::from_retained_slice(&[color]);
    let palette_cfg = NSImageSymbolConfiguration::configurationWithPaletteColors(&colors);
    let combined = size_cfg.configurationByApplyingConfiguration(&palette_cfg);
    let image = base.imageWithSymbolConfiguration(&combined)?;
    image.setTemplate(false);
    Some(image)
}

fn update_available_icon() -> Option<Retained<NSImage>> {
    let base = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("arrow.down.circle.fill"),
        Some(&NSString::from_str("有新版本可用")),
    )?;
    let size_cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight(11.0, unsafe {
        objc2_app_kit::NSFontWeightSemibold
    });
    let colors = objc2_foundation::NSArray::from_retained_slice(&[NSColor::systemBlueColor()]);
    let palette_cfg = NSImageSymbolConfiguration::configurationWithPaletteColors(&colors);
    let combined = size_cfg.configurationByApplyingConfiguration(&palette_cfg);
    let image = base.imageWithSymbolConfiguration(&combined)?;
    image.setTemplate(false);
    Some(image)
}

fn attributed_two_part(main_text: &str, suffix: &str) -> Retained<NSAttributedString> {
    let full = NSMutableAttributedString::new();

    unsafe {
        let font_main = NSFont::systemFontOfSize(13.0);
        let color_main = NSColor::labelColor();
        let font_main_obj: &AnyObject = &*(&*font_main as *const NSFont).cast::<AnyObject>();
        let color_main_obj: &AnyObject = &*(&*color_main as *const NSColor).cast::<AnyObject>();
        let attrs_main = NSDictionary::<NSString, AnyObject>::from_slices(
            &[
                objc2_app_kit::NSFontAttributeName,
                objc2_app_kit::NSForegroundColorAttributeName,
            ],
            &[font_main_obj, color_main_obj],
        );
        let part_main = NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &NSString::from_str(main_text),
            Some(&attrs_main),
        );
        full.appendAttributedString(&part_main);

        if !suffix.is_empty() {
            let font_sub = NSFont::systemFontOfSize(12.0);
            let color_sub = NSColor::secondaryLabelColor();
            let font_sub_obj: &AnyObject = &*(&*font_sub as *const NSFont).cast::<AnyObject>();
            let color_sub_obj: &AnyObject = &*(&*color_sub as *const NSColor).cast::<AnyObject>();
            let attrs_sub = NSDictionary::<NSString, AnyObject>::from_slices(
                &[
                    objc2_app_kit::NSFontAttributeName,
                    objc2_app_kit::NSForegroundColorAttributeName,
                ],
                &[font_sub_obj, color_sub_obj],
            );
            let part_sub = NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &NSString::from_str(suffix),
                Some(&attrs_sub),
            );
            full.appendAttributedString(&part_sub);
        }
    }
    Retained::into_super(full)
}

fn attributed_title(session: &RecentSession) -> Retained<NSAttributedString> {
    let main_text = truncated_title(&session.title, MAX_TITLE_CHARS);
    let suffix = format!("  {}", location_text(session));
    attributed_two_part(&main_text, &suffix)
}

fn find_chatgpt_app() -> Option<Retained<NSRunningApplication>> {
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(
        CHATGPT_BUNDLE_ID,
    ));
    for app in apps.iter() {
        if app.isTerminated() {
            continue;
        }
        let path_matches = app
            .bundleURL()
            .and_then(|u| u.path())
            .is_some_and(|p| p.to_string() == crate::core::model::CHATGPT_APP_PATH);
        if path_matches {
            return Some(app);
        }
    }
    None
}

fn current_session() -> Option<DesktopSession> {
    let app = find_chatgpt_app()?;
    if !app.isFinishedLaunching() {
        return None;
    }
    let pid = app.processIdentifier();
    let since = process_start(pid)?;
    Some(DesktopSession { pid, since })
}

struct BridgeState {
    controller: BridgeController,
    pid: i32,
    ready: bool,
    last_status: Option<(BridgeStatus, usize)>,
    alive: Arc<AtomicBool>,
}

struct NoticePanel {
    panel: Retained<NSPanel>,
    heading: Retained<NSTextField>,
}

struct HeaderRow {
    view: Retained<NSView>,
    action_button: Retained<NSButton>,
    status_label: Retained<NSTextField>,
    current_action: HeaderAction,
}

fn layout_header(header: &HeaderRow) {
    header.action_button.sizeToFit();
    let btn_w = (header.action_button.frame().size.width + 10.0).clamp(62.0, 96.0);
    header.action_button.setFrame(NSRect::new(
        objc2_foundation::NSPoint::new(14.0, 4.0),
        objc2_foundation::NSSize::new(btn_w, 22.0),
    ));
    let view_w = header.view.frame().size.width.max(300.0);
    let label_x = 14.0 + btn_w + 10.0;
    let label_w = (view_w - label_x - 14.0).max(120.0);
    header.status_label.setFrame(NSRect::new(
        objc2_foundation::NSPoint::new(label_x, 7.0),
        objc2_foundation::NSSize::new(label_w, 16.0),
    ));
}

struct AppState {
    mtm: MainThreadMarker,
    status_item: Option<Retained<NSStatusItem>>,
    menu: Option<Retained<NSMenu>>,
    header: Option<HeaderRow>,
    recent_header: Option<Retained<NSMenuItem>>,
    session_rows: Vec<Retained<NSMenuItem>>,
    displayed_sessions: Vec<RecentSession>,
    mode_rows: Vec<Retained<NSMenuItem>>,
    autostart_row: Option<Retained<NSMenuItem>>,
    update_row: Option<Retained<NSMenuItem>>,
    checking_update: bool,
    installing_update: bool,
    available_update: Option<AppRelease>,
    last_auto_check_poll: Option<Instant>,
    mode: SortMode,
    menu_open: bool,

    watcher: Option<WatcherHandle>,
    latest_snapshot: Option<WatcherSnapshot>,
    watcher_error: bool,

    bridge: Option<BridgeState>,
    pending_open_url: Option<String>,
    observed_pid: Option<i32>,
    attaching: bool,
    bare_pid: Option<i32>,

    cached_install: Option<SparkleState>,
    last_install_check: Option<Instant>,
    refreshing_install: bool,

    pending: bool,
    checking_idle: bool,
    quitting: bool,
    countdown: RestartCountdown,
    notice: Option<NoticePanel>,
    timer: Option<Retained<NSTimer>>,
}

impl AppState {
    fn update_status(&self, text: &str) {
        if let Some(header) = &self.header {
            header.status_label.setStringValue(&NSString::from_str(text));
            header
                .status_label
                .setToolTip(Some(&NSString::from_str(text)));
        }
        if let Some(item) = &self.status_item
            && let Some(btn) = item.button(self.mtm)
        {
            btn.setToolTip(Some(&NSString::from_str(text)));
        }
    }

    fn refresh_header_button(&mut self, option_held: bool) {
        let running = find_chatgpt_app().is_some();
        let action = resolve_header_action(running, self.cached_install, option_held);
        let (title, symbol, action_enabled, tip) = action.spec();
        let enabled = !self.pending && !self.quitting && action_enabled;
        if let Some(header) = &mut self.header {
            let changed = header.current_action != action;
            if changed {
                header.action_button.setTitle(&NSString::from_str(title));
                let icon = button_symbol(symbol);
                header.action_button.setImage(icon.as_deref());
                header
                    .action_button
                    .setToolTip(Some(&NSString::from_str(tip)));
                header.current_action = action;
                layout_header(header);
            }
            header.action_button.setEnabled(enabled);
        }
    }

    fn mark_modes(&self) {
        if self.mode_rows.len() == 2 {
            self.mode_rows[0].setState(if self.mode == SortMode::Prompt { 1 } else { 0 });
            self.mode_rows[1].setState(if self.mode == SortMode::Response { 1 } else { 0 });
        }
    }

    fn refresh_update_row(&self) {
        let Some(row) = &self.update_row else {
            return;
        };
        if self.installing_update {
            let ver = self
                .available_update
                .as_ref()
                .map(|r| r.version.as_str())
                .unwrap_or(CURRENT_VERSION);
            let title = attributed_two_part("正在更新…", &format!("  v{ver}"));
            row.setAttributedTitle(Some(&title));
            row.setImage(None);
            row.setEnabled(false);
            row.setToolTip(Some(&NSString::from_str("正在下载并安装新版本，请稍候")));
        } else if self.checking_update {
            let title = attributed_two_part("正在检查更新…", &format!("  v{CURRENT_VERSION}"));
            row.setAttributedTitle(Some(&title));
            row.setImage(None);
            row.setEnabled(false);
            row.setToolTip(Some(&NSString::from_str("正在检查 GitHub 是否有新版本")));
        } else if let Some(rel) = &self.available_update {
            let title = attributed_two_part(
                &format!("更新到 v{}", rel.version),
                &format!("  当前 v{CURRENT_VERSION}"),
            );
            row.setAttributedTitle(Some(&title));
            let icon = update_available_icon();
            row.setImage(icon.as_deref());
            row.setEnabled(true);
            let tip = if rel.notes.is_empty() {
                format!("点击更新到 v{}", rel.version)
            } else {
                format!("发现新版本 v{}\n{}", rel.version, rel.notes)
            };
            row.setToolTip(Some(&NSString::from_str(&tip)));
        } else {
            let title = attributed_two_part("检查更新", &format!("  v{CURRENT_VERSION}"));
            row.setAttributedTitle(Some(&title));
            row.setImage(None);
            row.setEnabled(true);
            row.setToolTip(Some(&NSString::from_str(
                "点击检查是否有新版本（每日自动检查一次）",
            )));
        }
    }

    fn reflect_desktop(&mut self) {
        if self.bridge.is_some() {
            self.refresh_header_button(false);
            return;
        }
        let pid = find_chatgpt_app().map(|a| a.processIdentifier());
        if self.observed_pid != pid {
            self.observed_pid = pid;
            if !self.watcher_error {
                self.update_status(if pid.is_none() {
                    "Codex 未运行"
                } else {
                    "尚未连接侧栏"
                });
            }
        }
        self.refresh_header_button(false);
    }

    fn render_bridge_status(&self, status: BridgeStatus, missing: usize) {
        let offline = if missing == 0 {
            ""
        } else {
            " · 部分远程机器离线"
        };
        let text = match status {
            BridgeStatus::Verified => format!("原生侧栏已同步{offline}"),
            BridgeStatus::Sorted => format!("已排序，等待侧栏显示{offline}"),
            BridgeStatus::Manual => "Codex 正在使用手动排序".to_string(),
            BridgeStatus::Unsupported | BridgeStatus::Mismatch => "原生侧栏未能同步".to_string(),
            BridgeStatus::Waiting => "等待侧栏加载项目".to_string(),
        };
        self.update_status(&text);
    }

    fn push_snapshot_to_bridge(&self, snap: &WatcherSnapshot) {
        if let Some(bridge) = &self.bridge
            && bridge.ready
        {
            bridge
                .controller
                .apply(snap.project_ids(self.mode).to_vec(), snap.missing);
        }
    }

    fn cancel_countdown(&mut self) {
        self.countdown.cancel();
        if let Some(notice) = &self.notice {
            notice.panel.orderOut(None);
        }
    }

    fn fail(&mut self, text: &str) {
        self.pending = false;
        self.observed_pid = find_chatgpt_app().map(|a| a.processIdentifier());
        self.reflect_desktop();
        self.update_status(text);
        self.refresh_header_button(false);
    }
}

struct DelegateIvars {
    state: Rc<RefCell<AppState>>,
}

thread_local! {
    static GLOBAL_DELEGATE: RefCell<Option<Retained<ProjectMenuDelegate>>> = const { RefCell::new(None) };
}

fn with_delegate(f: impl FnOnce(&ProjectMenuDelegate)) {
    let delegate = GLOBAL_DELEGATE.with(|cell| cell.borrow().clone());
    if let Some(delegate) = delegate {
        f(&delegate);
    }
}

fn load_menubar_icon() -> Option<Retained<NSImage>> {
    let bundle = NSBundle::mainBundle();
    let path = bundle.pathForResource_ofType(
        Some(&NSString::from_str("MenuBarIcon")),
        Some(&NSString::from_str("png")),
    );
    if let Some(p) = path
        && let Some(img) = NSImage::initWithContentsOfFile(NSImage::alloc(), &p)
    {
        img.setSize(objc2_foundation::NSSize::new(18.0, 18.0));
        img.setTemplate(true);
        return Some(img);
    }
    let fallback = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("folder.badge.clock"),
        Some(&NSString::from_str(APP_NAME)),
    )?;
    fallback.setTemplate(true);
    Some(fallback)
}

fn save_mode_pref(mode: SortMode) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let val = NSString::from_str(mode.as_str());
    let obj: &AnyObject = unsafe { &*(&*val as *const NSString).cast::<AnyObject>() };
    unsafe {
        defaults.setObject_forKey(Some(obj), &NSString::from_str("sort"));
    }
}

fn load_mode_pref() -> SortMode {
    let defaults = NSUserDefaults::standardUserDefaults();
    let raw = defaults
        .stringForKey(&NSString::from_str("sort"))
        .map(|s| s.to_string());
    SortMode::from_pref(raw.as_deref())
}

fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn load_last_update_check() -> i64 {
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults
        .stringForKey(&NSString::from_str("lastUpdateCheck"))
        .and_then(|s| s.to_string().parse::<i64>().ok())
        .unwrap_or(0)
}

fn save_last_update_check(epoch: i64) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let val = NSString::from_str(&epoch.to_string());
    let obj: &AnyObject = unsafe { &*(&*val as *const NSString).cast::<AnyObject>() };
    unsafe {
        defaults.setObject_forKey(Some(obj), &NSString::from_str("lastUpdateCheck"));
    }
}

fn show_info_alert(mtm: MainThreadMarker, title: &str, detail: &str) {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(detail));
    alert.addButtonWithTitle(&NSString::from_str("好"));
    alert.window().setLevel(objc2_app_kit::NSFloatingWindowLevel);
    NSApplication::sharedApplication(mtm).activate();
    alert.runModal();
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CodexProjectSortMenuDelegate"]
    #[ivars = DelegateIvars]
    struct ProjectMenuDelegate;

    unsafe impl NSObjectProtocol for ProjectMenuDelegate {}

    unsafe impl NSApplicationDelegate for ProjectMenuDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _note: &NSNotification) {
            self.setup_ui();
            self.start_watcher();
            self.refresh_install_async();
            self.register_notifications();
            self.sync_changed();

            let timer_block = RcBlock::new(|_timer: std::ptr::NonNull<NSTimer>| {
                with_delegate(|d| d.check_idle());
            });
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0, true, &timer_block)
            };
            self.ivars().state.borrow_mut().timer = Some(timer);

            thread::spawn(|| {
                thread::sleep(Duration::from_secs(15));
                run_on_main(|| {
                    with_delegate(|d| d.maybe_auto_check_update());
                });
            });
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _note: &NSNotification) {
            let (watcher, bridge) = {
                let mut st = self.ivars().state.borrow_mut();
                st.quitting = true;
                st.cancel_countdown();
                if let Some(t) = st.timer.take() {
                    t.invalidate();
                }
                (st.watcher.take(), st.bridge.take())
            };
            if let Some(w) = watcher {
                w.stop();
            }
            if let Some(b) = bridge {
                b.alive.store(false, Ordering::SeqCst);
                b.controller.stop();
            }
        }
    }

    unsafe impl NSMenuDelegate for ProjectMenuDelegate {
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            self.ivars().state.borrow_mut().menu_open = true;
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            self.ivars().state.borrow_mut().menu_open = false;
        }

        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, _menu: &NSMenu) {
            self.replace_session_items();
            {
                let st = self.ivars().state.borrow();
                if let Some(w) = &st.watcher {
                    w.refresh();
                }
                if let Some(auto_row) = &st.autostart_row {
                    auto_row.setState(if login_item::is_enabled() { 1 } else { 0 });
                }
            }
            self.refresh_install_async();
            let opt = option_key_held();
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting {
                return;
            }
            if !st.pending {
                st.reflect_desktop();
            }
            st.refresh_header_button(opt);
        }
    }

    impl ProjectMenuDelegate {
        #[unsafe(method(startClicked:))]
        fn start_clicked(&self, _sender: Option<&AnyObject>) {
            let force_immediate = option_key_held();
            let menu = self.ivars().state.borrow().menu.clone();
            if let Some(menu) = menu {
                menu.cancelTrackingWithoutAnimation();
            }
            self.handle_start(force_immediate);
        }

        #[unsafe(method(selectMode:))]
        fn select_mode(&self, sender: &NSMenuItem) {
            let mode = if sender.tag() == 0 {
                SortMode::Prompt
            } else {
                SortMode::Response
            };
            save_mode_pref(mode);
            let snap = {
                let mut st = self.ivars().state.borrow_mut();
                st.mode = mode;
                st.mark_modes();
                st.latest_snapshot.clone()
            };
            self.replace_session_items();
            if let Some(s) = snap {
                self.ivars().state.borrow().push_snapshot_to_bridge(&s);
            }
        }

        #[unsafe(method(openSession:))]
        fn open_session(&self, sender: &NSMenuItem) {
            let idx = sender.tag() as usize;
            let session = self
                .ivars()
                .state
                .borrow()
                .displayed_sessions
                .get(idx)
                .cloned();
            let Some(session) = session else {
                return;
            };
            let Some(url) = build_session_url(&session) else {
                return;
            };
            if find_chatgpt_app().is_some() {
                open_url_in_chatgpt(&url, || {
                    run_on_main(|| {
                        with_delegate(|d| d.ivars().state.borrow().update_status("打开会话失败"));
                    });
                });
                return;
            }
            let should_launch = {
                let mut st = self.ivars().state.borrow_mut();
                st.pending_open_url = Some(url);
                st.bridge.is_none() && !st.pending
            };
            if should_launch {
                self.launch_bridge();
            }
        }

        #[unsafe(method(toggleAutostart:))]
        fn toggle_autostart(&self, sender: &NSMenuItem) {
            let next = !login_item::is_enabled();
            match login_item::set_enabled(next) {
                Ok(()) => sender.setState(if next { 1 } else { 0 }),
                Err(err) => {
                    log_line(&format!("autostart toggle failed: {err}"));
                    self.ivars()
                        .state
                        .borrow()
                        .update_status("切换开机自启失败");
                }
            }
        }

        #[unsafe(method(laterClicked:))]
        fn later_clicked(&self, _sender: Option<&AnyObject>) {
            let mut st = self.ivars().state.borrow_mut();
            if let Some(req) = st.countdown.request {
                st.countdown.postpone(req.session);
                st.update_status("本次暂不重启");
            }
            st.cancel_countdown();
        }

        #[unsafe(method(restartNowClicked:))]
        fn restart_now_clicked(&self, _sender: Option<&AnyObject>) {
            let req = self.ivars().state.borrow().countdown.request;
            if let Some(req) = req {
                self.restore_sorting(req);
            }
        }

        #[unsafe(method(appChanged:))]
        fn app_changed(&self, _note: &NSNotification) {
            self.reap_dead_bridge(None);
            self.sync_changed();
        }

        #[unsafe(method(didWake:))]
        fn did_wake(&self, _note: &NSNotification) {
            {
                let st = self.ivars().state.borrow();
                if let Some(w) = &st.watcher {
                    w.wake();
                }
            }
            self.refresh_install_async();
            self.maybe_auto_check_update();
        }

        #[unsafe(method(checkUpdateClicked:))]
        fn check_update_clicked(&self, _sender: Option<&AnyObject>) {
            self.handle_check_update_clicked();
        }

        #[unsafe(method(cancelCountdownNote:))]
        fn cancel_countdown_note(&self, _note: &NSNotification) {
            self.ivars().state.borrow_mut().cancel_countdown();
        }

        #[unsafe(method(quitClicked:))]
        fn quit_clicked(&self, _sender: Option<&AnyObject>) {
            let mtm = self.mtm();
            let app = NSApplication::sharedApplication(mtm);
            app.terminate(None);
        }
    }
);

impl ProjectMenuDelegate {
    fn setup_ui(&self) {
        let mtm = self.mtm();
        let status_bar = NSStatusBar::systemStatusBar();
        let item = status_bar.statusItemWithLength(NSSquareStatusItemLength);
        if let Some(btn) = item.button(mtm)
            && let Some(icon) = load_menubar_icon()
        {
            btn.setImage(Some(&icon));
        }

        let menu = NSMenu::new(mtm);
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));

        let header_view = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(
                objc2_foundation::NSPoint::new(0.0, 0.0),
                objc2_foundation::NSSize::new(320.0, 30.0),
            ),
        );
        header_view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);

        let (init_title, init_symbol, init_enabled, init_tip) = HeaderAction::Launch.spec();
        let action_button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(init_title),
                Some(self),
                Some(sel!(startClicked:)),
                mtm,
            )
        };
        action_button.setBezelStyle(NSBezelStyle::AccessoryBarAction);
        action_button.setControlSize(NSControlSize::Small);
        action_button.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        action_button.setImagePosition(NSCellImagePosition::ImageLeading);
        let init_icon = button_symbol(init_symbol);
        action_button.setImage(init_icon.as_deref());
        action_button.setToolTip(Some(&NSString::from_str(init_tip)));
        action_button.setEnabled(init_enabled);
        action_button.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMaxXMargin);

        let status_label = NSTextField::labelWithString(&NSString::from_str("Codex 未运行"), mtm);
        status_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        status_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        status_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        status_label.setMaximumNumberOfLines(1);
        status_label.setToolTip(Some(&NSString::from_str("Codex 未运行")));
        status_label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);

        header_view.addSubview(&action_button);
        header_view.addSubview(&status_label);

        let header = HeaderRow {
            view: header_view.clone(),
            action_button,
            status_label,
            current_action: HeaderAction::Launch,
        };
        layout_header(&header);

        let header_item = NSMenuItem::new(mtm);
        header_item.setView(Some(&header_view));
        menu.addItem(&header_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let recent_header =
            NSMenuItem::sectionHeaderWithTitle(&NSString::from_str("近期会话"), mtm);
        menu.addItem(&recent_header);

        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let sort_header =
            NSMenuItem::sectionHeaderWithTitle(&NSString::from_str("排序方式"), mtm);
        menu.addItem(&sort_header);

        let mut mode_rows = Vec::new();
        for (idx, title) in ["最近提问", "最近回复"].into_iter().enumerate() {
            let row = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(sel!(selectMode:)),
                    &NSString::from_str(""),
                )
            };
            row.setTag(idx as isize);
            unsafe { row.setTarget(Some(self)) };
            menu.addItem(&row);
            mode_rows.push(row);
        }

        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let autostart_row = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("开机自动启动"),
                Some(sel!(toggleAutostart:)),
                &NSString::from_str(""),
            )
        };
        unsafe { autostart_row.setTarget(Some(self)) };
        autostart_row.setState(if login_item::is_enabled() { 1 } else { 0 });
        menu.addItem(&autostart_row);

        let update_row = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(""),
                Some(sel!(checkUpdateClicked:)),
                &NSString::from_str(""),
            )
        };
        unsafe { update_row.setTarget(Some(self)) };
        menu.addItem(&update_row);

        let quit_row = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(&format!("退出 {APP_NAME}")),
                Some(sel!(quitClicked:)),
                &NSString::from_str(""),
            )
        };
        unsafe { quit_row.setTarget(Some(self)) };
        menu.addItem(&quit_row);

        item.setMenu(Some(&menu));

        {
            let mut st = self.ivars().state.borrow_mut();
            st.status_item = Some(item);
            st.menu = Some(menu);
            st.header = Some(header);
            st.recent_header = Some(recent_header);
            st.mode_rows = mode_rows;
            st.autostart_row = Some(autostart_row);
            st.update_row = Some(update_row);
            st.mark_modes();
            st.refresh_header_button(false);
            st.refresh_update_row();
        }
        self.replace_session_items();
    }

    fn replace_session_items(&self) {
        let mtm = self.mtm();
        let mut st = self.ivars().state.borrow_mut();
        let (Some(menu), Some(header)) = (st.menu.clone(), st.recent_header.clone()) else {
            return;
        };
        let anchor = menu.indexOfItem(&header);
        if anchor < 0 {
            return;
        }
        for old in st.session_rows.drain(..) {
            if menu.indexOfItem(&old) >= 0 {
                menu.removeItem(&old);
            }
        }
        let sessions: Vec<RecentSession> = st
            .latest_snapshot
            .as_ref()
            .map(|snap| snap.sessions(st.mode).iter().take(MAX_SESSION_ITEMS).cloned().collect())
            .unwrap_or_default();
        st.displayed_sessions = sessions.clone();

        if sessions.is_empty() {
            let empty = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str("暂无近期会话"),
                    None,
                    &NSString::from_str(""),
                )
            };
            empty.setEnabled(false);
            menu.insertItem_atIndex(&empty, anchor + 1);
            st.session_rows.push(empty);
            return;
        }

        for (idx, session) in sessions.iter().enumerate() {
            let row = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(""),
                    Some(sel!(openSession:)),
                    &NSString::from_str(""),
                )
            };
            row.setTag(idx as isize);
            unsafe { row.setTarget(Some(self)) };
            if let Some(icon) = status_icon(session.status) {
                row.setImage(Some(&icon));
            }
            let attr = attributed_title(session);
            row.setAttributedTitle(Some(&attr));
            let tip = format!(
                "{} · {}\n{}",
                session.status.label(),
                location_text(session),
                session.title
            );
            row.setToolTip(Some(&NSString::from_str(&tip)));
            menu.insertItem_atIndex(&row, anchor + 1 + idx as isize);
            st.session_rows.push(row);
        }
    }

    fn register_notifications(&self) {
        let workspace_nc = NSWorkspace::sharedWorkspace().notificationCenter();
        unsafe {
            workspace_nc.addObserver_selector_name_object(
                self,
                sel!(appChanged:),
                Some(NSWorkspaceDidLaunchApplicationNotification),
                None,
            );
            workspace_nc.addObserver_selector_name_object(
                self,
                sel!(appChanged:),
                Some(NSWorkspaceDidTerminateApplicationNotification),
                None,
            );
            workspace_nc.addObserver_selector_name_object(
                self,
                sel!(didWake:),
                Some(NSWorkspaceDidWakeNotification),
                None,
            );
            for name in [
                NSWorkspaceWillSleepNotification,
                NSWorkspaceScreensDidSleepNotification,
                NSWorkspaceSessionDidResignActiveNotification,
            ] {
                workspace_nc.addObserver_selector_name_object(
                    self,
                    sel!(cancelCountdownNote:),
                    Some(name),
                    None,
                );
            }
            let dist_nc = NSDistributedNotificationCenter::defaultCenter();
            dist_nc.addObserver_selector_name_object(
                self,
                sel!(cancelCountdownNote:),
                Some(&NSString::from_str("com.apple.screenIsLocked")),
                None,
            );
        }
    }

    fn start_watcher(&self) {
        let initial_since = current_session().map(|s| s.since).unwrap_or(0);
        let handle = WatcherHandle::spawn(
            default_codex_home(),
            initial_since,
            |snapshot| {
                run_on_main(move || {
                    with_delegate(|d| d.on_watcher_snapshot(snapshot));
                });
            },
            || {
                run_on_main(|| {
                    with_delegate(|d| {
                        let mut st = d.ivars().state.borrow_mut();
                        if !st.quitting {
                            st.watcher_error = true;
                            st.update_status("读取会话失败");
                        }
                    });
                });
            },
        );
        self.ivars().state.borrow_mut().watcher = Some(handle);
    }

    fn on_watcher_snapshot(&self, snapshot: WatcherSnapshot) {
        let refresh_menu = {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting {
                return;
            }
            st.latest_snapshot = Some(snapshot.clone());
            if st.watcher_error {
                st.watcher_error = false;
                if let Some((status, missing)) = st.bridge.as_ref().and_then(|b| b.last_status) {
                    st.render_bridge_status(status, missing);
                } else {
                    st.observed_pid = None;
                    st.reflect_desktop();
                }
            }
            st.push_snapshot_to_bridge(&snapshot);
            st.menu_open
        };
        if refresh_menu {
            self.replace_session_items();
        }
    }

    fn refresh_install_async(&self) {
        {
            let mut st = self.ivars().state.borrow_mut();
            if st.refreshing_install {
                return;
            }
            st.refreshing_install = true;
        }
        thread::spawn(|| {
            let state = SparkleState::read_default();
            run_on_main(move || {
                with_delegate(|d| {
                    let mut st = d.ivars().state.borrow_mut();
                    st.refreshing_install = false;
                    st.cached_install = Some(state);
                    st.last_install_check = Some(Instant::now());
                    if st.menu_open {
                        st.refresh_header_button(option_key_held());
                    } else {
                        st.refresh_header_button(false);
                    }
                });
            });
        });
    }

    fn sync_changed(&self) {
        let should_try_attach = {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting || st.pending {
                return;
            }
            let since = current_session().map(|s| s.since).unwrap_or(0);
            if let Some(w) = &st.watcher {
                w.update_since(since);
            }
            if find_chatgpt_app().is_none() {
                st.bare_pid = None;
            }
            st.reflect_desktop();
            st.bridge.is_none() && !st.attaching
        };
        if should_try_attach {
            self.try_attach_existing();
        }
    }

    fn ensure_notice_panel(&self) {
        let mtm = self.mtm();
        let mut st = self.ivars().state.borrow_mut();
        if st.notice.is_some() {
            return;
        }
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            NSRect::new(objc2_foundation::NSPoint::new(0.0, 0.0), objc2_foundation::NSSize::new(380.0, 150.0)),
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::FullSizeContentView
                | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setTitle(&NSString::from_str(APP_NAME));
        panel.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        panel.setTitlebarAppearsTransparent(true);
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setHidesOnDeactivate(false);
        panel.setLevel(objc2_app_kit::NSFloatingWindowLevel);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );

        let heading = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        heading.setFont(Some(&NSFont::boldSystemFontOfSize(16.0)));
        heading.setAlignment(NSTextAlignment::Center);
        heading.setFrame(NSRect::new(
            objc2_foundation::NSPoint::new(10.0, 99.0),
            objc2_foundation::NSSize::new(360.0, 24.0),
        ));

        let detail = NSTextField::labelWithString(
            &NSString::from_str("为恢复项目排序，请先保存未发送的内容。"),
            mtm,
        );
        detail.setAlignment(NSTextAlignment::Center);
        detail.setTextColor(Some(&NSColor::secondaryLabelColor()));
        detail.setFrame(NSRect::new(
            objc2_foundation::NSPoint::new(10.0, 71.0),
            objc2_foundation::NSSize::new(360.0, 21.0),
        ));

        let later = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("暂不重启"),
                Some(self),
                Some(sel!(laterClicked:)),
                mtm,
            )
        };
        later.setFrame(NSRect::new(
            objc2_foundation::NSPoint::new(23.0, 17.0),
            objc2_foundation::NSSize::new(165.0, 34.0),
        ));

        let now = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("立即重启"),
                Some(self),
                Some(sel!(restartNowClicked:)),
                mtm,
            )
        };
        now.setFrame(NSRect::new(
            objc2_foundation::NSPoint::new(192.0, 17.0),
            objc2_foundation::NSSize::new(165.0, 34.0),
        ));

        if let Some(content) = panel.contentView() {
            content.addSubview(&heading);
            content.addSubview(&detail);
            content.addSubview(&later);
            content.addSubview(&now);
        }

        st.notice = Some(NoticePanel { panel, heading });
    }

    fn show_notice(&self, seconds: u8) {
        self.ensure_notice_panel();
        let notice = {
            let st = self.ivars().state.borrow();
            st.notice
                .as_ref()
                .map(|n| (n.panel.clone(), n.heading.clone()))
        };
        if let Some((panel, heading)) = notice {
            heading.setStringValue(&NSString::from_str(&format!("将在 {seconds} 秒后重启 ChatGPT")));
            if !panel.isVisible() {
                panel.center();
                panel.orderFrontRegardless();
            }
        }
    }

    fn restore_sorting(&self, req: RestartRequest) {
        let allowed = {
            let mut st = self.ivars().state.borrow_mut();
            let visible = st
                .notice
                .as_ref()
                .is_some_and(|n| n.panel.occlusionState().contains(objc2_app_kit::NSWindowOcclusionState::Visible));
            if st.pending || st.quitting || st.bridge.is_some() || !visible || !screen_available() {
                st.cancel_countdown();
                false
            } else {
                st.cancel_countdown();
                true
            }
        };
        if allowed {
            self.restart_desktop(req.session, req.plan);
        }
    }

    fn check_idle(&self) {
        self.maybe_auto_check_update();
        let (target, busy_state, panel_visible_opt, should_read_install) = {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting || st.pending || st.attaching || st.bridge.is_some() {
                return;
            }
            let Some(target) = current_session() else {
                st.cancel_countdown();
                return;
            };
            let visible = st
                .notice
                .as_ref()
                .map(|n| n.panel.occlusionState().contains(objc2_app_kit::NSWindowOcclusionState::Visible));
            if st.countdown.deferred == Some(target) || !screen_available() || visible == Some(false) {
                st.cancel_countdown();
                return;
            }
            if let Some(w) = &st.watcher {
                w.update_since(target.since);
            }
            if st.checking_idle {
                return;
            }
            st.checking_idle = true;
            let busy = match &st.latest_snapshot {
                Some(snap) if snap.busy.any() => crate::core::countdown::Activity::Busy,
                Some(_) => crate::core::countdown::Activity::Idle,
                None => crate::core::countdown::Activity::Unknown,
            };
            let should_read_install = st.cached_install.is_none()
                || st.countdown.request.is_some()
                || st
                    .last_install_check
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
            (target, busy, visible, should_read_install)
        };

        thread::spawn(move || {
            let phase = if busy_state == crate::core::countdown::Activity::Idle {
                desktop_phase(target)
            } else {
                DesktopPhase::Starting
            };
            let install = if phase == DesktopPhase::Ready && should_read_install {
                Some(SparkleState::read_default())
            } else {
                None
            };
            run_on_main(move || {
                with_delegate(|d| {
                    let action = {
                        let mut st = d.ivars().state.borrow_mut();
                        st.checking_idle = false;
                        if let Some(ins) = install {
                            st.cached_install = Some(ins);
                            st.last_install_check = Some(Instant::now());
                        }
                        if st.pending || st.attaching || st.quitting || st.bridge.is_some() {
                            return;
                        }
                        let still_visible = screen_available()
                            && st.notice.as_ref().map(|n| {
                                n.panel
                                    .occlusionState()
                                    .contains(objc2_app_kit::NSWindowOcclusionState::Visible)
                            }) != Some(false)
                            && panel_visible_opt != Some(false);
                        if current_session() != Some(target) {
                            st.cancel_countdown();
                            return;
                        }
                        let effective_install = if phase == DesktopPhase::Ready {
                            install.or(st.cached_install)
                        } else {
                            None
                        };
                        st.countdown.tick(
                            Some(target),
                            effective_install.and_then(SparkleState::plan),
                            phase,
                            busy_state,
                            still_visible,
                        )
                    };
                    match action {
                        CountdownAction::Hide => d.ivars().state.borrow_mut().cancel_countdown(),
                        CountdownAction::Show(secs) => d.show_notice(secs),
                        CountdownAction::Restart(req) => d.restore_sorting(req),
                    }
                });
            });
        });
    }

    fn handle_check_update_clicked(&self) {
        let available = {
            let st = self.ivars().state.borrow();
            if st.quitting || st.checking_update || st.installing_update {
                return;
            }
            st.available_update.clone()
        };
        if let Some(rel) = available {
            self.present_update_prompt(rel);
        } else {
            self.trigger_update_check(true);
        }
    }

    fn maybe_auto_check_update(&self) {
        let should_check_prefs = {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting
                || st.checking_update
                || st.installing_update
                || st.available_update.is_some()
            {
                return;
            }
            if st
                .last_auto_check_poll
                .is_some_and(|t| t.elapsed() < Duration::from_secs(600))
            {
                return;
            }
            st.last_auto_check_poll = Some(Instant::now());
            true
        };
        if should_check_prefs && should_auto_check(load_last_update_check(), now_epoch_secs()) {
            self.trigger_update_check(false);
        }
    }

    fn trigger_update_check(&self, manual: bool) {
        {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting || st.checking_update || st.installing_update {
                return;
            }
            st.checking_update = true;
            st.refresh_update_row();
        }
        thread::spawn(move || {
            let outcome = check_for_updates();
            run_on_main(move || {
                with_delegate(|d| {
                    let action = {
                        let mut st = d.ivars().state.borrow_mut();
                        st.checking_update = false;
                        if st.quitting {
                            return;
                        }
                        match outcome {
                            Ok(UpdateCheckOutcome::Available(rel)) => {
                                save_last_update_check(now_epoch_secs());
                                log_line(&format!(
                                    "update available: v{} (current v{})",
                                    rel.version, CURRENT_VERSION
                                ));
                                st.available_update = Some(rel.clone());
                                st.refresh_update_row();
                                if manual { Some(Ok(Some(rel))) } else { None }
                            }
                            Ok(UpdateCheckOutcome::UpToDate { .. }) => {
                                save_last_update_check(now_epoch_secs());
                                st.available_update = None;
                                st.refresh_update_row();
                                if manual { Some(Ok(None)) } else { None }
                            }
                            Err(err) => {
                                log_line(&format!("update check failed: {err}"));
                                st.refresh_update_row();
                                if manual { Some(Err(err)) } else { None }
                            }
                        }
                    };
                    match action {
                        Some(Ok(Some(rel))) => d.present_update_prompt(rel),
                        Some(Ok(None)) => show_info_alert(
                            d.mtm(),
                            "已是最新版本",
                            &format!("当前版本 v{CURRENT_VERSION} 已经是最新版本。"),
                        ),
                        Some(Err(err)) => show_info_alert(
                            d.mtm(),
                            "检查更新失败",
                            &format!("无法获取最新版本信息：{err}"),
                        ),
                        None => {}
                    }
                });
            });
        });
    }

    fn present_update_prompt(&self, release: AppRelease) {
        let mtm = self.mtm();
        let detail = if release.notes.is_empty() {
            format!("当前版本：v{CURRENT_VERSION}\n更新过程不会打断正在运行的 Codex。")
        } else {
            format!(
                "当前版本：v{CURRENT_VERSION}\n更新过程不会打断正在运行的 Codex。\n\n{}",
                release.notes
            )
        };
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&format!(
            "发现新版本 v{}",
            release.version
        )));
        alert.setInformativeText(&NSString::from_str(&detail));
        let later_btn = alert.addButtonWithTitle(&NSString::from_str("稍后再说"));
        let update_btn = alert.addButtonWithTitle(&NSString::from_str("立即更新"));
        later_btn.setKeyEquivalent(&NSString::from_str("\r"));
        update_btn.setKeyEquivalent(&NSString::from_str(""));
        alert.window().setLevel(objc2_app_kit::NSFloatingWindowLevel);
        NSApplication::sharedApplication(mtm).activate();
        if alert.runModal() == NSAlertSecondButtonReturn {
            self.install_app_update(release);
        }
    }

    fn install_app_update(&self, release: AppRelease) {
        {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting || st.installing_update {
                return;
            }
            st.installing_update = true;
            st.refresh_update_row();
            st.update_status(&format!("正在更新到 v{}…", release.version));
        }
        thread::spawn(move || {
            let staged_res = download_and_stage_update(&release);
            run_on_main(move || {
                with_delegate(|d| match staged_res {
                    Ok(staged) => {
                        if let Err(err) = spawn_apply_and_relaunch(&staged, std::process::id()) {
                            log_line(&format!("self-update launch failed: {err}"));
                            let _ = fs::remove_dir_all(&staged.stage_root);
                            {
                                let mut st = d.ivars().state.borrow_mut();
                                st.installing_update = false;
                                st.refresh_update_row();
                                st.reflect_desktop();
                            }
                            show_info_alert(d.mtm(), "更新失败", &err);
                            return;
                        }
                        log_line(&format!(
                            "applying self-update v{}; restarting app",
                            staged.version
                        ));
                        let app = NSApplication::sharedApplication(d.mtm());
                        app.terminate(None);
                    }
                    Err(err) => {
                        log_line(&format!("self-update failed: {err}"));
                        {
                            let mut st = d.ivars().state.borrow_mut();
                            st.installing_update = false;
                            st.refresh_update_row();
                            st.reflect_desktop();
                        }
                        show_info_alert(d.mtm(), "更新失败", &err);
                    }
                });
            });
        });
    }

    fn handle_start(&self, force_immediate: bool) {
        let target_info = {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting || st.pending {
                return;
            }
            if let Some(running) = find_chatgpt_app() {
                let pid = running.processIdentifier();
                let since = process_start(pid);
                let snapshot_busy = st.latest_snapshot.as_ref().is_some_and(|s| {
                    s.busy.any()
                        || s.sessions(st.mode)
                            .iter()
                            .any(|r| r.status == SessionStatus::Running)
                });
                st.cancel_countdown();
                st.pending = true;
                st.attaching = false;
                st.refresh_header_button(false);
                Some((pid, since, snapshot_busy))
            } else {
                st.cancel_countdown();
                st.pending = true;
                st.refresh_header_button(false);
                None
            }
        };

        let Some((pid, since, snapshot_busy)) = target_info else {
            thread::spawn(|| {
                let install = SparkleState::read_default();
                run_on_main(move || {
                    with_delegate(|d| {
                        let action = {
                            let mut st = d.ivars().state.borrow_mut();
                            st.cached_install = Some(install);
                            st.last_install_check = Some(Instant::now());
                            if st.quitting {
                                return;
                            }
                            if find_chatgpt_app().is_some() || st.bridge.is_some() {
                                st.pending = false;
                                st.reflect_desktop();
                                return;
                            }
                            if install.installer != InstallerState::Inactive {
                                st.fail("Codex 正在安装更新，请稍后再试");
                                return;
                            }
                            st.pending = false;
                            true
                        };
                        if action {
                            d.launch_bridge();
                        }
                    });
                });
            });
            return;
        };

        thread::spawn(move || {
            let install = SparkleState::read_default();
            let local_busy = since
                .and_then(|s| active_since(s, &default_codex_home()).ok())
                .unwrap_or(false);
            let is_busy = snapshot_busy || local_busy;
            run_on_main(move || {
                with_delegate(|d| {
                    let decision = {
                        let mut st = d.ivars().state.borrow_mut();
                        if st.quitting {
                            return;
                        }
                        st.cached_install = Some(install);
                        st.last_install_check = Some(Instant::now());
                        if find_chatgpt_app().is_none() {
                            st.pending = false;
                            if install.installer == InstallerState::Inactive {
                                Some(None)
                            } else {
                                st.fail("Codex 正在安装更新，请稍后再试");
                                None
                            }
                        } else if let Some(plan) = install.plan()
                            && plan.is_update()
                        {
                            Some(Some(plan))
                        } else if matches!(
                            install.installer,
                            InstallerState::Active | InstallerState::Preparing
                        ) {
                            st.fail("Codex 正在安装更新，请稍后再试");
                            None
                        } else {
                            Some(Some(UpdatePlan::Restart(0)))
                        }
                    };
                    let Some(next) = decision else {
                        return;
                    };
                    let Some(plan) = next else {
                        d.launch_bridge();
                        return;
                    };

                    let mtm = d.mtm();
                    let alert = NSAlert::new(mtm);
                    if plan.is_update() {
                        alert.setMessageText(&NSString::from_str("现在更新 Codex 并排序？"));
                        alert.setInformativeText(&NSString::from_str(if is_busy {
                            "检测到当前有正在进行的会话，更新会关闭当前窗口并可能中断回复。请先保存未发送的内容。"
                        } else {
                            "更新会关闭当前窗口，请先保存未发送的内容。"
                        }));
                    } else if force_immediate {
                        alert.setMessageText(&NSString::from_str("立即强制重启 Codex？"));
                        alert.setInformativeText(&NSString::from_str(if is_busy {
                            "检测到当前有正在进行的会话，重启可能会中断回复并关闭当前窗口。如果 Codex 已卡死，可继续重启。"
                        } else {
                            "强制重启会立即结束当前进程并重新连接项目排序，请先保存未发送的内容。"
                        }));
                    } else {
                        alert.setMessageText(&NSString::from_str("现在重启 Codex？"));
                        alert.setInformativeText(&NSString::from_str(if is_busy {
                            "检测到当前有正在进行的会话，重启可能会中断回复并关闭当前窗口。如果 Codex 已卡死，可继续重启。"
                        } else {
                            "重启会关闭当前窗口并重新连接项目排序，请先保存未发送的内容。"
                        }));
                    }
                    let cancel_btn = alert.addButtonWithTitle(&NSString::from_str("取消"));
                    let ok_title = if plan.is_update() {
                        "更新并排序"
                    } else if force_immediate {
                        "强制重启"
                    } else {
                        "重启"
                    };
                    let ok_btn = alert.addButtonWithTitle(&NSString::from_str(ok_title));
                    cancel_btn.setKeyEquivalent(&NSString::from_str("\r"));
                    ok_btn.setKeyEquivalent(&NSString::from_str(""));
                    alert.window().setLevel(objc2_app_kit::NSFloatingWindowLevel);
                    NSApplication::sharedApplication(mtm).activate();
                    let confirmed = alert.runModal() == NSAlertSecondButtonReturn;
                    if !confirmed {
                        let mut st = d.ivars().state.borrow_mut();
                        st.pending = false;
                        st.reflect_desktop();
                        return;
                    }
                    if plan.is_update() {
                        d.update_restart_desktop(pid, since, plan);
                    } else {
                        d.manual_restart_desktop(pid, since, force_immediate);
                    }
                });
            });
        });
    }

    fn abort_active_bridge(st: &mut AppState) {
        if let Some(b) = st.bridge.take() {
            b.alive.store(false, Ordering::SeqCst);
            b.controller.abort();
        }
    }

    fn update_restart_desktop(&self, pid: i32, since: Option<i64>, plan: UpdatePlan) {
        let running = {
            let mut st = self.ivars().state.borrow_mut();
            Self::abort_active_bridge(&mut st);
            st.attaching = false;
            st.bare_pid = None;
            st.pending = true;
            if let Some(s) = since {
                st.countdown.postpone(DesktopSession { pid, since: s });
            }
            st.update_status("正在等待 Codex 安装更新…");
            st.refresh_header_button(false);
            match find_chatgpt_app() {
                None => {
                    st.pending = false;
                    st.refresh_header_button(false);
                    None
                }
                Some(running) => {
                    if running.processIdentifier() != pid || !is_target_alive(pid, since) {
                        st.fail("Codex 状态已变化，已取消重启");
                        return;
                    }
                    Some(running)
                }
            }
        };
        let Some(running) = running else {
            self.launch_bridge();
            return;
        };
        if running.terminate() {
            self.wait_for_exit(pid, since, plan, 0);
        } else {
            self.ivars().state.borrow_mut().fail("Codex 未能退出");
        }
    }

    fn manual_restart_desktop(&self, pid: i32, since: Option<i64>, force_immediate: bool) {
        let running = {
            let mut st = self.ivars().state.borrow_mut();
            Self::abort_active_bridge(&mut st);
            st.attaching = false;
            st.bare_pid = None;
            st.pending = true;
            if let Some(s) = since {
                st.countdown.postpone(DesktopSession { pid, since: s });
            }
            st.update_status(if force_immediate {
                "正在强制重启 Codex…"
            } else {
                "正在重启 Codex…"
            });
            st.refresh_header_button(false);
            match find_chatgpt_app() {
                None => None,
                Some(running)
                    if running.processIdentifier() != pid || !is_target_alive(pid, since) =>
                {
                    st.pending = false;
                    st.reflect_desktop();
                    return;
                }
                Some(running) => Some(running),
            }
        };
        let Some(running) = running else {
            self.launch_bridge();
            return;
        };
        if force_immediate {
            let _ = running.forceTerminate();
        } else {
            let _ = running.terminate();
        }

        thread::spawn(move || {
            let exited_gracefully = if force_immediate {
                false
            } else {
                let deadline = Instant::now() + GRACEFUL_RESTART_TIMEOUT;
                loop {
                    if !is_target_alive(pid, since) && !is_codex_singleton_lock_held() {
                        break true;
                    }
                    if Instant::now() >= deadline {
                        break false;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            };

            if !exited_gracefully {
                if !force_immediate {
                    log_line(&format!("manual restart escalating to force kill (pid={pid})"));
                    run_on_main(|| {
                        with_delegate(|d| {
                            let st = d.ivars().state.borrow();
                            if !st.quitting && st.pending {
                                st.update_status("Codex 无响应，正在强制结束…");
                            }
                        });
                    });
                }
                if is_target_alive(pid, since) {
                    let (tx, rx) = mpsc::sync_channel::<()>(1);
                    run_on_main(move || {
                        if is_target_alive(pid, since)
                            && let Some(app) = find_chatgpt_app()
                            && app.processIdentifier() == pid
                        {
                            let _ = app.forceTerminate();
                        }
                        let _ = tx.send(());
                    });
                    let _ = rx.recv_timeout(Duration::from_secs(2));
                    thread::sleep(Duration::from_millis(500));
                    if is_target_alive(pid, since) {
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                }
                let force_deadline = Instant::now() + FORCE_RESTART_TIMEOUT;
                while Instant::now() < force_deadline {
                    if !is_target_alive(pid, since) && !is_codex_singleton_lock_held() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            }

            let still_alive = is_target_alive(pid, since);
            run_on_main(move || {
                with_delegate(|d| {
                    let should_launch = {
                        let mut st = d.ivars().state.borrow_mut();
                        if st.quitting {
                            return;
                        }
                        if still_alive {
                            st.fail("Codex 未能退出");
                            return;
                        }
                        if find_chatgpt_app().is_some() {
                            st.pending = false;
                            st.reflect_desktop();
                            return;
                        }
                        true
                    };
                    if should_launch {
                        d.launch_bridge();
                    } else {
                        d.sync_changed();
                    }
                });
            });
        });
    }

    fn restart_desktop(&self, target: DesktopSession, plan: UpdatePlan) {
        let remote_busy = {
            let mut st = self.ivars().state.borrow_mut();
            st.pending = true;
            st.refresh_header_button(false);
            st.latest_snapshot.as_ref().is_some_and(|s| s.busy.remote)
        };
        thread::spawn(move || {
            let phase = desktop_phase(target);
            let install = SparkleState::read_default();
            let local_activity = match active_since(target.since, &default_codex_home()) {
                Ok(true) => crate::core::countdown::Activity::Busy,
                Ok(false) => crate::core::countdown::Activity::Idle,
                Err(err) => {
                    log_line(&format!("active_since error: {err}"));
                    crate::core::countdown::Activity::Unknown
                }
            };
            run_on_main(move || {
                with_delegate(|d| {
                    let running = {
                        let mut st = d.ivars().state.borrow_mut();
                        st.cached_install = Some(install);
                        st.last_install_check = Some(Instant::now());
                        if remote_busy {
                            st.fail("远程有任务正在进行，已取消重启");
                            return;
                        }
                        let matches = install.plan() == Some(plan);
                        let current = current_session();
                        if st.quitting
                            || !screen_available()
                            || !permits_restart(target, matches, current, phase, local_activity)
                        {
                            match local_activity {
                                crate::core::countdown::Activity::Busy => {
                                    st.fail("有任务正在进行，已取消重启")
                                }
                                crate::core::countdown::Activity::Unknown => {
                                    st.fail("无法确认任务状态，已取消重启")
                                }
                                crate::core::countdown::Activity::Idle => {
                                    st.fail("Codex 状态已变化，已取消重启")
                                }
                            }
                            return;
                        }
                        let Some(running) = find_chatgpt_app() else {
                            st.fail("Codex 状态已变化，已取消重启");
                            return;
                        };
                        if running.processIdentifier() != target.pid
                            || process_start(target.pid) != Some(target.since)
                        {
                            st.fail("Codex 状态已变化，已取消重启");
                            return;
                        }
                        st.countdown.postpone(target);
                        st.update_status(if plan.is_update() {
                            "正在等待 Codex 安装更新…"
                        } else {
                            "正在重启 Codex…"
                        });
                        st.refresh_header_button(false);
                        running
                    };
                    if running.terminate() {
                        d.wait_for_exit(target.pid, Some(target.since), plan, 0);
                    } else {
                        d.ivars().state.borrow_mut().fail("Codex 未能退出");
                    }
                });
            });
        });
    }

    fn wait_for_exit(&self, old_pid: i32, old_since: Option<i64>, plan: UpdatePlan, seconds: u32) {
        {
            let st = self.ivars().state.borrow();
            if st.quitting || !st.pending {
                return;
            }
        }
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(if seconds == 0 { 0 } else { 1 }));
            let install = SparkleState::read_default();
            let lock_held = is_codex_singleton_lock_held();
            run_on_main(move || {
                with_delegate(|d| {
                    let decision = {
                        let mut st = d.ivars().state.borrow_mut();
                        if st.quitting || !st.pending {
                            return;
                        }
                        st.cached_install = Some(install);
                        st.last_install_check = Some(Instant::now());
                        let same = is_target_alive(old_pid, old_since);
                        let other = find_chatgpt_app()
                            .is_some_and(|a| a.processIdentifier() != old_pid || !same);
                        let dec =
                            plan_decide(plan, &install, same || lock_held, other, st.bridge.is_some());
                        (dec, same || lock_held)
                    };
                    match decision.0 {
                        PlanDecision::Launch => d.launch_bridge(),
                        PlanDecision::YieldToApp => {
                            let mut st = d.ivars().state.borrow_mut();
                            st.pending = false;
                            st.reflect_desktop();
                        }
                        PlanDecision::Stop => {
                            d.ivars().state.borrow_mut().fail("Codex 版本已变更，已取消启动");
                        }
                        PlanDecision::Wait => {
                            if seconds >= 30 {
                                d.ivars().state.borrow_mut().fail(if decision.1 {
                                    "Codex 尚未退出"
                                } else {
                                    "尚未确认更新完成，已取消自动打开"
                                });
                            } else {
                                d.wait_for_exit(old_pid, old_since, plan, seconds + 1);
                            }
                        }
                    }
                });
            });
        });
    }

    fn attach_connected_bridge(&self, pid: i32, port: u16, ws_path: String) -> bool {
        let alive = Arc::new(AtomicBool::new(true));
        let controller = match BridgeController::start(
            port,
            ws_path,
            move |status, missing| {
                run_on_main(move || {
                    with_delegate(|d| {
                        let mut st = d.ivars().state.borrow_mut();
                        if let Some(b) = st.bridge.as_mut() {
                            if b.pid != pid {
                                return;
                            }
                            b.last_status = Some((status, missing));
                        } else {
                            return;
                        }
                        if !st.pending && !st.watcher_error {
                            st.render_bridge_status(status, missing);
                        }
                    });
                });
            },
            move || {
                run_on_main(move || {
                    with_delegate(|d| d.reap_dead_bridge(Some(pid)));
                });
            },
        ) {
            Ok(c) => c,
            Err(err) => {
                log_line(&format!("attach cdp bridge failed (pid={pid}, port={port}): {err}"));
                return false;
            }
        };
        {
            let mut st = self.ivars().state.borrow_mut();
            st.bare_pid = None;
            st.observed_pid = Some(pid);
            st.bridge = Some(BridgeState {
                controller,
                pid,
                ready: false,
                last_status: None,
                alive: Arc::clone(&alive),
            });
            st.update_status("等待侧栏加载项目");
            st.refresh_header_button(false);
        }
        if let Some(since) = process_start(pid) {
            let st = self.ivars().state.borrow();
            if let Some(w) = &st.watcher {
                w.update_since(since);
            }
        }
        self.watch_bridge_exit(pid, alive);
        self.wait_for_sidebar(pid);
        true
    }

    fn try_attach_existing(&self) {
        let pid = {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting || st.pending || st.attaching || st.bridge.is_some() {
                return;
            }
            let Some(app) = find_chatgpt_app() else {
                st.bare_pid = None;
                return;
            };
            let pid = app.processIdentifier();
            if st.bare_pid == Some(pid) {
                return;
            }
            st.attaching = true;
            pid
        };
        thread::spawn(move || {
            if !process_has_debug_port(pid) {
                run_on_main(move || {
                    with_delegate(|d| {
                        let mut st = d.ivars().state.borrow_mut();
                        st.attaching = false;
                        if find_chatgpt_app().map(|a| a.processIdentifier()) == Some(pid) {
                            st.bare_pid = Some(pid);
                        }
                        st.reflect_desktop();
                    });
                });
                return;
            }
            let mut found = None;
            for _ in 0..10 {
                if let Some((port, ws_path)) = default_port_file().and_then(|p| read_port_file(&p))
                {
                    found = Some((port, ws_path));
                    break;
                }
                thread::sleep(Duration::from_millis(300));
            }
            run_on_main(move || {
                with_delegate(|d| {
                    let proceed = {
                        let mut st = d.ivars().state.borrow_mut();
                        st.attaching = false;
                        !st.quitting
                            && !st.pending
                            && st.bridge.is_none()
                            && find_chatgpt_app().map(|a| a.processIdentifier()) == Some(pid)
                    };
                    if !proceed {
                        return;
                    }
                    let attached = match found {
                        Some((port, ws_path)) => d.attach_connected_bridge(pid, port, ws_path),
                        None => false,
                    };
                    if !attached {
                        let mut st = d.ivars().state.borrow_mut();
                        st.bare_pid = Some(pid);
                        st.reflect_desktop();
                    }
                });
            });
        });
    }

    fn launch_bridge(&self) {
        {
            let mut st = self.ivars().state.borrow_mut();
            if st.quitting || st.bridge.is_some() || find_chatgpt_app().is_some() {
                st.pending = false;
                st.reflect_desktop();
                return;
            }
            st.pending = true;
            st.bare_pid = None;
            st.update_status("正在启动 Codex…");
            st.refresh_header_button(false);
        }
        thread::spawn(|| {
            if let Some(pf) = default_port_file() {
                let _ = fs::remove_file(&pf);
            }
            if let Err(err) = launch_chatgpt(None) {
                log_line(&format!("launch chatgpt failed: {err}"));
                run_on_main(|| {
                    with_delegate(|d| {
                        let mut st = d.ivars().state.borrow_mut();
                        st.pending_open_url = None;
                        st.fail("启动失败");
                    });
                });
                return;
            }

            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                if let Some((port, ws_path)) = default_port_file().and_then(|p| read_port_file(&p))
                {
                    let (tx, rx) = mpsc::sync_channel::<i8>(1);
                    run_on_main(move || {
                        with_delegate(|d| {
                            let (quitting, has_bridge, pid_opt) = {
                                let st = d.ivars().state.borrow();
                                (
                                    st.quitting,
                                    st.bridge.is_some(),
                                    find_chatgpt_app().map(|a| a.processIdentifier()),
                                )
                            };
                            if quitting || has_bridge {
                                let _ = tx.send(1);
                                return;
                            }
                            let Some(pid) = pid_opt else {
                                let _ = tx.send(0);
                                return;
                            };
                            if d.attach_connected_bridge(pid, port, ws_path) {
                                let mut st = d.ivars().state.borrow_mut();
                                st.pending = false;
                                st.refresh_header_button(false);
                                let _ = tx.send(1);
                            } else {
                                let _ = tx.send(0);
                            }
                        });
                    });
                    match rx.recv_timeout(Duration::from_secs(5)) {
                        Ok(1) => return,
                        Ok(_) | Err(_) => {}
                    }
                }
                thread::sleep(Duration::from_millis(250));
            }

            run_on_main(|| {
                with_delegate(|d| {
                    let mut st = d.ivars().state.borrow_mut();
                    if !st.quitting && st.bridge.is_none() {
                        st.pending_open_url = None;
                        st.fail("连接侧栏超时");
                    } else {
                        st.pending = false;
                        st.refresh_header_button(false);
                    }
                });
            });
        });
    }

    fn reap_dead_bridge(&self, expected_pid: Option<i32>) {
        let old = {
            let mut st = self.ivars().state.borrow_mut();
            let should_take = st.bridge.as_ref().is_some_and(|b| match expected_pid {
                Some(pid) => b.pid == pid,
                None => process_start(b.pid).is_none(),
            });
            if should_take {
                st.bridge.take()
            } else {
                None
            }
        };
        if let Some(b) = old {
            b.alive.store(false, Ordering::SeqCst);
            b.controller.stop();
            let mut st = self.ivars().state.borrow_mut();
            if !st.pending && !st.quitting {
                st.observed_pid = None;
                st.reflect_desktop();
            }
        }
    }

    fn watch_bridge_exit(&self, pid: i32, alive: Arc<AtomicBool>) {
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_secs(1));
                if !alive.load(Ordering::SeqCst) {
                    return;
                }
                if process_start(pid).is_none() {
                    run_on_main(move || {
                        with_delegate(|d| d.reap_dead_bridge(Some(pid)));
                    });
                    return;
                }
            }
        });
    }

    fn wait_for_sidebar(&self, pid: i32) {
        let still_ours = {
            let st = self.ivars().state.borrow();
            !st.quitting && st.bridge.as_ref().is_some_and(|b| b.pid == pid)
        };
        if !still_ours {
            return;
        }
        let target = current_session().filter(|s| s.pid == pid);
        let Some(target) = target else {
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(1));
                run_on_main(move || {
                    with_delegate(|d| d.wait_for_sidebar(pid));
                });
            });
            return;
        };
        thread::spawn(move || {
            let phase = desktop_phase(target);
            run_on_main(move || {
                with_delegate(|d| {
                    match phase {
                        DesktopPhase::Ready => {
                            let open_url = {
                                let mut st = d.ivars().state.borrow_mut();
                                if st.quitting || st.bridge.as_ref().is_none_or(|b| b.pid != pid) {
                                    return;
                                }
                                if let Some(w) = &st.watcher {
                                    w.update_since(target.since);
                                }
                                if let Some(b) = st.bridge.as_mut() {
                                    b.ready = true;
                                    b.controller.mark_ready();
                                }
                                if let Some(snap) = st.latest_snapshot.clone() {
                                    st.push_snapshot_to_bridge(&snap);
                                }
                                st.pending_open_url.take()
                            };
                            if let Some(url) = open_url {
                                open_url_in_chatgpt(&url, || {
                                    run_on_main(|| {
                                        with_delegate(|d2| {
                                            d2.ivars().state.borrow().update_status("打开会话失败");
                                        });
                                    });
                                });
                            }
                        }
                        DesktopPhase::Updating => {
                            let st = d.ivars().state.borrow();
                            if st.bridge.as_ref().is_some_and(|b| b.pid == pid) {
                                st.update_status("ChatGPT 正在更新");
                            }
                        }
                        DesktopPhase::Starting => {
                            thread::spawn(move || {
                                thread::sleep(Duration::from_secs(1));
                                run_on_main(move || {
                                    with_delegate(|d2| d2.wait_for_sidebar(pid));
                                });
                            });
                        }
                    }
                });
            });
        });
    }
}

static SIGTERM_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn sigterm_handler(_sig: libc::c_int) {
    let fd = SIGTERM_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = 1;
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast::<c_void>(), 1);
        }
    }
}

fn install_sigterm_handler() {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    unsafe {
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        SIGTERM_WRITE_FD.store(fds[1], Ordering::Release);
        libc::signal(libc::SIGTERM, sigterm_handler as *const () as libc::sighandler_t);
    }
    let read_fd = fds[0];
    thread::Builder::new()
        .name("sigterm-listener".to_string())
        .spawn(move || {
            let mut byte = [0u8; 1];
            loop {
                let n = unsafe {
                    libc::read(read_fd, byte.as_mut_ptr().cast::<c_void>(), 1)
                };
                if n > 0 {
                    run_on_main(|| {
                        with_delegate(|d| {
                            let app = NSApplication::sharedApplication(d.mtm());
                            app.terminate(None);
                        });
                    });
                    break;
                }
                if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            unsafe {
                libc::close(read_fd);
            }
        })
        .ok();
}

pub fn run_app() {
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        log_line(&format!("panic at {loc}: {msg}"));
    }));
    let _instance_lock = match SingleInstanceLock::try_acquire_default() {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => {
            log_line("another instance is already running; exiting");
            return;
        }
        Err(err) => {
            log_line(&format!("single-instance lock warning: {err}"));
            None
        }
    };
    install_sigterm_handler();
    let mtm = MainThreadMarker::new().expect("UI must start on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let mode = load_mode_pref();
    let state = Rc::new(RefCell::new(AppState {
        mtm,
        status_item: None,
        menu: None,
        header: None,
        recent_header: None,
        session_rows: Vec::new(),
        displayed_sessions: Vec::new(),
        mode_rows: Vec::new(),
        autostart_row: None,
        update_row: None,
        checking_update: false,
        installing_update: false,
        available_update: None,
        last_auto_check_poll: None,
        mode,
        menu_open: false,
        watcher: None,
        latest_snapshot: None,
        watcher_error: false,
        bridge: None,
        pending_open_url: None,
        observed_pid: None,
        attaching: false,
        bare_pid: None,
        cached_install: None,
        last_install_check: None,
        refreshing_install: false,
        pending: false,
        checking_idle: false,
        quitting: false,
        countdown: RestartCountdown::default(),
        notice: None,
        timer: None,
    }));

    let delegate = mtm.alloc::<ProjectMenuDelegate>().set_ivars(DelegateIvars { state });
    let delegate: Retained<ProjectMenuDelegate> = unsafe { msg_send![super(delegate), init] };
    GLOBAL_DELEGATE.with(|cell| {
        *cell.borrow_mut() = Some(delegate.clone());
    });
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
}
