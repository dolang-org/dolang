#![deny(warnings)]

use std::{
    backtrace::{Backtrace, BacktraceStatus},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use tower_lsp_server::Server;

mod backend;
mod doc_markdown;
mod interface;
mod lookup;
mod module_path;
mod settings;
mod signature;
mod site;
mod typelib_index;
mod workspace;

#[cfg(not(asan))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn log_path() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|dir| dir.join("dolang-lsp").join("lsp.log"))
}

fn open_log_file(path: &Path) -> Result<fs::File, String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create logging directory {}: {err}",
                parent.display()
            )
        })?;
    }
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .map_err(|err| format!("failed to open log file {}: {err}", path.display()))
}

struct FileLogger {
    file: Mutex<fs::File>,
}

impl FileLogger {
    fn new(file: fs::File) -> Self {
        Self {
            file: Mutex::new(file),
        }
    }

    fn format_record(record: &log::Record<'_>, time: SystemTime) -> String {
        let timestamp = format_timestamp(time);
        format!(
            "[{timestamp} {:<5} {}] {}\n",
            record.level(),
            record.target(),
            record.args()
        )
    }
}

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Debug
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = Self::format_record(record, SystemTime::now());
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = file.write_all(line.as_bytes());
    }

    fn flush(&self) {
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = file.flush();
    }
}

/// Formats `time` as UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`).
fn format_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let time_of_day = secs % 86_400;
    let hour = time_of_day / 3_600;
    let minute = (time_of_day % 3_600) / 60;
    let second = time_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Converts days since 1970-01-01 to `(year, month, day)` in the proleptic
/// Gregorian calendar (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn log_init() {
    let Some(path) = log_path() else {
        let _ = writeln!(
            io::stderr(),
            "dolang-lsp: file logging disabled: no log path available"
        );
        return;
    };
    let log_file = match open_log_file(&path) {
        Ok(file) => file,
        Err(err) => {
            let _ = writeln!(io::stderr(), "dolang-lsp: file logging disabled: {err}");
            return;
        }
    };
    log::set_boxed_logger(Box::new(FileLogger::new(log_file)))
        .expect("failed to initialize logger");
    log::set_max_level(log::LevelFilter::Debug);
}

fn set_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        log::error!("panic: {info}");

        let backtrace = Backtrace::capture();
        if backtrace.status() == BacktraceStatus::Captured {
            log::error!("backtrace:\n{backtrace}");
        }
    }));
}

#[tokio::main]
async fn main() {
    set_panic_hook();
    log_init();

    log::info!("logging started");

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let (service, socket) = backend::build_service();
    Server::new(stdin, stdout, socket).serve(service).await;

    log::info!("logging stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dolang-lsp-log-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn open_log_file_creates_parent_and_file() {
        let dir = TempDir::new("ok");
        let path = dir.0.join("nested").join("lsp.log");
        let mut file = open_log_file(&path).expect("should create log file");
        writeln!(file, "hello").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello\n");
    }

    #[test]
    fn open_log_file_reports_mkdir_failure() {
        let dir = TempDir::new("mkdir-fail");
        let blocker = dir.0.join("not-a-dir");
        fs::write(&blocker, "x").unwrap();
        let path = blocker.join("dolang-lsp").join("lsp.log");
        let err = open_log_file(&path).expect_err("should fail when parent is a file");
        assert!(
            err.contains("failed to create logging directory"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn open_log_file_reports_open_failure() {
        let dir = TempDir::new("open-fail");
        let path = dir.0.join("lsp.log");
        fs::create_dir(&path).unwrap();
        let err = open_log_file(&path).expect_err("should fail when log path is a directory");
        assert!(
            err.contains("failed to open log file"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn format_timestamp_handles_epoch_and_leap_day() {
        assert_eq!(format_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let leap = UNIX_EPOCH + std::time::Duration::from_secs(1_709_164_800 + 3_723);
        assert_eq!(format_timestamp(leap), "2024-02-29T01:02:03Z");
    }

    #[test]
    fn file_logger_formats_and_filters_records() {
        use log::Log;

        let dir = TempDir::new("file-logger");
        let path = dir.0.join("lsp.log");
        let file = open_log_file(&path).unwrap();
        let logger = FileLogger::new(file);

        let info_value = 42;
        let info_args = format_args!("hello {info_value}");
        let info_record = log::Record::builder()
            .args(info_args)
            .level(log::Level::Info)
            .target("dolang_lsp::test")
            .build();
        let trace_args = format_args!("hidden");
        let trace_record = log::Record::builder()
            .args(trace_args)
            .level(log::Level::Trace)
            .target("dolang_lsp::test")
            .build();

        assert_eq!(
            FileLogger::format_record(&info_record, UNIX_EPOCH),
            "[1970-01-01T00:00:00Z INFO  dolang_lsp::test] hello 42\n"
        );
        logger.log(&info_record);
        logger.log(&trace_record);
        logger.flush();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.ends_with(" INFO  dolang_lsp::test] hello 42\n"));
        assert!(!contents.contains("hidden"));
    }
}
