use crate::app;
use crate::ffi::CFRelease;
use crate::mouse::buttons;
use crate::mouse::device;
use crate::mouse::ffi::{
    self, CFRunLoopGetCurrent, CGEventFlags, CGEventGetDoubleValueField, CGEventGetFlags,
    CGEventGetIntegerValueField, CGEventGetLocation, CGEventGetTimestamp, CGEventMask, CGEventRef,
    CGEventSetDoubleValueField, CGEventSetIntegerValueField, CGEventTapProxy, CGEventType,
    CLOCK_UPTIME_RAW, K_CG_EVENT_SOURCE_USER_DATA, K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
    K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2, K_CG_SCROLL_WHEEL_EVENT_FIXED_PT_DELTA_AXIS_1,
    K_CG_SCROLL_WHEEL_EVENT_FIXED_PT_DELTA_AXIS_2, K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS,
    K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1, K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2,
    MOS_SYNTHETIC_MARKER, clock_gettime_nsec_np, is_synthetic_scroll_marker, tap_location,
    tap_options, tap_placement,
};
use crate::mouse::resolve;
use crate::mouse::scrolling::{ScrollMode, ScrollUnit, compute_continuous_delta, compute_delta};
use crate::{log_debug, log_info};
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::Duration;

const K_CG_EVENT_OTHER_MOUSE_DOWN: CGEventType = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: CGEventType = 26;
const K_CG_EVENT_SCROLL_WHEEL: CGEventType = 22;

const K_CG_MOUSE_EVENT_BUTTON_NUMBER: i32 = 3;

const MAX_SANE_EVENT_AGE_NS: u64 = 10_000_000_000;
const TIMEOUT_BURST_LIMIT: usize = 5;
const TIMEOUT_WINDOW_NS: u64 = 10_000_000_000;
const REENABLE_COOLDOWN_NS: u64 = 2_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapTimeoutAction {
    ReenableNow,
    Cooldown(u64),
}

#[derive(Debug, Clone, Copy)]
struct TapTimeoutGuard {
    recent_ns: [u64; TIMEOUT_BURST_LIMIT],
    len: usize,
}

impl TapTimeoutGuard {
    const fn new() -> Self {
        Self {
            recent_ns: [0; TIMEOUT_BURST_LIMIT],
            len: 0,
        }
    }

    fn record(&mut self, now_ns: u64) -> TapTimeoutAction {
        let mut kept = 0usize;
        for i in 0..self.len {
            let ts = self.recent_ns[i];
            if now_ns >= ts && now_ns - ts <= TIMEOUT_WINDOW_NS {
                self.recent_ns[kept] = ts;
                kept += 1;
            }
        }
        self.len = kept;
        if self.len + 1 >= TIMEOUT_BURST_LIMIT {
            self.len = 0;
            return TapTimeoutAction::Cooldown(REENABLE_COOLDOWN_NS);
        }
        self.recent_ns[self.len] = now_ns;
        self.len += 1;
        TapTimeoutAction::ReenableNow
    }
}

/// Each callback edits the original event, without generating extra wheel
/// traffic. A minimum inter-arrival interval loses ticks, reversals and events
/// from the second mouse. Only reject genuinely backlogged timestamps.
fn stale_age(now: u64, timestamp: u64, limit: u64) -> Option<u64> {
    let age = now.saturating_sub(timestamp);
    (limit != 0 && timestamp != 0 && age > limit && age < MAX_SANE_EVENT_AGE_NS).then_some(age)
}

#[derive(Clone, Copy)]
struct Axis {
    lines: i32,
    points: i32,
    fixed: i32,
}

const VERTICAL: Axis = Axis {
    lines: K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
    points: K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1,
    fixed: K_CG_SCROLL_WHEEL_EVENT_FIXED_PT_DELTA_AXIS_1,
};
const HORIZONTAL: Axis = Axis {
    lines: K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2,
    points: K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2,
    fixed: K_CG_SCROLL_WHEEL_EVENT_FIXED_PT_DELTA_AXIS_2,
};

