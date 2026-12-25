#![deny(warnings)]

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use backtrace::Backtrace;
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
    env_logger::Builder::new()
        .target(env_logger::Target::Pipe(Box::new(log_file)))
        .filter_level(log::LevelFilter::Debug)
        .init();
}

fn set_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = info.to_string();
        log::error!("panic: {}", msg);

        let backtrace = Backtrace::new();
        log::error!("backtrace:\n{:?}", backtrace);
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
}
