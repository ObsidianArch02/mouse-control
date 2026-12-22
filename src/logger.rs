use flume::{Receiver, Sender};
use std::fmt;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(usize)]
pub enum LogLevel {
    Debug = 0,
    Info = 1,
}

impl LogLevel {
    fn as_str(&self) -> &'static str {
        match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO ",
        }
    }
}

pub struct LogConfig {
    pub level: LogLevel,
    pub file_path: String,
    pub log_stdout: bool,
}

type LogEntry = (SystemTime, LogLevel, String);

static LOGGER: OnceLock<Logger> = OnceLock::new();
static LOG_LEVEL: AtomicUsize = AtomicUsize::new(LogLevel::Info as usize);

const LOG_CHANNEL_CAPACITY: usize = 512;
const DEBUG_FLUSH_DELAY: Duration = Duration::from_millis(100);
const DEBUG_BATCH_MAX: usize = 64;

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::logger::enabled($crate::logger::LogLevel::Debug) {
            $crate::logger::_log($crate::logger::LogLevel::Debug, format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        if $crate::logger::enabled($crate::logger::LogLevel::Info) {
            $crate::logger::_log($crate::logger::LogLevel::Info, format_args!($($arg)*));
        }
    };
}

#[inline]
pub fn enabled(level: LogLevel) -> bool {
    level as usize >= LOG_LEVEL.load(Ordering::Relaxed)
}

enum Message {
    Entry(LogEntry),
    Switch(Outputs),
    Flush(Sender<()>),
}

struct Logger {
    tx: Sender<Message>,
    log_stdout: bool,
    is_dev: bool,
    target: std::sync::Mutex<Option<SinkTarget>>,
}

impl Logger {
    fn start(config: &LogConfig, is_dev: bool) -> Self {
        let (tx, rx) = flume::bounded(LOG_CHANNEL_CAPACITY);
        let target = classify_sink(&config.file_path, config.log_stdout);
        let (outputs, target) = match Outputs::open(&target, is_dev) {
            Ok(out) => (out, Some(target)),
            Err(e) => {
                eprintln!("[logger] {e}");
                (Outputs::stdout_only(), None)
            }
        };
        std::thread::Builder::new()
            .name("log-writer".into())
            .spawn(move || writer_loop(rx, outputs))
            .expect("failed to start log writer");
        Self {
            tx,
            log_stdout: config.log_stdout,
            is_dev,
            target: std::sync::Mutex::new(target),
        }
    }

    fn switch(&self, file_path: &str) -> Result<(), String> {
        let next = classify_sink(file_path, self.log_stdout);
        let mut current = self.target.lock().unwrap();
        if current.as_ref() != Some(&next) {
            // Open before committing the reload. The channel orders the change
            // with pending log entries, including an unflushed debug batch.
            let outputs = Outputs::open(&next, self.is_dev)?;
            self.tx
                .send_timeout(Message::Switch(outputs), Duration::from_millis(500))
                .map_err(|e| format!("log writer unavailable: {e}"))?;
            *current = Some(next);
        }
        Ok(())
    }

    fn flush(&self) -> bool {
        let (done, ack) = flume::bounded(1);
        let timeout = Duration::from_millis(500);
        self.tx.send_timeout(Message::Flush(done), timeout).is_ok()
            && ack.recv_timeout(timeout).is_ok()
    }
}

pub fn _log(level: LogLevel, args: fmt::Arguments<'_>) {
    if enabled(level)
        && let Some(logger) = LOGGER.get()
    {
        let _ = logger
            .tx
            .try_send(Message::Entry((SystemTime::now(), level, args.to_string())));
    }
}

pub fn init(config: &LogConfig, is_dev: bool) {
    LOGGER.get_or_init(|| Logger::start(config, is_dev));
    LOG_LEVEL.store(config.level as usize, Ordering::Relaxed);
}

pub fn reconfigure(level: LogLevel, path: &str) -> Result<(), String> {
    if let Some(logger) = LOGGER.get() {
        logger.switch(path)?;
    }
    LOG_LEVEL.store(level as usize, Ordering::Relaxed);
    Ok(())
}

pub(crate) fn flush() {
    if let Some(logger) = LOGGER.get()
        && !logger.flush()
    {
        eprintln!("[logger] writer did not acknowledge shutdown");
    }
}

struct Outputs {
    stdout: Option<BufWriter<std::io::Stdout>>,
    file: Option<BufWriter<std::fs::File>>,
}

impl Outputs {
    fn stdout_only() -> Self {
        Self {
            stdout: Some(BufWriter::new(std::io::stdout())),
            file: None,
        }
    }

    fn open(target: &SinkTarget, is_dev: bool) -> Result<Self, String> {
        let path = match target {
            SinkTarget::StdoutOnly => return Ok(Self::stdout_only()),
            SinkTarget::ExplicitFile(path) => path.clone(),
            SinkTarget::DefaultFile => default_log_file_path(),
        };
        // Opening a named pipe for writing can block the app's main thread
        // indefinitely when no reader is attached.
        use std::os::unix::fs::FileTypeExt;
        if std::fs::metadata(&path).is_ok_and(|m| m.file_type().is_fifo()) {
            return Err(format!("cannot use a named pipe as a log file: {path}"));
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("cannot open log file {path}: {e}"))?;
        Ok(Self {
            stdout: is_dev.then(|| BufWriter::new(std::io::stdout())),
            file: Some(BufWriter::new(file)),
        })
    }

