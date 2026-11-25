//! Logging.
//!
//! The session services carry `SyslogIdentifier=gimbal-session`, so systemd
//! tags everything a service writes with that identifier. A `start` launched
//! directly by greetd is not a service: on this host greetd gives the session
//! the VT as stdio, so those lines go to `/dev/tty7`, not to a journal.
//!
//! From S5, `start` also mirrors its lines to
//! `$XDG_STATE_HOME/gimbal-session/start.log` (mode 0600, rotated to
//! `start.log.1` at each start). `tools/login-check` reads that file. Only
//! `start` opens it. If it cannot be opened, logging stays on stderr and the
//! start never fails because of it.
//!
//! When the file does open and stderr is a tty, stderr is silenced: greetd
//! gives the session the VT, so otherwise teardown lines are painted on the
//! text console before the greeter returns.
//!
//! Callers must never pass environment values here, only names.

use std::fs::File;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{Mode, OFlags, open};

static START_LOG: Mutex<Option<File>> = Mutex::new(None);
static STDERR_ENABLED: AtomicBool = AtomicBool::new(true);

/// Whether a line should still go to stderr. Once `start.log` is open, a tty
/// stderr is the VT: writing there paints the teardown over the console.
fn keep_stderr(log_opened: bool, stderr_is_tty: bool) -> bool {
    !(log_opened && stderr_is_tty)
}

fn stderr_is_tty() -> bool {
    std::io::stderr().is_terminal()
}

fn emit(prefix: &str, message: &str) {
    let line = format!("gimbal-session: {prefix}{message}");
    if STDERR_ENABLED.load(Ordering::Relaxed) {
        eprintln!("{line}");
    }
    if let Ok(mut sink) = START_LOG.lock()
        && let Some(file) = sink.as_mut()
    {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

pub fn info(message: &str) {
    emit("", message);
}

pub fn warn(message: &str) {
    emit("warning: ", message);
}

pub fn error(message: &str) {
    emit("error: ", message);
}

/// Start mirroring log lines to `start.log` beside the fallback marker.
/// Failure is deliberately silent: a login must not depend on a log file.
/// The previous `start.log` becomes `start.log.1`. If the file opens and
/// stderr is a tty, stderr is silenced from here on.
pub fn start_log(marker: &Path) {
    let Some(dir) = marker.parent() else {
        return;
    };
    let result = create_state_dir(dir).and_then(|()| {
        let path = dir.join("start.log");
        rotate_and_open(&path)
    });
    if let Ok(file) = result
        && let Ok(mut sink) = START_LOG.lock()
    {
        *sink = Some(file);
        STDERR_ENABLED.store(keep_stderr(true, stderr_is_tty()), Ordering::Relaxed);
    }
}

fn create_state_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(0o700);
    builder.create(dir)
}

/// Refuse a symlink or any other non-regular `start.log`, rotate a regular
/// one to `start.log.1`, then create the new file with `O_NOFOLLOW|O_EXCL`.
fn rotate_and_open(path: &Path) -> std::io::Result<File> {
    let Some(dir) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "start.log has no parent",
        ));
    };
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "start.log is not a regular file",
            ));
        }
        Ok(_) => {
            std::fs::rename(path, dir.join("start.log.1"))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let fd = open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )?;
    Ok(File::from(fd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "gimbal-session-log-{name}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("create temp dir");
        path
    }

    #[test]
    fn stderr_is_dropped_only_when_the_log_is_open_and_stderr_is_a_tty() {
        assert!(!keep_stderr(true, true));
        assert!(keep_stderr(true, false));
        assert!(keep_stderr(false, true));
        assert!(keep_stderr(false, false));
    }

    #[test]
    fn rotates_and_creates_a_private_file() {
        let dir = temp_dir("rotate");
        let path = dir.join("start.log");
        std::fs::write(&path, "old line\n").expect("write old log");
        std::fs::write(dir.join("start.log.1"), "older line\n").expect("write older log");

        let mut file = rotate_and_open(&path).expect("rotate and open");
        writeln!(file, "new line").expect("write new log");
        drop(file);

        let mut new = String::new();
        File::open(&path)
            .expect("open new log")
            .read_to_string(&mut new)
            .expect("read new log");
        assert_eq!(new, "new line\n");

        let mut old = String::new();
        File::open(dir.join("start.log.1"))
            .expect("open rotated log")
            .read_to_string(&mut old)
            .expect("read rotated log");
        assert_eq!(old, "old line\n");

        let mode = std::fs::metadata(&path).expect("stat new log").mode() & 0o7777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(dir).expect("remove temp dir");
    }

    #[test]
    fn refuses_a_symlink_without_touching_its_target() {
        let dir = temp_dir("symlink");
        let target = dir.join("target");
        std::fs::write(&target, "keep me\n").expect("write target");
        let path = dir.join("start.log");
        symlink(&target, &path).expect("create symlink");

        assert!(rotate_and_open(&path).is_err());

        let mut text = String::new();
        File::open(&target)
            .expect("open target")
            .read_to_string(&mut text)
            .expect("read target");
        assert_eq!(text, "keep me\n");
        assert!(
            std::fs::symlink_metadata(&path)
                .expect("stat symlink")
                .file_type()
                .is_symlink()
        );
        assert!(!dir.join("start.log.1").exists());
        std::fs::remove_dir_all(dir).expect("remove temp dir");
    }
}
