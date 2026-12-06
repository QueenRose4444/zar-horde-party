use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

pub fn init(game_dir: &Path, enabled: bool) {
    let _ = LOG_FILE.get_or_init(|| {
        if !enabled {
            return Mutex::new(None);
        }
        let log_dir = crate::paths::logs_dir(game_dir);
        let _ = fs::create_dir_all(&log_dir);
        crate::paths::prune_logs(game_dir);
        let pid = std::process::id();
        // Per-PID log file so multiple local instances (host + 2 guests) never clobber each other!
        let path = log_dir.join(format!("zar-more-players-{pid}.log"));
        let file = OpenOptions::new().create(true).write(true).truncate(true).open(path).ok();
        Mutex::new(file)
    });
}

/// Whether the debug log is on (for logging whole plan texts, which is chatty).
pub fn verbose() -> bool {
    LOG_FILE
        .get()
        .and_then(|l| l.lock().ok().map(|g| g.is_some()))
        .unwrap_or(false)
}

pub fn log_line(msg: &str) {
    let Some(lock) = LOG_FILE.get() else {
        return;
    };
    if let Ok(mut guard) = lock.lock() {
        if let Some(ref mut f) = *guard {
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() % 100_000_000)
                .unwrap_or(0);
            let _ = writeln!(f, "[{:08}] {}", ms, msg);
            let _ = f.flush();
        }
    }
}

#[macro_export]
macro_rules! mod_log {
    ($($arg:tt)*) => {
        $crate::logger::log_line(&format!($($arg)*))
    };
}
