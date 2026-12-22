use crate::ffi::{
    CFRelease, class_addMethod, make_nsstring, nsstring_to_rust, objc_allocateClassPair,
    objc_registerClassPair,
};
use crate::mouse::ffi::{
    CFArrayGetCount, CFArrayGetValueAtIndex, CFDictionaryGetValue, CFNumberGetValue, CGRectFFI,
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, K_CF_NUMBER_FLOAT64_TYPE,
    K_CF_NUMBER_INT_TYPE, K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
    K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer,
    kCGWindowOwnerPID,
};
use crate::mouse::{
    device::DeviceKey,
    resolve::{self, ResolvedScroll},
};
use crate::{log_debug, log_info};
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyObject, Sel};
use objc2::{class, msg_send, sel};
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const ACTIVATION_POLICY_PROHIBITED: isize = 2;
const PID_MAP_MAX: usize = 512;
const MAX_WINDOW_LAYER: i32 = 20;
const POST_SWITCH_SETTLE_FIRST: Duration = Duration::from_millis(150);
const POST_SWITCH_SETTLE_SECOND: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct AppIdentity {
    pub(crate) bundle_id: Option<String>,
    pub(crate) localized_name: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedApp {
    identity: AppIdentity,
    activation_policy: isize,
}

#[derive(Debug, Clone)]
struct WindowRect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    identity: AppIdentity,
    scroll: crate::mouse::resolve::ResolvedScroll,
}

const SNAPSHOT_REFRESH: Duration = Duration::from_millis(125);

struct WindowSnapshot {
    windows: Vec<WindowRect>,
    epoch: u64,
    config_gen: u64,
    refresh_due: Instant,
    last_hit: Option<(f64, f64, Option<usize>)>,
}

impl WindowSnapshot {
    fn new(windows: Vec<WindowRect>, epoch: u64, config_gen: u64) -> Self {
        Self {
            windows,
            epoch,
            config_gen,
            refresh_due: Instant::now() + SNAPSHOT_REFRESH,
            last_hit: None,
        }
    }

    fn lookup(
        &mut self,
        epoch: u64,
        config_gen: u64,
        x: f64,
        y: f64,
        now: Instant,
    ) -> (Option<&WindowRect>, bool) {
        if self.epoch != epoch || self.config_gen != config_gen {
            return (None, true);
        }
        // Refresh only during use. Keep serving the current snapshot until
        // the background worker can observe a move or z-order change.
        let refresh = now >= self.refresh_due;
        if refresh {
            self.refresh_due = now + SNAPSHOT_REFRESH;
        }
        let hit = if let Some((px, py, index)) = self.last_hit
            && (px, py) == (x, y)
        {
            index
        } else {
            let index = self
                .windows
                .iter()
                .position(|r| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1);
            self.last_hit = Some((x, y, index));
            index
        };
        (hit.map(|i| &self.windows[i]), refresh)
    }
}

struct SnapSignalState {
    immediate: bool,
    next_due: Option<Instant>,
    follow_up_due: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapWaitAction {
    RunNow,
    WaitFor(Duration),
    WaitForever,
}

impl SnapSignalState {
    const fn new() -> Self {
        Self {
            immediate: false,
            next_due: None,
            follow_up_due: None,
        }
    }

    fn request_immediate(&mut self) -> bool {
        let notify = !self.immediate;
        self.immediate = true;
        notify
    }

    fn request_post_switch(&mut self, now: Instant) {
        self.immediate = true;
        self.next_due = Some(now + POST_SWITCH_SETTLE_FIRST);
        self.follow_up_due = Some(now + POST_SWITCH_SETTLE_SECOND);
    }