impl Axis {
    /// An output of zero means all original units were zero on this axis.
    /// Leave that axis alone on the common single-axis wheel path.
    #[inline]
    unsafe fn write(self, event: CGEventRef, value: i64, unit: ScrollUnit) {
        if value == 0 {
            return;
        }
        let (lines, points, fixed) = match unit {
            ScrollUnit::Pixel => (line_delta_from_point(value), value, value as f64 / 10.0),
            ScrollUnit::Line => (value, value.saturating_mul(10), value as f64),
        };
        unsafe {
            CGEventSetIntegerValueField(event, self.lines, lines);
            CGEventSetIntegerValueField(event, self.points, points);
            CGEventSetDoubleValueField(event, self.fixed, fixed);
        }
    }

    unsafe fn reverse(self, event: CGEventRef) {
        unsafe {
            let lines = CGEventGetIntegerValueField(event, self.lines);
            let points = CGEventGetIntegerValueField(event, self.points);
            let fixed = CGEventGetDoubleValueField(event, self.fixed);
            if lines == 0 && points == 0 && fixed == 0.0 {
                return;
            }
            CGEventSetIntegerValueField(event, self.lines, lines.saturating_neg());
            CGEventSetIntegerValueField(event, self.points, points.saturating_neg());
            CGEventSetDoubleValueField(event, self.fixed, -fixed);
        }
    }

    unsafe fn direction(self, event: CGEventRef) -> i64 {
        unsafe {
            let lines = CGEventGetIntegerValueField(event, self.lines);
            if lines != 0 {
                return lines.signum();
            }
            let points = CGEventGetIntegerValueField(event, self.points);
            if points != 0 {
                return points.signum();
            }
            let fixed = CGEventGetDoubleValueField(event, self.fixed);
            i64::from(fixed > 0.) - i64::from(fixed < 0.)
        }
    }

    unsafe fn raw_points(self, event: CGEventRef) -> i64 {
        unsafe {
            let points = CGEventGetIntegerValueField(event, self.points);
            if points != 0 {
                return points;
            }
            let lines = CGEventGetIntegerValueField(event, self.lines);
            if lines != 0 {
                return lines.saturating_mul(10);
            }
            let fixed = CGEventGetDoubleValueField(event, self.fixed);
            let rounded = (fixed * 10.).round() as i64;
            if rounded == 0 && fixed != 0. {
                fixed.signum() as i64
            } else {
                rounded
            }
        }
    }
}

unsafe fn transform_wheel(event: CGEventRef, scroll: resolve::ResolvedScroll) {
    unsafe {
        match scroll.scroll_mode {
            ScrollMode::Default => {
                if scroll.reverse_scroll {
                    VERTICAL.reverse(event);
                    HORIZONTAL.reverse(event);
                }
            }
            ScrollMode::Continuous => {
                let (dy, dx) = compute_continuous_delta(
                    VERTICAL.raw_points(event),
                    HORIZONTAL.raw_points(event),
                    scroll,
                );
                apply_scroll_in_place(event, dy, dx, ScrollUnit::Pixel);
            }
            ScrollMode::Line | ScrollMode::Pixel | ScrollMode::Discrete => {
                let (dy, dx, unit) = compute_delta(
                    VERTICAL.direction(event),
                    HORIZONTAL.direction(event),
                    scroll,
                );
                apply_scroll_in_place(event, dy.into(), dx.into(), unit);
            }
        }
    }
}

fn line_delta_from_point(point: i64) -> i64 {
    let line = point / 10;
    if point != 0 && line == 0 {
        point.signum()
    } else {
        line
    }
}

#[inline]
unsafe fn apply_scroll_in_place(event: CGEventRef, dy: i64, dx: i64, unit: ScrollUnit) {
    if dy == 0 && dx == 0 {
        return;
    }
    unsafe {
        if unit == ScrollUnit::Pixel {
            CGEventSetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS, 1);
        }
        VERTICAL.write(event, dy, unit);
        HORIZONTAL.write(event, dx, unit);
        CGEventSetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA, MOS_SYNTHETIC_MARKER);
    }
}

fn event_type_name(t: CGEventType) -> &'static str {
    match t {
        K_CG_EVENT_OTHER_MOUSE_DOWN => "other down",
        K_CG_EVENT_OTHER_MOUSE_UP => "other up",
        K_CG_EVENT_SCROLL_WHEEL => "scroll",
        _ => "other",
    }
}