    fn write(&mut self, (time, level, message): LogEntry) {
        let msg = format!("{} {} {}\n", timestamp(time), level.as_str(), message);
        if let Some(out) = &mut self.stdout {
            let _ = out.write_all(msg.as_bytes());
        }
        if let Some(file) = &mut self.file {
            let _ = file.write_all(msg.as_bytes());
        }
    }

    fn flush(&mut self) {
        if let Some(out) = &mut self.stdout {
            let _ = out.flush();
        }
        if let Some(file) = &mut self.file {
            let _ = file.flush();
        }
    }
}

fn writer_loop(rx: Receiver<Message>, mut outputs: Outputs) {
    while let Ok(first) = rx.recv() {
        let mut msg = first;
        let deadline = std::time::Instant::now() + DEBUG_FLUSH_DELAY;
        for i in 1..=DEBUG_BATCH_MAX {
            match msg {
                Message::Switch(next) => {
                    outputs.flush();
                    outputs = next;
                    break;
                }
                Message::Flush(ack) => {
                    outputs.flush();
                    let _ = ack.send(());
                    break;
                }
                Message::Entry(entry) => {
                    let level = entry.1;
                    outputs.write(entry);
                    if level >= LogLevel::Info || i == DEBUG_BATCH_MAX {
                        break;
                    }
                }
            }
            let Ok(next) = rx.recv_deadline(deadline) else {
                break;
            };
            msg = next;
        }
        outputs.flush();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SinkTarget {
    StdoutOnly,
    ExplicitFile(String),
    DefaultFile,
}

fn classify_sink(file_path: &str, log_stdout: bool) -> SinkTarget {
    if !file_path.is_empty() {
        if file_path == "stdout" || file_path == "-" {
            return SinkTarget::StdoutOnly;
        }
        return SinkTarget::ExplicitFile(file_path.to_string());
    }
    if log_stdout {
        return SinkTarget::StdoutOnly;
    }
    SinkTarget::DefaultFile
}

fn default_log_file_path() -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let dir = format!("{}/Library/Logs/mouse-control", home);
    let _ = std::fs::create_dir_all(&dir);

    cleanup_old_logs(&dir);
    let stamp = file_timestamp();
    format!("{}/mouse-control-{}.log", dir, stamp)
}

fn cleanup_old_logs(dir: &str) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    let cutoff = match SystemTime::now().checked_sub(Duration::from_secs(30 * 86_400)) {
        Some(c) => c,
        None => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();

        if !name.starts_with("mouse-control-") || !name.ends_with(".log") {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
            && mtime < cutoff
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

type TimeT = i64;

#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const i8,
}

unsafe extern "C" {
    fn localtime_r(time: *const TimeT, result: *mut Tm) -> *mut Tm;
}

fn timestamp(time: SystemTime) -> String {
    let now = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let ms = now.subsec_millis();
    unsafe {
        let mut tm: Tm = std::mem::zeroed();
        let s = secs as TimeT;
        localtime_r(&s, &mut tm);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            ms,
        )
    }
}

fn file_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    unsafe {
        let mut tm: Tm = std::mem::zeroed();
        let s = secs as TimeT;
        localtime_r(&s, &mut tm);
        format!(
            "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_sink_respects_file_path_then_log_stdout_then_default() {
        assert_eq!(classify_sink("stdout", false), SinkTarget::StdoutOnly);
        assert_eq!(classify_sink("-", false), SinkTarget::StdoutOnly);
        assert_eq!(
            classify_sink("/var/log/custom.log", true),
            SinkTarget::ExplicitFile("/var/log/custom.log".to_string())
        );
        assert_eq!(classify_sink("", true), SinkTarget::StdoutOnly);
        assert_eq!(classify_sink("", false), SinkTarget::DefaultFile);
    }
    #[test]
    fn switching_outputs_drains_old_batch_and_failed_switch_keeps_working_file() {
        let dir = crate::test_support::TestDir::new();
        let a = dir.0.join("first");
        let b = dir.0.join("second");
        let config = LogConfig {
            level: LogLevel::Debug,
            file_path: a.display().to_string(),
            log_stdout: false,
        };
        let logger = Logger::start(&config, false);
        let send = |text: &str| {
            logger
                .tx
                .send(Message::Entry((
                    SystemTime::now(),
                    LogLevel::Debug,
                    text.into(),
                )))
                .unwrap()
        };
        send("first-entry");
        logger.switch(b.to_str().unwrap()).unwrap();
        send("second-entry");
        assert!(logger.switch(dir.0.to_str().unwrap()).is_err());
        send("third-entry");
        assert!(logger.flush());
        let first = std::fs::read_to_string(a).unwrap();
        let second = std::fs::read_to_string(b).unwrap();
        assert!(first.contains("first-entry") && !first.contains("second-entry"));
        assert!(
            !second.contains("first-entry")
                && second.contains("second-entry")
                && second.contains("third-entry")
        );
    }
}