    fn poll_action(&mut self, now: Instant) -> SnapWaitAction {
        if self.immediate {
            self.immediate = false;
            return SnapWaitAction::RunNow;
        }
        if let Some(due) = self.next_due {
            if now >= due {
                self.next_due = self.follow_up_due.take();
                return SnapWaitAction::RunNow;
            }
            return SnapWaitAction::WaitFor(due.saturating_duration_since(now));
        }
        SnapWaitAction::WaitForever
    }
}

struct Active {
    identity: Option<AppIdentity>,
    scroll: ResolvedScroll,
}

static ACTIVE: LazyLock<Mutex<Active>> = LazyLock::new(|| {
    Mutex::new(Active {
        identity: None,
        scroll: resolve::resolve_scroll_for_app(None),
    })
});
static ACTIVE_REVISION: AtomicU64 = AtomicU64::new(1);
thread_local! {
    static LAST_SCROLL: Cell<Option<(u64,Option<DeviceKey>,ResolvedScroll)>> = const { Cell::new(None) };
}
static PID_MAP: LazyLock<Mutex<HashMap<i32, CachedApp>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static APP_EPOCH: AtomicU64 = AtomicU64::new(1);
static NEED_WINDOW_SNAPSHOT: AtomicBool = AtomicBool::new(false);
static WINDOW_SNAPSHOT: LazyLock<Mutex<WindowSnapshot>> =
    LazyLock::new(|| Mutex::new(WindowSnapshot::new(Vec::new(), 0, 0)));
static SNAP_SIGNAL: Mutex<SnapSignalState> = Mutex::new(SnapSignalState::new());
static SNAP_CV: Condvar = Condvar::new();
static SNAP_WORKER: OnceLock<()> = OnceLock::new();

pub(crate) fn needs_cursor_window_lookup() -> bool {
    NEED_WINDOW_SNAPSHOT.load(Ordering::Acquire)
}

fn update_need_window_snapshot() -> bool {
    let needed = {
        let map = PID_MAP.lock().unwrap();
        resolve::any_matches_per_app_profile(map.values().map(|c| &c.identity))
    };
    let previous = NEED_WINDOW_SNAPSHOT.swap(needed, Ordering::AcqRel);
    if previous && !needed {
        *SNAP_SIGNAL.lock().unwrap() = SnapSignalState::new();
        SNAP_CV.notify_one();
        *WINDOW_SNAPSHOT.lock().unwrap() = WindowSnapshot::new(Vec::new(), 0, 0);
    }
    needed
}

pub(crate) fn active_identity() -> Option<AppIdentity> {
    ACTIVE.lock().unwrap().identity.clone()
}

pub(crate) fn active_scroll_for(device: Option<DeviceKey>) -> ResolvedScroll {
    let revision = ACTIVE_REVISION.load(Ordering::Acquire);
    LAST_SCROLL.with(|cell| {
        if let Some((version, key, scroll)) = cell.get()
            && (version, key) == (revision, device)
        {
            return scroll;
        }
        let scroll = match device {
            Some(_) => resolve::resolve(device, active_identity()).scroll(),
            None => ACTIVE.lock().unwrap().scroll,
        };
        cell.set(Some((revision, device, scroll)));
        scroll
    })
}

pub(crate) fn refresh_scroll_cache() {
    {
        let mut active = ACTIVE.lock().unwrap();
        active.scroll = resolve::resolve_scroll_for_app(active.identity.as_ref());
        ACTIVE_REVISION.fetch_add(1, Ordering::Release);
    }
    if update_need_window_snapshot() {
        request_snapshot_refresh();
    }
}

fn set_active(identity: AppIdentity) -> bool {
    let mut active = ACTIVE.lock().unwrap();
    if active.identity.as_ref() == Some(&identity) {
        return false;
    }
    active.scroll = resolve::resolve_scroll_for_app(Some(&identity));
    active.identity = Some(identity);
    ACTIVE_REVISION.fetch_add(1, Ordering::Release);
    true
}

unsafe fn optional_nsstring_to_rust(ns: *mut AnyObject) -> Option<String> {
    if ns.is_null() {
        return None;
    }
    let s = unsafe { nsstring_to_rust(ns) };
    if s.is_empty() { None } else { Some(s) }
}

unsafe fn frontmost_application() -> *mut AnyObject {
    unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![workspace, frontmostApplication]
    }
}

unsafe fn app_from_notification(notification: *mut c_void) -> *mut AnyObject {
    if notification.is_null() {
        return std::ptr::null_mut();
    }

    unsafe {
        let user_info: *mut AnyObject = msg_send![notification as *mut AnyObject, userInfo];
        if user_info.is_null() {
            return std::ptr::null_mut();
        }

        let key = make_nsstring("NSWorkspaceApplicationKey");
        let app: *mut AnyObject = msg_send![user_info, objectForKey: key];
        CFRelease(key as *const c_void);
        app
    }
}