fn button_name(button: i64) -> String {
    match button {
        0 => "left".to_string(),
        1 => "right".to_string(),
        2 => "middle".to_string(),
        3 => "back".to_string(),
        4 => "forward".to_string(),
        n => format!("btn{}", n),
    }
}

fn log_button_event_diag(
    event_type: CGEventType,
    event: CGEventRef,
    button: i64,
    flags: CGEventFlags,
) -> u64 {
    unsafe {
        let io = ffi::CGEventCopyIOHIDEvent(event);
        if io.is_null() {
            log_debug!(
                "[mouse] {} cg_btn={}({}) flags=0x{:x} (no iohid)",
                event_type_name(event_type),
                button,
                button_name(button),
                flags
            );
            return 0;
        }
        let hid_btn = ffi::IOHIDEventGetIntegerValue(io, ffi::K_IOHID_EVENT_FIELD_BUTTON_NUMBER);
        let hid_mask = ffi::IOHIDEventGetIntegerValue(io, ffi::K_IOHID_EVENT_FIELD_BUTTON_MASK);
        let sender = ffi::IOHIDEventGetSenderID(io);
        CFRelease(io as *const c_void);
        log_debug!(
            "[mouse] {} cg_btn={}({}) hid_btn={} hid_mask=0x{:x} sender={} flags=0x{:x}",
            event_type_name(event_type),
            button,
            button_name(button),
            hid_btn,
            hid_mask,
            sender,
            flags
        );
        sender
    }
}

thread_local! {
    static CURRENT_TAP: Cell<ffi::CFMachPortRef> = const {
        Cell::new(std::ptr::null_mut())
    };
    static TAP_TIMEOUT_GUARD: Cell<TapTimeoutGuard> = const {
        Cell::new(TapTimeoutGuard::new())
    };
    static PENDING_REENABLE_AT_NS: Cell<u64> = const {
        Cell::new(0)
    };
}

