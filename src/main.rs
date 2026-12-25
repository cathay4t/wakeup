// SPDX-License-Identifier: Apache-2.0

mod agent;
mod codex;
mod monitor;
mod notify;
mod opencode;
mod sway;

use std::{
    env,
    ffi::OsString,
    fs::{File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

use monitor::{Monitor, WATCHED_COMMANDS};

const TASK_POLL_INTERVAL: Duration = Duration::from_secs(30);
const AGENT_POLL_INTERVAL: Duration = Duration::from_secs(5);
const EXIT_ERROR: u8 = 1;
const EXIT_USAGE: u8 = 2;

fn main() -> ExitCode {
    if let Err(message) = validate_args(env::args_os().skip(1)) {
        eprintln!("{message}");
        return ExitCode::from(EXIT_USAGE);
    }

    let _lock = match InstanceLock::acquire() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!("wakeup: another instance is already running");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("wakeup: failed to acquire instance lock: {error}");
            return ExitCode::from(EXIT_ERROR);
        }
    };

    run_daemon();
    ExitCode::SUCCESS
}

fn validate_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<(), String> {
    let Some(argument) = args.into_iter().next() else {
        return Ok(());
    };
    Err(format!(
        "wakeup: unexpected argument: {}\nwakeup: this program takes no \
         arguments; Codex notifications are monitored automatically",
        argument.to_string_lossy()
    ))
}

fn run_daemon() {
    eprintln!(
        "wakeup: monitoring {} every {}s, opencode and Codex every {}s",
        WATCHED_COMMANDS.join(", "),
        TASK_POLL_INTERVAL.as_secs(),
        AGENT_POLL_INTERVAL.as_secs()
    );

    let mut monitor = Monitor::new();
    let mut opencode = opencode::Watcher::new();
    let mut codex = codex::Watcher::new();
    let mut last_opencode_error = None;
    let mut last_codex_error = None;
    let mut last_task_scan: Option<Instant> = None;
    loop {
        if last_task_scan
            .is_none_or(|last| last.elapsed() >= TASK_POLL_INTERVAL)
        {
            match monitor.scan() {
                Ok(finished) => {
                    for task in finished {
                        if let Err(error) = notify::send_task(&task) {
                            eprintln!(
                                "wakeup: failed to notify about {}: {error}",
                                task.name
                            );
                        }
                    }
                }
                Err(error) => {
                    eprintln!("wakeup: failed to scan processes: {error}");
                }
            }
            last_task_scan = Some(Instant::now());
        }

        match opencode.scan() {
            Ok(ready) => {
                last_opencode_error = None;
                for session in ready {
                    if let Err(error) = notify::send_opencode(&session) {
                        eprintln!(
                            "wakeup: failed to notify about opencode: {error}"
                        );
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                if last_opencode_error.as_deref() != Some(message.as_str()) {
                    eprintln!("wakeup: failed to monitor opencode: {message}");
                    last_opencode_error = Some(message);
                }
            }
        }

        match codex.scan() {
            Ok(ready) => {
                last_codex_error = None;
                for session in ready {
                    if let Err(error) = notify::send_codex(&session) {
                        eprintln!(
                            "wakeup: failed to notify about Codex: {error}"
                        );
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                if last_codex_error.as_deref() != Some(message.as_str()) {
                    eprintln!("wakeup: failed to monitor Codex: {message}");
                    last_codex_error = Some(message);
                }
            }
        }

        thread::sleep(AGENT_POLL_INTERVAL);
    }
}

struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    fn acquire() -> io::Result<Option<Self>> {
        Self::acquire_at(&default_lock_path())
    }

    fn acquire_at(path: &Path) -> io::Result<Option<Self>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        let result = unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)
        };
        if result == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(error)
        }
    }
}

fn default_lock_path() -> PathBuf {
    if let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime_dir).join("wakeup.lock");
    }
    let uid = unsafe { libc::geteuid() };
    env::temp_dir().join(format!("wakeup-{uid}.lock"))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicU32, Ordering},
    };

    use super::*;

    static NEXT_ID: AtomicU32 = AtomicU32::new(0);

    fn unused_lock_path() -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        env::temp_dir()
            .join(format!("wakeup-lock-test-{}-{id}", std::process::id()))
    }

    #[test]
    fn accepts_no_arguments() {
        assert!(validate_args(std::iter::empty()).is_ok());
    }

    #[test]
    fn rejects_unexpected_argument() {
        let message =
            validate_args([OsString::from("codex-notify")]).unwrap_err();
        assert!(message.contains("unexpected argument: codex-notify"));
        assert!(message.contains("takes no arguments"));
    }

    #[test]
    fn only_one_instance_can_hold_the_lock() {
        let path = unused_lock_path();
        let first = InstanceLock::acquire_at(&path).unwrap();
        assert!(first.is_some());

        assert!(InstanceLock::acquire_at(&path).unwrap().is_none());

        drop(first);
        assert!(InstanceLock::acquire_at(&path).unwrap().is_some());

        fs::remove_file(path).unwrap();
    }
}