unsafe fn identity_from_running_app(app: *mut AnyObject) -> AppIdentity {
    if app.is_null() {
        return AppIdentity {
            bundle_id: None,
            localized_name: None,
        };
    }
    unsafe {
        let bundle: *mut AnyObject = msg_send![app, bundleIdentifier];
        let name: *mut AnyObject = msg_send![app, localizedName];
        AppIdentity {
            bundle_id: optional_nsstring_to_rust(bundle),
            localized_name: optional_nsstring_to_rust(name),
        }
    }
}

unsafe fn cached_app_from_running_app(app: *mut AnyObject) -> CachedApp {
    unsafe {
        let activation_policy: isize = if app.is_null() {
            ACTIVATION_POLICY_PROHIBITED
        } else {
            msg_send![app, activationPolicy]
        };
        CachedApp {
            identity: identity_from_running_app(app),
            activation_policy,
        }
    }
}

fn should_include_window(
    layer: i32,
    alpha: f64,
    width: f64,
    height: f64,
    app: Option<&CachedApp>,
) -> bool {
    if !(0..MAX_WINDOW_LAYER).contains(&layer) {
        return false;
    }
    if !alpha.is_finite() || alpha <= 0.0 {
        return false;
    }
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return false;
    }
    let Some(app) = app else {
        return false;
    };

    if app.activation_policy == ACTIVATION_POLICY_PROHIBITED {
        return false;
    }
    if app.identity.bundle_id.as_deref() == Some("com.apple.dock") {
        return false;
    }
    if app.identity.bundle_id.is_none() && app.identity.localized_name.is_none() {
        return false;
    }
    true
}

unsafe fn lookup_or_query_pid(pid: i32) -> Option<CachedApp> {
    if pid <= 0 {
        return None;
    }
    if let Some(hit) = PID_MAP.lock().unwrap().get(&pid).cloned() {
        return Some(hit);
    }
    let app: *mut AnyObject = msg_send![
        class!(NSRunningApplication),
        runningApplicationWithProcessIdentifier: pid
    ];
    let entry = unsafe { cached_app_from_running_app(app) };
    let mut map = PID_MAP.lock().unwrap();
    if map.len() >= PID_MAP_MAX && !map.contains_key(&pid) {
        map.retain(|_, v| v.activation_policy != ACTIVATION_POLICY_PROHIBITED);
        if map.len() >= PID_MAP_MAX {
            map.clear();
        }
    }
    map.insert(pid, entry.clone());
    Some(entry)
}

unsafe fn capture_window_rects() -> Vec<WindowRect> {
    unsafe {
        let list = CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        );
        if list.is_null() {
            return Vec::new();
        }
        let count = CFArrayGetCount(list);
        let mut windows = Vec::with_capacity(count.max(0) as usize);
        for i in 0..count {
            let w = CFArrayGetValueAtIndex(list, i);
            if w.is_null() {
                continue;
            }
            let Some(layer) = read_dict_int(w, kCGWindowLayer) else {
                continue;
            };
            if !(0..MAX_WINDOW_LAYER).contains(&layer) {
                continue;
            }
            let alpha = read_dict_f64(w, kCGWindowAlpha).unwrap_or(1.0);
            if !alpha.is_finite() || alpha <= 0.0 {
                continue;
            }
            let bounds_dict = CFDictionaryGetValue(w, kCGWindowBounds);
            if bounds_dict.is_null() {
                continue;
            }
            let mut rect = CGRectFFI::default();
            if !CGRectMakeWithDictionaryRepresentation(bounds_dict, &mut rect) {
                continue;
            }
            if !rect.origin.x.is_finite()
                || !rect.origin.y.is_finite()
                || !rect.size.width.is_finite()
                || !rect.size.height.is_finite()
                || rect.size.width <= 0.0
                || rect.size.height <= 0.0
            {
                continue;
            }
            let Some(pid) = read_dict_int(w, kCGWindowOwnerPID) else {
                continue;
            };
            let cached = lookup_or_query_pid(pid);
            if !should_include_window(
                layer,
                alpha,
                rect.size.width,
                rect.size.height,
                cached.as_ref(),
            ) {
                continue;
            }
            if let Some(cached) = cached {
                let scroll = crate::mouse::resolve::resolve_scroll_for_app(Some(&cached.identity));
                windows.push(WindowRect {
                    x0: rect.origin.x,
                    y0: rect.origin.y,
                    x1: rect.origin.x + rect.size.width,
                    y1: rect.origin.y + rect.size.height,
                    identity: cached.identity,
                    scroll,
                });
            }
        }
        CFRelease(list);
        windows
    }
}