unsafe extern "C" fn mouse_event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: CGEventType,
    event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    unsafe {
        if event_type == ffi::K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == ffi::K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            buttons::release_all();
            if !CONTROLLER.stopped() {
                let tap = CURRENT_TAP.with(|c| c.get());
                if !tap.is_null() {
                    let now_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
                    let action = TAP_TIMEOUT_GUARD.with(|cell| {
                        let mut guard = cell.get();
                        let a = guard.record(now_ns);
                        cell.set(guard);
                        a
                    });
                    match action {
                        TapTimeoutAction::ReenableNow => {
                            ffi::CGEventTapEnable(tap, true);
                            log_info!(
                                "[mouse] event tap disabled by system (type=0x{:x}); re-enabled.",
                                event_type
                            );
                        }
                        TapTimeoutAction::Cooldown(cooldown_ns) => {
                            PENDING_REENABLE_AT_NS
                                .with(|c| c.set(now_ns.saturating_add(cooldown_ns)));
                            log_info!(
                                "[mouse] event tap disabled by system (type=0x{:x}); burst detected, cooling down {}ms.",
                                event_type,
                                cooldown_ns / 1_000_000
                            );
                            ffi::CFRunLoopStop(CFRunLoopGetCurrent());
                        }
                    }
                }
            }
            return event;
        }
        if event.is_null() || CONTROLLER.stopped() {
            return event;
        }

        if event_type == K_CG_EVENT_SCROLL_WHEEL {
            let continuous =
                CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS);
            if continuous != 0 {
                return event;
            }

            let user_data = CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA);
            if is_synthetic_scroll_marker(user_data) {
                return event;
            }

            let profiles = resolve::profile_info();
            if !profiles.enabled {
                return event;
            }
            let max_age = profiles.max_scroll_age_ns;
            if max_age != 0
                && let Some(age) = stale_age(
                    clock_gettime_nsec_np(CLOCK_UPTIME_RAW),
                    CGEventGetTimestamp(event),
                    max_age,
                )
            {
                log_debug!("[mouse] scroll dropped stale age={}us", age / 1000);
                return std::ptr::null_mut();
            }

            let debug_enabled = crate::logger::enabled(crate::logger::LogLevel::Debug);
            let dev_key = if debug_enabled || profiles.device_scroll {
                device::device_from_cgevent(event)
            } else {
                None
            };
            let device_scroll =
                dev_key.filter(|&device| resolve::device_matches_scroll_profile(device));
            let cursor = app::needs_cursor_window_lookup();
            let scroll = if cursor && device_scroll.is_some() {
                let loc = CGEventGetLocation(event);
                let app_key = app::identity_at_point(loc.x, loc.y).or_else(app::active_identity);
                resolve::resolve(device_scroll, app_key).scroll()
            } else if cursor {
                let loc = CGEventGetLocation(event);
                app::scroll_at_point_or_active(loc.x, loc.y)
            } else {
                app::active_scroll_for(device_scroll)
            };
            let input = debug_enabled.then(|| {
                (
                    CGEventGetIntegerValueField(event, VERTICAL.lines),
                    CGEventGetIntegerValueField(event, HORIZONTAL.lines),
                )
            });
            transform_wheel(event, scroll);
            if let Some((dy, dx)) = input {
                let loc = CGEventGetLocation(event);
                let app_key = app::identity_at_point(loc.x, loc.y).or_else(app::active_identity);
                log_debug!(
                    "[mouse] scroll dev={dev_key:?} app={app_key:?} cursor=({:.0},{:.0}) dy={dy} dx={dx} flags=0x{:x} mode={} lc={} lh={:?} reverse={} output points=({},{})",
                    loc.x,
                    loc.y,
                    CGEventGetFlags(event),
                    scroll.scroll_mode.as_str(),
                    scroll.line_count,
                    scroll.line_height,
                    scroll.reverse_scroll,
                    CGEventGetIntegerValueField(event, VERTICAL.points),
                    CGEventGetIntegerValueField(event, HORIZONTAL.points)
                );
            }
            event
        } else if event_type == K_CG_EVENT_OTHER_MOUSE_DOWN
            || event_type == K_CG_EVENT_OTHER_MOUSE_UP
        {
            let button = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER);
            let debug_enabled = crate::logger::enabled(crate::logger::LogLevel::Debug);
            let debug_sender = debug_enabled
                .then(|| log_button_event_diag(event_type, event, button, CGEventGetFlags(event)));
            let Ok(button_u32) = u32::try_from(button) else {
                return event;
            };
            if !resolve::supports_button(button_u32) {
                return event;
            }

            let id = buttons::ButtonId {
                sender: debug_sender.unwrap_or_else(|| device::sender_id(event)),
                number: button_u32,
            };
            if event_type == K_CG_EVENT_OTHER_MOUSE_UP {
                return if buttons::handle_up(id) {
                    std::ptr::null_mut()
                } else {
                    event
                };
            }
            let epoch = buttons::epoch();
            let profiles = resolve::profile_info();
            if !profiles.enabled {
                return event;
            }
            let dev_key = if profiles.per_device || debug_enabled {
                device::device_for_sender(id.sender)
            } else {
                None
            };
            let app_key = if !profiles.per_app && !debug_enabled {
                None
            } else if app::needs_cursor_window_lookup() {
                let loc = CGEventGetLocation(event);
                app::identity_at_point(loc.x, loc.y).or_else(app::active_identity)
            } else {
                app::active_identity()
            };
            let resolved = resolve::resolve(dev_key, app_key);
            let Some(&action) = resolved.button_map.get(&button_u32) else {
                return if buttons::handle_unmapped_down(id) {
                    std::ptr::null_mut()
                } else {
                    event
                };
            };
            if buttons::handle_down(id, action, resolved.modifier_delay_ms, epoch) {
                log_debug!(
                    "[mouse] button {}({}) mapped to {:?} (dev={:?})",
                    button,
                    button_name(button),
                    action,
                    dev_key
                );
                return std::ptr::null_mut();
            }
            event
        } else {
            if crate::logger::enabled(crate::logger::LogLevel::Debug) {
                let flags: CGEventFlags = CGEventGetFlags(event);
                let button = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER);
                log_button_event_diag(event_type, event, button, flags);
            }
            event
        }
    }
}

