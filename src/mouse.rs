pub(crate) mod buttons;
pub(crate) mod device;
pub(crate) mod event_tap;
pub(crate) mod ffi;
pub(crate) mod resolve;
pub(crate) mod scrolling;

use crate::log_info;

static MOUSE_THREAD: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

pub(crate) fn start() {
    let mut guard = MOUSE_THREAD.lock().unwrap();

    if guard.as_ref().is_some_and(|h| !h.is_finished()) {
        return;
    }
    *guard = Some(event_tap::start());
    log_info!("Mouse control enabled.");
}

pub(crate) fn stop() {
    let mut guard = MOUSE_THREAD.lock().unwrap();
    event_tap::stop();
    if let Some(h) = guard.take()
        && h.join().is_err()
    {
        log_info!("Mouse tap stopped unexpectedly.");
    }
    buttons::release_all();
    buttons::flush();
    log_info!("Mouse control disabled.");
}