fn ensure_snap_worker() {
    SNAP_WORKER.get_or_init(|| {
        std::thread::Builder::new()
            .name("window-snap".into())
            .spawn(|| {
                loop {
                    let mut signal = SNAP_SIGNAL.lock().unwrap();
                    loop {
                        match signal.poll_action(Instant::now()) {
                            SnapWaitAction::RunNow => break,
                            SnapWaitAction::WaitFor(dur) => {
                                let (s, _) = SNAP_CV.wait_timeout(signal, dur).unwrap();
                                signal = s;
                            }
                            SnapWaitAction::WaitForever => {
                                signal = SNAP_CV.wait(signal).unwrap();
                            }
                        }
                    }
                    drop(signal);

                    if !needs_cursor_window_lookup() {
                        continue;
                    }
                    let epoch = APP_EPOCH.load(Ordering::Acquire);
                    let generation = resolve::config_generation();
                    let windows = autoreleasepool(|_| unsafe { capture_window_rects() });
                    let mut snap = WINDOW_SNAPSHOT.lock().unwrap();
                    if !needs_cursor_window_lookup()
                        || APP_EPOCH.load(Ordering::Acquire) != epoch
                        || resolve::config_generation() != generation
                    {
                        // The newer activation/reload has already requested a refresh.
                        continue;
                    }
                    let old = std::mem::replace(
                        &mut *snap,
                        WindowSnapshot::new(windows, epoch, generation),
                    );
                    drop(snap);
                    drop(old);
                }
            })
            .expect("failed to spawn window-snap worker thread");
    });
}

fn request_snapshot_refresh() {
    if !NEED_WINDOW_SNAPSHOT.load(Ordering::Acquire) {
        return;
    }
    ensure_snap_worker();
    let mut signal = SNAP_SIGNAL.lock().unwrap();
    if signal.request_immediate() {
        SNAP_CV.notify_one();
    }
}

fn request_post_switch_snapshot() {
    if !NEED_WINDOW_SNAPSHOT.load(Ordering::Acquire) {
        return;
    }
    ensure_snap_worker();
    let mut signal = SNAP_SIGNAL.lock().unwrap();
    signal.request_post_switch(Instant::now());
    SNAP_CV.notify_one();
}

fn window_at_point<T>(x: f64, y: f64, select: impl FnOnce(&WindowRect) -> T) -> Option<T> {
    if !needs_cursor_window_lookup() {
        return None;
    }
    let (hit, refresh) = {
        let mut snap = WINDOW_SNAPSHOT.lock().unwrap();
        let (window, refresh) = snap.lookup(
            APP_EPOCH.load(Ordering::Acquire),
            resolve::config_generation(),
            x,
            y,
            Instant::now(),
        );
        (window.map(select), refresh)
    };
    if refresh {
        request_snapshot_refresh();
    }
    hit
}

pub(crate) fn identity_at_point(x: f64, y: f64) -> Option<AppIdentity> {
    window_at_point(x, y, |window| window.identity.clone())
}

pub(crate) fn scroll_at_point_or_active(x: f64, y: f64) -> ResolvedScroll {
    window_at_point(x, y, |window| window.scroll).unwrap_or_else(|| active_scroll_for(None))
}

unsafe fn seed_pid_map() {
    autoreleasepool(|_| unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let apps: *mut AnyObject = msg_send![workspace, runningApplications];
        if apps.is_null() {
            return;
        }
        let count = CFArrayGetCount(apps as *const c_void);
        let mut entries = Vec::with_capacity(count.max(0) as usize);
        for i in 0..count {
            let app = CFArrayGetValueAtIndex(apps as *const c_void, i) as *mut AnyObject;
            if app.is_null() {
                continue;
            }
            let pid: i32 = msg_send![app, processIdentifier];
            if pid > 0 {
                entries.push((pid, cached_app_from_running_app(app)));
            }
        }
        let mut map = PID_MAP.lock().unwrap();
        for (pid, entry) in entries {
            map.insert(pid, entry);
        }
    });
    update_need_window_snapshot();
}