const RETRY_INTERVAL: Duration = Duration::from_secs(3);
const RETRY_MAX: u32 = 40;

struct Wake {
    runloop: ffi::CFRunLoopRef,
    source: ffi::CFRunLoopSourceRef,
}

// The tap thread owns both objects until it unpublishes them under the same
// lock. Other threads can only signal the source and wake the run loop.
unsafe impl Send for Wake {}

struct Controller {
    stopped: AtomicBool,
    wake: Mutex<Option<Wake>>,
    cancelled: Condvar,
}

impl Controller {
    const fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            wake: Mutex::new(None),
            cancelled: Condvar::new(),
        }
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn stop(&self) {
        let wake = self.wake.lock().unwrap();
        self.stopped.store(true, Ordering::Release);
        self.cancelled.notify_all();
        if let Some(wake) = &*wake {
            // A signal remains pending even if the worker has not entered
            // CFRunLoopRun yet. A direct CFRunLoopStop can be lost here.
            unsafe {
                ffi::CFRunLoopSourceSignal(wake.source);
                ffi::CFRunLoopWakeUp(wake.runloop);
            }
        }
    }

    fn wait_to_retry(&self, duration: Duration) -> bool {
        let _result = self
            .cancelled
            .wait_timeout_while(self.wake.lock().unwrap(), duration, |_| !self.stopped())
            .unwrap();
        !self.stopped()
    }

    fn run_with_stop_source(&self, run: impl FnOnce()) {
        unsafe extern "C" fn interrupt(_: *mut c_void) {
            unsafe {
                ffi::CFRunLoopStop(CFRunLoopGetCurrent());
            }
        }

        unsafe {
            let runloop = CFRunLoopGetCurrent();
            let mut ctx = ffi::CFRunLoopSourceContext {
                version: 0,
                info: std::ptr::null_mut(),
                retain: None,
                release: None,
                copy_description: None,
                equal: None,
                hash: None,
                schedule: None,
                cancel: None,
                perform: Some(interrupt),
            };
            let source = ffi::CFRunLoopSourceCreate(std::ptr::null_mut(), -1, &mut ctx);
            if source.is_null() {
                log_info!("[mouse] failed to create stop source");
                return;
            }
            ffi::CFRunLoopAddSource(runloop, source, ffi::kCFRunLoopDefaultMode);
            *self.wake.lock().unwrap() = Some(Wake { runloop, source });
            if !self.stopped() {
                run();
            }
            self.wake.lock().unwrap().take();
            ffi::CFRunLoopRemoveSource(runloop, source, ffi::kCFRunLoopDefaultMode);
            CFRelease(source);
        }
    }
}

static CONTROLLER: Controller = Controller::new();

pub(crate) fn stop() {
    buttons::stop_accepting();
    CONTROLLER.stop();
}

unsafe fn run_tap(tap: ffi::CFMachPortRef) {
    unsafe {
        let rl = CFRunLoopGetCurrent();
        let source = ffi::CFMachPortCreateRunLoopSource(std::ptr::null_mut(), tap, 0);
        if source.is_null() {
            log_info!("[mouse] failed to create tap source");
            return;
        }
        ffi::CFRunLoopAddSource(rl, source, ffi::kCFRunLoopDefaultMode);
        CONTROLLER.run_with_stop_source(|| {
            CURRENT_TAP.with(|c| c.set(tap));
            TAP_TIMEOUT_GUARD.with(|c| c.set(TapTimeoutGuard::new()));
            PENDING_REENABLE_AT_NS.with(|c| c.set(0));
            ffi::CGEventTapEnable(tap, true);
            log_info!("Mouse event tap started.");
            while !CONTROLLER.stopped() {
                ffi::CFRunLoopRun();
                let reenable_at = PENDING_REENABLE_AT_NS.with(|c| c.replace(0));
                if CONTROLLER.stopped() || reenable_at == 0 {
                    // Unexpected return (including no active sources) must
                    // pass through teardown and a cancellable backoff.
                    break;
                }
                let now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
                let remaining = Duration::from_nanos(reenable_at.saturating_sub(now));
                if !CONTROLLER.wait_to_retry(remaining) {
                    break;
                }
                ffi::CGEventTapEnable(tap, true);
                log_info!("[mouse] event tap re-enabled after cooldown.");
            }
            CURRENT_TAP.with(|c| c.set(std::ptr::null_mut()));
            ffi::CGEventTapEnable(tap, false);
        });
        ffi::CFRunLoopRemoveSource(rl, source, ffi::kCFRunLoopDefaultMode);
        CFRelease(source);
    }
}