unsafe fn read_dict_int(dict: *const c_void, key: *const c_void) -> Option<i32> {
    unsafe {
        let value = CFDictionaryGetValue(dict, key);
        if value.is_null() {
            return None;
        }
        let mut out: i32 = 0;
        if CFNumberGetValue(
            value,
            K_CF_NUMBER_INT_TYPE,
            &mut out as *mut i32 as *mut c_void,
        ) {
            Some(out)
        } else {
            None
        }
    }
}

unsafe fn read_dict_f64(dict: *const c_void, key: *const c_void) -> Option<f64> {
    unsafe {
        let value = CFDictionaryGetValue(dict, key);
        if value.is_null() {
            return None;
        }
        let mut out: f64 = 0.0;
        if CFNumberGetValue(
            value,
            K_CF_NUMBER_FLOAT64_TYPE,
            &mut out as *mut f64 as *mut c_void,
        ) {
            Some(out)
        } else {
            None
        }
    }
}

unsafe fn refresh_from_frontmost() -> AppIdentity {
    unsafe { identity_from_running_app(frontmost_application()) }
}

struct ObserverTarget(Mutex<Option<*mut AnyObject>>);
unsafe impl Send for ObserverTarget {}
unsafe impl Sync for ObserverTarget {}

static OBSERVER_TARGET: OnceLock<ObserverTarget> = OnceLock::new();

fn observer_target() -> &'static Mutex<Option<*mut AnyObject>> {
    &OBSERVER_TARGET
        .get_or_init(|| ObserverTarget(Mutex::new(None)))
        .0
}

extern "C" fn handle_app_activation(_self: *mut c_void, _cmd: Sel, notification: *mut c_void) {
    let (cached, pid) = unsafe {
        let app = app_from_notification(notification);
        if app.is_null() {
            let f = frontmost_application();
            let pid: i32 = if f.is_null() {
                0
            } else {
                msg_send![f, processIdentifier]
            };
            (cached_app_from_running_app(f), pid)
        } else {
            let pid: i32 = msg_send![app, processIdentifier];
            (cached_app_from_running_app(app), pid)
        }
    };
    let identity = cached.identity.clone();
    if pid > 0 {
        PID_MAP.lock().unwrap().insert(pid, cached);
    }
    let changed = set_active(identity);
    update_need_window_snapshot();
    APP_EPOCH.fetch_add(1, Ordering::Release);
    request_post_switch_snapshot();
    if !changed {
        return;
    }
    log_debug!("[app] frontmost app changed: {:?}", active_identity());

    crate::mouse::buttons::release_all();
}

extern "C" fn handle_app_launch(_self: *mut c_void, _cmd: Sel, notification: *mut c_void) {
    let entry = unsafe {
        let app = app_from_notification(notification);
        if app.is_null() {
            None
        } else {
            let pid: i32 = msg_send![app, processIdentifier];
            if pid > 0 {
                Some((pid, cached_app_from_running_app(app)))
            } else {
                None
            }
        }
    };
    if let Some((pid, cached)) = entry {
        PID_MAP.lock().unwrap().insert(pid, cached);
    }
    update_need_window_snapshot();
    APP_EPOCH.fetch_add(1, Ordering::Release);
    request_post_switch_snapshot();
}

extern "C" fn handle_app_terminate(_self: *mut c_void, _cmd: Sel, notification: *mut c_void) {
    let term_pid = unsafe {
        let app = app_from_notification(notification);
        if app.is_null() {
            0
        } else {
            msg_send![app, processIdentifier]
        }
    };
    if term_pid > 0 {
        PID_MAP.lock().unwrap().remove(&term_pid);
    }
    update_need_window_snapshot();
    APP_EPOCH.fetch_add(1, Ordering::Release);
    request_post_switch_snapshot();
}

unsafe fn install_observer() {
    if observer_target().lock().unwrap().is_some() {
        return;
    }

    unsafe {
        let class_name = CString::new("MouseControlAppObserver").unwrap();
        let superclass: *const objc2::runtime::AnyClass = class!(NSObject);
        let cls = objc_allocateClassPair(superclass as *mut AnyObject, class_name.as_ptr(), 0);
        if cls.is_null() {
            log_info!("[app] failed to allocate observer class");
            return;
        }
        let types = CString::new("v@:@").unwrap();
        class_addMethod(
            cls,
            sel!(handleWorkspaceDidActivateApplication:),
            handle_app_activation as *mut c_void,
            types.as_ptr(),
        );
        class_addMethod(
            cls,
            sel!(handleWorkspaceDidLaunchApplication:),
            handle_app_launch as *mut c_void,
            types.as_ptr(),
        );
        class_addMethod(
            cls,
            sel!(handleWorkspaceDidTerminateApplication:),
            handle_app_terminate as *mut c_void,
            types.as_ptr(),
        );
        objc_registerClassPair(cls);

        let target: *mut AnyObject = msg_send![cls as *const AnyObject, new];
        if target.is_null() {
            log_info!("[app] failed to create observer target");
            return;
        }
        let _: *mut AnyObject = msg_send![target, retain];
        *observer_target().lock().unwrap() = Some(target);

        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let center: *mut AnyObject = msg_send![workspace, notificationCenter];
        for (notif_name, selector) in [
            (
                "NSWorkspaceDidActivateApplicationNotification",
                sel!(handleWorkspaceDidActivateApplication:),
            ),
            (
                "NSWorkspaceDidLaunchApplicationNotification",
                sel!(handleWorkspaceDidLaunchApplication:),
            ),
            (
                "NSWorkspaceDidTerminateApplicationNotification",
                sel!(handleWorkspaceDidTerminateApplication:),
            ),
        ] {
            let notification_name = make_nsstring(notif_name);
            let _: () = msg_send![
                center,
                addObserver: target,
                selector: selector,
                name: notification_name,
                object: std::ptr::null::<AnyObject>()
            ];
            CFRelease(notification_name as *const c_void);
        }
    }
    log_info!("[app] active-app notification observer installed.");
}