pub(crate) fn start() -> thread::JoinHandle<()> {
    let mask: CGEventMask = (1u64 << K_CG_EVENT_OTHER_MOUSE_DOWN)
        | (1u64 << K_CG_EVENT_OTHER_MOUSE_UP)
        | (1u64 << K_CG_EVENT_SCROLL_WHEEL);

    buttons::start();
    CONTROLLER.stopped.store(false, Ordering::Release);
    thread::Builder::new()
        .name("mouse-tap".into())
        .spawn(move || unsafe {
            let _ = ffi::pthread_set_qos_class_self_np(ffi::QOS_CLASS_USER_INTERACTIVE, 0);
            if CONTROLLER.stopped() {
                return;
            }
            device::start_plug_monitor();
            if !CONTROLLER.stopped() && (resolve::profile_info().per_device
                || crate::logger::enabled(crate::logger::LogLevel::Debug))
            {
                device::ensure_enumerated();
            }
            let mut waiting_for_permission = false;
            let mut attempts = 0;
            while !CONTROLLER.stopped() && attempts <= RETRY_MAX {
                if attempts > 0 && !CONTROLLER.wait_to_retry(RETRY_INTERVAL) {
                    break;
                }
                attempts += 1;
                if waiting_for_permission && !crate::ffi::has_accessibility_permission() {
                    continue;
                }
                let tap = ffi::CGEventTapCreate(
                    tap_location::SESSION_EVENT_TAP,
                    tap_placement::HEAD_INSERT,
                    tap_options::DEFAULT_TAP,
                    mask,
                    Some(mouse_event_tap_callback),
                    std::ptr::null_mut(),
                );
                waiting_for_permission = tap.is_null();
                if waiting_for_permission {
                    log_info!("[mouse] cannot create event tap. Check Accessibility permission. Retrying in {RETRY_INTERVAL:?}.");
                    continue;
                }
                let started = std::time::Instant::now();
                run_tap(tap);
                ffi::CFMachPortInvalidate(tap);
                CFRelease(tap);
                buttons::release_all();
                // A stable session restores the retry budget for the next
                // outage. Always back off after an unexpected return.
                if started.elapsed() >= RETRY_INTERVAL {
                    attempts = 1;
                }
            }
            if !CONTROLLER.stopped() {
                log_info!("[mouse] retry limit reached. Check Accessibility permission and re-enable mouse control.");
            }
            device::detach_plug_monitor();
        })
        .expect("failed to spawn mouse-tap thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn only_stale_timestamps_are_filtered() {
        let limit = 25 * MS;
        assert_eq!(stale_age(100 * MS, 75 * MS, limit), None);
        assert_eq!(stale_age(100 * MS, 75 * MS - 1, limit), Some(limit + 1));
        assert_eq!(stale_age(100 * MS, 0, limit), None);
        assert_eq!(stale_age(100 * MS, 101 * MS, limit), None);
        assert_eq!(stale_age(20000 * MS, 100 * MS, limit), None);
        assert_eq!(stale_age(100 * MS, 1, 0), None);
        for i in 1..=10000 {
            let timestamp = i * (MS / 8);
            assert_eq!(
                stale_age(timestamp + (i % 2) * 4 * MS, timestamp, limit),
                None
            );
        }
    }

    unsafe extern "C" {
        fn CGEventCreateScrollWheelEvent2(
            source: ffi::CGEventSourceRef,
            unit: u32,
            count: u32,
            dy: i32,
            dx: i32,
            z: i32,
        ) -> CGEventRef;
    }

    #[test]
    fn raw_wheel_preserves_lines_points_fixed_and_metadata() {
        unsafe {
            for reverse_scroll in [false, true] {
                let ev = CGEventCreateScrollWheelEvent2(std::ptr::null(), 1, 2, 2, -1, 0);
                assert!(!ev.is_null());
                CGEventSetIntegerValueField(ev, VERTICAL.points, 37);
                CGEventSetIntegerValueField(ev, HORIZONTAL.points, -12);
                CGEventSetDoubleValueField(ev, VERTICAL.fixed, 3.75);
                CGEventSetDoubleValueField(ev, HORIZONTAL.fixed, -1.25);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, 1234);
                transform_wheel(
                    ev,
                    resolve::ResolvedScroll {
                        scroll_mode: ScrollMode::Default,
                        reverse_scroll,
                        ..Default::default()
                    },
                );
                let sign = if reverse_scroll { -1 } else { 1 };
                assert_eq!(CGEventGetIntegerValueField(ev, VERTICAL.lines), 2 * sign);
                assert_eq!(CGEventGetIntegerValueField(ev, HORIZONTAL.lines), -sign);
                assert_eq!(CGEventGetIntegerValueField(ev, VERTICAL.points), 37 * sign);
                assert_eq!(
                    CGEventGetIntegerValueField(ev, HORIZONTAL.points),
                    -12 * sign
                );
                assert_eq!(
                    CGEventGetDoubleValueField(ev, VERTICAL.fixed),
                    3.75 * sign as f64
                );
                assert_eq!(
                    CGEventGetDoubleValueField(ev, HORIZONTAL.fixed),
                    -1.25 * sign as f64
                );
                assert_eq!(
                    CGEventGetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA),
                    1234
                );
                CFRelease(ev);
            }
        }
    }

    #[test]
    fn independent_axes_cover_raw_scaled_and_continuous_wheel_events() {
        let deltas = [-7_i32, -1, 0, 1, 7];
        let mut cases = 0;
        for mode in [
            ScrollMode::Default,
            ScrollMode::Line,
            ScrollMode::Pixel,
            ScrollMode::Discrete,
            ScrollMode::Continuous,
        ] {
            for reverse_scroll in [false, true] {
                for line_count in [1, 3, 20] {
                    for line_height in [None, Some(1), Some(20), Some(100)] {
                        let scroll = resolve::ResolvedScroll {
                            reverse_scroll,
                            scroll_mode: mode,
                            line_count,
                            line_height,
                        };
                        for dy in deltas {
                            for dx in deltas {
                                if (dy, dx) != (0, 0) {
                                    check_axes(dy, dx, scroll);
                                    cases += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 2880);
    }

    fn check_axes(dy: i32, dx: i32, scroll: resolve::ResolvedScroll) {
        // Deliberately choose different line, point and fractional deltas.
        // Neither the raw nor the continuous mode may infer all three from one.
        let mode = scroll.scroll_mode;
        let sign = if scroll.reverse_scroll { -1_i64 } else { 1 };
        let pixel = mode == ScrollMode::Pixel
            || mode == ScrollMode::Continuous
            || (mode == ScrollMode::Line && scroll.line_height.is_some());
        let axes = [(VERTICAL, i64::from(dy)), (HORIZONTAL, i64::from(dx))];
        unsafe {
            let event = CGEventCreateScrollWheelEvent2(std::ptr::null(), 1, 2, dy, dx, 0);
            assert!(!event.is_null());
            for (axis, v) in axes {
                CGEventSetIntegerValueField(event, axis.points, v * 10 + 7 * v.signum());
                CGEventSetDoubleValueField(event, axis.fixed, v as f64 + 0.25 * v.signum() as f64);
            }
            transform_wheel(event, scroll);
            assert_eq!(
                CGEventGetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS) != 0,
                pixel
            );
            for (axis, v) in axes {
                let step = sign * v.signum() * i64::from(scroll.line_count);
                let expected = if matches!(mode, ScrollMode::Default | ScrollMode::Continuous) {
                    sign * (v * 10 + 7 * v.signum())
                } else if pixel {
                    step * i64::from(scroll.line_height.unwrap_or(20))
                } else {
                    step * 10
                };
                let lines = if mode == ScrollMode::Default {
                    sign * v
                } else if expected.abs() < 10 {
                    expected.signum()
                } else {
                    expected / 10
                };
                let fixed = if mode == ScrollMode::Default {
                    sign as f64 * (v as f64 + 0.25 * v.signum() as f64)
                } else {
                    expected as f64 / 10.0
                };
                assert_eq!(
                    CGEventGetIntegerValueField(event, axis.points),
                    expected,
                    "{dy},{dx} {scroll:?}"
                );
                assert_eq!(
                    CGEventGetIntegerValueField(event, axis.lines),
                    lines,
                    "{dy},{dx} {scroll:?}"
                );
                assert!(
                    (CGEventGetDoubleValueField(event, axis.fixed) - fixed).abs() < 0.0001,
                    "{dy},{dx} {scroll:?}"
                );
            }
            CFRelease(event);
        }
    }

    #[test]
    fn missing_wheel_units_fall_back_per_axis() {
        unsafe {
            for (mode, expected) in [
                (ScrollMode::Continuous, (-6, 20)),
                (ScrollMode::Pixel, (-60, 60)),
                (ScrollMode::Discrete, (-30, 30)),
            ] {
                let ev = CGEventCreateScrollWheelEvent2(std::ptr::null(), 1, 2, 0, -2, 0);
                assert!(!ev.is_null());
                CGEventSetIntegerValueField(ev, VERTICAL.points, 6);
                CGEventSetIntegerValueField(ev, HORIZONTAL.points, 0);
                transform_wheel(
                    ev,
                    resolve::ResolvedScroll {
                        scroll_mode: mode,
                        ..Default::default()
                    },
                );
                assert_eq!(
                    (
                        CGEventGetIntegerValueField(ev, VERTICAL.points),
                        CGEventGetIntegerValueField(ev, HORIZONTAL.points)
                    ),
                    expected
                );
                CFRelease(ev);
            }
        }
    }

    #[test]
    fn stop_before_run_loop_entry_is_not_lost() {
        let controller = Controller::new();
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                controller.run_with_stop_source(|| {
                    ready.wait();
                    ready.wait();
                    // Use a private source and a finite timeout so even a
                    // regression cannot leave this test permanently blocked.
                    let status = unsafe {
                        crate::ffi::CFRunLoopRunInMode(ffi::kCFRunLoopDefaultMode, 1.0, 0)
                    };
                    assert_eq!(status, 2, "expected kCFRunLoopRunStopped");
                });
            });
            ready.wait();
            controller.stop();
            ready.wait();
            worker.join().unwrap();
        });
        assert!(controller.wake.lock().unwrap().is_none());
    }

    #[test]
    fn retry_delay_is_cancellable_before_and_during_wait() {
        let controller = Controller::new();
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                ready.wait();
                controller.wait_to_retry(RETRY_INTERVAL)
            });
            ready.wait();
            controller.stop();
            assert!(!worker.join().unwrap());
        });
        assert!(!controller.wait_to_retry(RETRY_INTERVAL));
    }

    #[test]
    fn tap_timeout_guard_triggers_cooldown_only_on_burst() {
        let mut guard = TapTimeoutGuard::new();
        for i in 0..4u64 {
            assert_eq!(
                guard.record(1_000 * MS + i * 1_000 * MS),
                TapTimeoutAction::ReenableNow
            );
        }
        assert_eq!(
            guard.record(5_000 * MS),
            TapTimeoutAction::Cooldown(REENABLE_COOLDOWN_NS)
        );
        assert_eq!(guard.record(8_000 * MS), TapTimeoutAction::ReenableNow);
    }

    #[test]
    fn tap_timeout_guard_expires_old_timeouts_outside_window() {
        let mut guard = TapTimeoutGuard::new();
        for i in 0..4u64 {
            assert_eq!(
                guard.record(1_000 * MS + i * 1_000 * MS),
                TapTimeoutAction::ReenableNow
            );
        }
        assert_eq!(
            guard.record(1_000 * MS + TIMEOUT_WINDOW_NS + 1_000 * MS),
            TapTimeoutAction::ReenableNow
        );
    }
}