pub(crate) fn start_monitor() {
    unsafe {
        seed_pid_map();
        let initial = refresh_from_frontmost();
        set_active(initial);
        install_observer();
    }
    request_snapshot_refresh();
    log_debug!("[app] active-app monitor started: {:?}", active_identity());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached(bundle: Option<&str>, name: Option<&str>, policy: isize) -> CachedApp {
        CachedApp {
            identity: AppIdentity {
                bundle_id: bundle.map(str::to_string),
                localized_name: name.map(str::to_string),
            },
            activation_policy: policy,
        }
    }

    #[test]
    fn window_filter_excludes_overlays_dock_transparent_and_empty_bounds() {
        let cua = cached(Some("com.trycua.driver"), Some("Cua Driver"), 2);
        assert!(!should_include_window(0, 1.0, 2752.0, 1152.0, Some(&cua)));

        let ghostty = cached(Some("com.mitchellh.ghostty"), Some("Ghostty"), 0);
        assert!(should_include_window(0, 1.0, 1200.0, 800.0, Some(&ghostty)));
        assert!(!should_include_window(
            0,
            0.0,
            1200.0,
            800.0,
            Some(&ghostty)
        ));
        assert!(!should_include_window(0, 1.0, 0.0, 0.0, Some(&ghostty)));
        assert!(!should_include_window(
            -2_147_483_603,
            1.0,
            1200.0,
            800.0,
            Some(&ghostty)
        ));

        let popover = cached(Some("com.mowglii.ItsycalApp"), Some("Itsycal"), 1);
        assert!(should_include_window(3, 1.0, 320.0, 400.0, Some(&popover)));

        let dock = cached(Some("com.apple.dock"), Some("Dock"), 1);
        assert!(!should_include_window(20, 1.0, 2752.0, 1152.0, Some(&dock)));
        assert!(!should_include_window(0, 1.0, 2752.0, 1152.0, Some(&dock)));

        let unnamed = cached(None, None, 0);
        assert!(!should_include_window(0, 1.0, 400.0, 300.0, Some(&unnamed)));
        assert!(!should_include_window(0, 1.0, 400.0, 300.0, None));
    }

    #[test]
    fn lookup_window_identity_respects_epoch_config_gen_and_z_order() {
        let front = AppIdentity {
            bundle_id: Some("com.mitchellh.ghostty".to_string()),
            localized_name: Some("Ghostty".to_string()),
        };
        let back = AppIdentity {
            bundle_id: Some("net.imput.helium".to_string()),
            localized_name: Some("Helium".to_string()),
        };
        let front_scroll = crate::mouse::resolve::ResolvedScroll {
            scroll_mode: crate::mouse::scrolling::ScrollMode::Pixel,
            line_count: 1,
            ..Default::default()
        };
        let back_scroll = crate::mouse::resolve::ResolvedScroll {
            scroll_mode: crate::mouse::scrolling::ScrollMode::Pixel,
            line_count: 3,
            ..Default::default()
        };
        let mut snap = WindowSnapshot::new(
            vec![
                WindowRect {
                    x0: 100.0,
                    y0: 100.0,
                    x1: 500.0,
                    y1: 500.0,
                    identity: front.clone(),
                    scroll: front_scroll,
                },
                WindowRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 1000.0,
                    y1: 1000.0,
                    identity: back.clone(),
                    scroll: back_scroll,
                },
            ],
            3,
            7,
        );
        let now = snap.refresh_due - SNAPSHOT_REFRESH;
        assert!(matches!(snap.lookup(4, 7, 200., 200., now), (None, true)));
        assert!(matches!(snap.lookup(3, 8, 200., 200., now), (None, true)));
        for (pos, identity, scroll) in [
            (200., &front, front_scroll),
            (200., &front, front_scroll),
            (50., &back, back_scroll),
        ] {
            let (hit, refresh) = snap.lookup(3, 7, pos, pos, now);
            let hit = hit.unwrap();
            assert!(!refresh);
            assert_eq!(&hit.identity, identity);
            assert_eq!(hit.scroll, scroll);
        }
        assert!(matches!(
            snap.lookup(3, 7, 1200., 1200., now),
            (None, false)
        ));
        let due = now + SNAPSHOT_REFRESH;
        assert!(matches!(
            snap.lookup(3, 7, 200., 200., due),
            (Some(_), true)
        ));
        assert!(matches!(
            snap.lookup(3, 7, 200., 200., due),
            (Some(_), false)
        ));
        let mut moved = WindowSnapshot::new(vec![snap.windows[1].clone()], 3, 7);
        assert_eq!(
            moved.lookup(3, 7, 200., 200., now).0.unwrap().identity,
            back
        );
    }

    #[test]
    fn snap_signal_schedules_immediate_and_two_settle_passes() {
        let t0 = Instant::now();
        let mut s = SnapSignalState::new();
        assert_eq!(s.poll_action(t0), SnapWaitAction::WaitForever);

        s.request_post_switch(t0);
        assert_eq!(s.poll_action(t0), SnapWaitAction::RunNow);
        assert_eq!(
            s.poll_action(t0 + Duration::from_millis(50)),
            SnapWaitAction::WaitFor(Duration::from_millis(100))
        );
        assert_eq!(
            s.poll_action(t0 + POST_SWITCH_SETTLE_FIRST),
            SnapWaitAction::RunNow
        );
        assert_eq!(
            s.poll_action(t0 + Duration::from_millis(200)),
            SnapWaitAction::WaitFor(Duration::from_millis(200))
        );
        assert_eq!(
            s.poll_action(t0 + POST_SWITCH_SETTLE_SECOND),
            SnapWaitAction::RunNow
        );
        assert_eq!(
            s.poll_action(t0 + POST_SWITCH_SETTLE_SECOND),
            SnapWaitAction::WaitForever
        );
    }

    #[test]
    fn synthetic_scroll_marker_matches_self_and_mos() {
        assert!(crate::mouse::ffi::is_synthetic_scroll_marker(
            crate::mouse::ffi::SYNTHETIC_MARKER
        ));
        assert!(crate::mouse::ffi::is_synthetic_scroll_marker(
            crate::mouse::ffi::MOS_SYNTHETIC_MARKER
        ));
        assert!(!crate::mouse::ffi::is_synthetic_scroll_marker(0));
    }
}
