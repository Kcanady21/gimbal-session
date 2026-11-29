//! `gimbal-session app`: start one application in its own app scope.
//!
//! The scope is created with `StartTransientUnit` and our own PID, so systemd
//! moves this process into `app-graphical.slice` (or the background slice)
//! before we replace it with the application. No shell is involved: the
//! command is resolved on the user manager's `PATH` here, and the remaining
//! argv is passed through unchanged.
//!
//! There is no compiled-in default `PATH`. NixOS has no `/usr/bin`, and its
//! sudo wrappers live in `/run/wrappers/bin`, which has to be searched first.
//! If neither the user manager nor this process has a `PATH`, we say so
//! instead of guessing a Debian one.
//!
//! Starting an app must never fail because of us. Every manager or scope
//! error is logged once and the command is still exec'd.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use rustix::rand::{GetRandomFlags, getrandom};
use zbus::Variant;

use crate::logging;
use crate::units;

pub const APP_SLICE: &str = units::APP_SLICE;
pub const BACKGROUND_SLICE: &str = units::BACKGROUND_SLICE;

/// Longest escaped name component. The full unit name stays far below
/// systemd's 255-byte limit.
const MAX_NAME: usize = 64;

/// Scope stop timeout from the design. A stopped app is asked to leave for
/// 10 s, then killed by systemd.
const SCOPE_STOP_USEC: u64 = 10_000_000;

/// A scope job should be immediate. Bound it so `app` cannot hang a launcher.
const SCOPE_JOB_TIMEOUT: Duration = Duration::from_secs(5);

/// Every manager method call from `app` is bounded: a busy user manager (for
/// example during a reload) must not hold up a launcher.
const SCOPE_CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// systemd sets these for services that receive file descriptors. They name
/// the parent's descriptors and must never leak into an application.
pub const LISTEN_VARS: &[&str] = units::LISTEN_VARS;

/// Starts a transient scope. Tests inject a failing implementation.
pub trait ScopeStarter {
    fn start_scope(&self, unit: &str, description: &str, slice: &str) -> Result<(), String>;
}

/// Replaces this process with the command. Tests inject a recorder.
pub trait Exec {
    fn exec(&self, program: &Path, args: &[String], strip: &[&str]) -> io::Error;
}

/// Supplies the `PATH` used to resolve the command. Production uses the
/// systemd user manager's own `Environment`; tests inject a fixed value.
pub trait PathSource {
    fn path(&self) -> Option<OsString>;
}

/// NixOS's sudo wrappers. On a system without this directory the PATH is
/// left untouched.
const WRAPPERS_DIR: &str = "/run/wrappers/bin";

/// The user manager's `PATH`. D-Bus activation, XDG autostart and a compositor
/// launcher can all start `app` with a different process environment, but they
/// all share the manager's. A failure to read it is not fatal: fall back to
/// the process `PATH`, and only fail if neither has one.
struct SessionPath;

impl PathSource for SessionPath {
    fn path(&self) -> Option<OsString> {
        let from_manager = units::Manager::connect_app(SCOPE_CALL_TIMEOUT)
            .map_err(|err| err.to_string())
            .and_then(|manager| manager.environment())
            .ok()
            .and_then(|env| env.get("PATH").cloned())
            .filter(|value| !value.is_empty());
        match from_manager {
            Some(value) => Some(OsString::from(value)),
            None => {
                logging::warn(
                    "app: no PATH in the user manager environment; using the process PATH",
                );
                std::env::var_os("PATH").filter(|value| !value.is_empty())
            }
        }
    }
}

/// The process `PATH`, used by the existing tests so they stay deterministic.
#[cfg(test)]
struct ProcessPath;

#[cfg(test)]
impl PathSource for ProcessPath {
    fn path(&self) -> Option<OsString> {
        std::env::var_os("PATH").filter(|value| !value.is_empty())
    }
}

/// Put `/run/wrappers/bin` first when it exists and is not already there.
/// `sudo` is a wrapper there on NixOS; a manager PATH that omits or buries it
/// would break `sudo` from an app launched through `gimbal-session app`.
fn with_wrappers_first(path: &OsStr) -> OsString {
    if !Path::new(WRAPPERS_DIR).is_dir() {
        return path.to_os_string();
    }
    let wrappers = PathBuf::from(WRAPPERS_DIR);
    let dirs: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    if dirs.first() == Some(&wrappers) {
        return path.to_os_string();
    }
    let reordered = prepend_dir(dirs, wrappers);
    std::env::join_paths(reordered).unwrap_or_else(|_| path.to_os_string())
}

fn prepend_dir(dirs: Vec<PathBuf>, first: PathBuf) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(dirs.len() + 1);
    out.push(first.clone());
    out.extend(dirs.into_iter().filter(|dir| dir != &first));
    out
}

struct SystemdScope;

impl ScopeStarter for SystemdScope {
    fn start_scope(&self, unit: &str, description: &str, slice: &str) -> Result<(), String> {
        let manager =
            units::Manager::connect_app(SCOPE_CALL_TIMEOUT).map_err(|err| err.to_string())?;
        let props = vec![
            (
                "Description".to_string(),
                Variant::from(description.to_string()),
            ),
            ("PIDs".to_string(), Variant::from(vec![std::process::id()])),
            ("Slice".to_string(), Variant::from(slice.to_string())),
            (
                "TimeoutStopUSec".to_string(),
                Variant::from(SCOPE_STOP_USEC),
            ),
            (
                "CollectMode".to_string(),
                Variant::from("inactive-or-failed".to_string()),
            ),
        ];
        manager.start_transient_timeout(unit, props, SCOPE_JOB_TIMEOUT)
    }
}

struct RealExec;

impl Exec for RealExec {
    fn exec(&self, program: &Path, args: &[String], strip: &[&str]) -> io::Error {
        let mut command = Command::new(program);
        command.args(args);
        for name in strip {
            command.env_remove(name);
        }
        command.exec()
    }
}

pub fn run(args: &[String]) -> ExitCode {
    run_with_path(args, &SystemdScope, &RealExec, &SessionPath)
}

#[cfg(test)]
fn run_with(args: &[String], starter: &dyn ScopeStarter, exec: &dyn Exec) -> ExitCode {
    run_with_path(args, starter, exec, &ProcessPath)
}

fn run_with_path(
    args: &[String],
    starter: &dyn ScopeStarter,
    exec: &dyn Exec,
    source: &dyn PathSource,
) -> ExitCode {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("gimbal-session: error: {message}");
            eprintln!("usage: gimbal-session app [--name <id>] [--background] -- <cmd> [args...]");
            return ExitCode::from(2);
        }
    };

    let path = source.path().map(|value| with_wrappers_first(&value));
    let resolved = match resolve_command(&parsed.command, path.as_deref()) {
        Ok(path) => path,
        Err(ResolveError::NoPath) => {
            logging::error(&format!(
                "app: no PATH available to resolve {}: the user manager has none and \
                 neither does this process; set PATH in the session environment",
                parsed.command
            ));
            return ExitCode::from(127);
        }
        Err(ResolveError::NotFound) => {
            logging::error(&format!("app: command not found: {}", parsed.command));
            return ExitCode::from(127);
        }
        Err(ResolveError::NotExecutable) => {
            logging::error(&format!(
                "app: command is not executable: {}",
                parsed.command
            ));
            return ExitCode::from(126);
        }
    };

    let label = parsed
        .name
        .as_deref()
        .unwrap_or_else(|| command_basename(&parsed.command));
    let escaped = escape_component(label);
    let unit = match random_suffix() {
        Ok(suffix) => format!("app-gimbal-{escaped}-{suffix}.scope"),
        Err(err) => {
            logging::warn(&format!(
                "app: cannot read randomness ({err}); launching {} without a scope",
                parsed.command
            ));
            return exec_or_error(exec, &resolved, &parsed.args);
        }
    };
    let slice = if parsed.background {
        BACKGROUND_SLICE
    } else {
        APP_SLICE
    };
    let description = format!("{} (gimbal-session app)", parsed.command);
    if let Err(err) = starter.start_scope(&unit, &description, slice) {
        // Names only; no environment values ever reach this line.
        logging::warn(&format!(
            "app: {unit}: {err}; launching {} without a scope",
            parsed.command
        ));
    }

    exec_or_error(exec, &resolved, &parsed.args)
}

fn exec_or_error(exec: &dyn Exec, program: &Path, args: &[String]) -> ExitCode {
    let err = exec.exec(program, args, LISTEN_VARS);
    match err.kind() {
        io::ErrorKind::NotFound => ExitCode::from(127),
        _ => {
            logging::error(&format!("app: cannot execute {}: {err}", program.display()));
            ExitCode::from(126)
        }
    }
}

struct Parsed {
    name: Option<String>,
    background: bool,
    command: String,
    args: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<Parsed, String> {
    let mut name = None;
    let mut background = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--name" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--name needs a value".to_string())?;
                name = Some(value.clone());
                index += 1;
            }
            "--background" => {
                background = true;
                index += 1;
            }
            "--" => {
                index += 1;
                break;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option before --: {other}"));
            }
            other => return Err(format!("expected -- before the command, got {other}")),
        }
    }
    let command = args
        .get(index)
        .ok_or_else(|| "missing command after --".to_string())?
        .clone();
    let rest = args[index + 1..].to_vec();
    Ok(Parsed {
        name,
        background,
        command,
        args: rest,
    })
}

fn command_basename(command: &str) -> &str {
    command.rsplit('/').next().unwrap_or(command)
}

/// Escapes one unit-name component. `-` becomes `\x2d` so a name can never
/// add a hierarchy level, and `/` becomes `\x2f`; everything outside the
/// conservative unit-name set is hex-escaped.
fn escape_component(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        if matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b':' | b'_' | b'.'
        ) {
            if out.len() + 1 > MAX_NAME {
                break;
            }
            out.push(byte as char);
        } else {
            let piece = format!("\\x{byte:02x}");
            if out.len() + piece.len() > MAX_NAME {
                break;
            }
            out.push_str(&piece);
        }
    }
    if out.is_empty() {
        "app".to_string()
    } else {
        out
    }
}

fn random_suffix() -> io::Result<String> {
    let mut bytes = [0u8; 4];
    getrandom(&mut bytes[..], GetRandomFlags::empty())?;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    ))
}

#[derive(Debug, PartialEq, Eq)]
enum ResolveError {
    NoPath,
    NotFound,
    NotExecutable,
}

fn resolve_command(command: &str, path: Option<&OsStr>) -> Result<PathBuf, ResolveError> {
    if command.contains('/') {
        let path = PathBuf::from(command);
        return match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() && is_executable(&metadata) => Ok(path),
            Ok(_) => Err(ResolveError::NotExecutable),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Err(ResolveError::NotFound),
            Err(_) => Err(ResolveError::NotExecutable),
        };
    }

    // No compiled-in default: an absent or empty PATH is an error, never a
    // Debian guess. `/usr/local/bin:/usr/bin:/bin` does not exist on NixOS.
    let path = path
        .filter(|value| !value.is_empty())
        .ok_or(ResolveError::NoPath)?;
    let mut saw_non_executable = false;
    for dir in path_dirs(path) {
        let candidate = dir.join(command);
        match std::fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_file() && is_executable(&metadata) => {
                return Ok(candidate);
            }
            Ok(_) => saw_non_executable = true,
            Err(_) => {}
        }
    }
    if saw_non_executable {
        Err(ResolveError::NotExecutable)
    } else {
        Err(ResolveError::NotFound)
    }
}

/// `PATH` entries, with the empty entry skipped. POSIX says an empty entry
/// means the current directory; in a launcher that is a trap, not a feature.
fn path_dirs(path: &OsStr) -> impl Iterator<Item = PathBuf> {
    std::env::split_paths(path).filter(|dir| !dir.as_os_str().is_empty())
}

fn is_executable(metadata: &std::fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct SuccessScope;
    impl ScopeStarter for SuccessScope {
        fn start_scope(&self, _unit: &str, _description: &str, _slice: &str) -> Result<(), String> {
            Ok(())
        }
    }

    struct FailingScope;
    impl ScopeStarter for FailingScope {
        fn start_scope(&self, _unit: &str, _description: &str, _slice: &str) -> Result<(), String> {
            Err("manager unavailable".to_string())
        }
    }

    struct RecordingScope(RefCell<Option<(String, String, String)>>);
    impl ScopeStarter for RecordingScope {
        fn start_scope(&self, unit: &str, description: &str, slice: &str) -> Result<(), String> {
            *self.0.borrow_mut() =
                Some((unit.to_string(), description.to_string(), slice.to_string()));
            Ok(())
        }
    }

    struct RecordingExec {
        program: RefCell<Option<PathBuf>>,
        args: RefCell<Option<Vec<String>>>,
        strip: RefCell<Option<Vec<String>>>,
        error: io::ErrorKind,
    }

    impl RecordingExec {
        fn new(error: io::ErrorKind) -> Self {
            Self {
                program: RefCell::new(None),
                args: RefCell::new(None),
                strip: RefCell::new(None),
                error,
            }
        }
    }

    impl Exec for RecordingExec {
        fn exec(&self, program: &Path, args: &[String], strip: &[&str]) -> io::Error {
            *self.program.borrow_mut() = Some(program.to_path_buf());
            *self.args.borrow_mut() = Some(args.to_vec());
            *self.strip.borrow_mut() = Some(strip.iter().map(|s| s.to_string()).collect());
            io::Error::from(self.error)
        }
    }

    /// An absolute, executable command that exists in any build sandbox.
    /// The old `/bin/sleep` is not present in a Nix build.
    fn test_command() -> String {
        std::env::current_exe()
            .expect("own test executable")
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn escapes_dashes_and_slashes() {
        assert_eq!(escape_component("foo-bar"), "foo\\x2dbar");
        assert_eq!(escape_component("../x"), "..\\x2fx");
        assert_eq!(escape_component("héllo"), "h\\xc3\\xa9llo");
    }

    #[test]
    fn name_is_capped_and_never_empty() {
        let long = escape_component(&"a".repeat(200));
        assert_eq!(long.len(), MAX_NAME);
        assert_eq!(escape_component("/"), "\\x2f");
        assert_eq!(escape_component(""), "app");
    }

    #[test]
    fn default_name_is_the_command_basename() {
        assert_eq!(command_basename("/usr/bin/ghostty"), "ghostty");
        assert_eq!(command_basename("ghostty"), "ghostty");
    }

    #[test]
    fn odd_argument_passes_through_unchanged() {
        let scope = RecordingScope(RefCell::new(None));
        let exec = RecordingExec::new(io::ErrorKind::NotFound);
        let code = run_with(
            &[
                "--name".into(),
                "sleeper".into(),
                "--".into(),
                test_command(),
                "30".into(),
                "a b;c".into(),
            ],
            &scope,
            &exec,
        );
        assert_eq!(code, ExitCode::from(127));
        assert_eq!(
            exec.args.borrow().as_deref(),
            Some(&["30".to_string(), "a b;c".to_string()][..])
        );
        let (unit, _description, slice) = scope.0.borrow().clone().expect("scope started");
        assert!(unit.starts_with("app-gimbal-sleeper-"));
        assert!(unit.ends_with(".scope"));
        assert_eq!(slice, APP_SLICE);
    }

    #[test]
    fn background_uses_the_background_slice() {
        let scope = RecordingScope(RefCell::new(None));
        let exec = RecordingExec::new(io::ErrorKind::NotFound);
        let code = run_with(
            &[
                "--background".into(),
                "--".into(),
                test_command(),
                "1".into(),
            ],
            &scope,
            &exec,
        );
        assert_eq!(code, ExitCode::from(127));
        assert_eq!(
            scope.0.borrow().as_ref().expect("scope").2,
            BACKGROUND_SLICE
        );
    }

    #[test]
    fn scope_failure_still_execs() {
        let exec = RecordingExec::new(io::ErrorKind::NotFound);
        let code = run_with(
            &["--".into(), test_command(), "1".into()],
            &FailingScope,
            &exec,
        );
        assert_eq!(code, ExitCode::from(127));
        assert_eq!(
            exec.program.borrow().as_deref(),
            Some(Path::new(&test_command()))
        );
    }

    #[test]
    fn listen_names_are_stripped() {
        let exec = RecordingExec::new(io::ErrorKind::PermissionDenied);
        let code = run_with(&["--".into(), test_command()], &SuccessScope, &exec);
        assert_eq!(code, ExitCode::from(126));
        assert_eq!(
            exec.strip.borrow().as_deref(),
            Some(
                &[
                    "LISTEN_FDS".to_string(),
                    "LISTEN_PID".to_string(),
                    "LISTEN_FDNAMES".to_string(),
                    "LISTEN_PIDFDID".to_string(),
                ][..]
            )
        );
    }

    #[test]
    fn exit_codes_distinguish_missing_and_not_executable() {
        let missing = RecordingExec::new(io::ErrorKind::NotFound);
        assert_eq!(
            run_with(&["--".into(), test_command()], &SuccessScope, &missing),
            ExitCode::from(127)
        );
        let denied = RecordingExec::new(io::ErrorKind::PermissionDenied);
        assert_eq!(
            run_with(&["--".into(), test_command()], &SuccessScope, &denied),
            ExitCode::from(126)
        );
    }

    #[test]
    fn rejects_missing_separator_and_missing_command() {
        assert!(parse_args(&["ghostty".into()]).is_err());
        assert!(parse_args(&["--".into()]).is_err());
        assert!(parse_args(&["--bogus".into(), "--".into(), "x".into()]).is_err());
        let parsed = parse_args(&["--".into(), "x".into(), "-v".into()]).expect("parsed");
        assert_eq!(parsed.args, vec!["-v".to_string()]);
    }

    #[test]
    fn empty_path_entries_are_skipped() {
        assert_eq!(
            path_dirs(OsStr::new(":/usr/bin::/bin:")).collect::<Vec<_>>(),
            vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")]
        );
        assert_eq!(path_dirs(OsStr::new(":")).count(), 0);
    }

    #[test]
    fn missing_path_is_a_clear_error_not_a_debian_guess() {
        assert_eq!(resolve_command("ghostty", None), Err(ResolveError::NoPath));
        assert_eq!(
            resolve_command("ghostty", Some(OsStr::new(""))),
            Err(ResolveError::NoPath)
        );
        // An absolute command still resolves without any PATH at all.
        let own = std::env::current_exe().expect("own executable");
        assert_eq!(resolve_command(own.to_str().unwrap(), None), Ok(own));
    }

    #[test]
    fn wrappers_dir_is_moved_to_the_front() {
        assert_eq!(
            prepend_dir(
                vec![
                    PathBuf::from("/run/current-system/sw/bin"),
                    PathBuf::from(WRAPPERS_DIR),
                    PathBuf::from("/home/kyle/.nix-profile/bin"),
                ],
                PathBuf::from(WRAPPERS_DIR),
            ),
            vec![
                PathBuf::from(WRAPPERS_DIR),
                PathBuf::from("/run/current-system/sw/bin"),
                PathBuf::from("/home/kyle/.nix-profile/bin"),
            ]
        );
        // A PATH that already starts with the wrappers directory is unchanged.
        let path = OsStr::new("/run/wrappers/bin:/run/current-system/sw/bin");
        assert_eq!(
            std::env::join_paths(prepend_dir(
                std::env::split_paths(path).collect(),
                PathBuf::from(WRAPPERS_DIR),
            ))
            .unwrap(),
            OsString::from("/run/wrappers/bin:/run/current-system/sw/bin")
        );
    }

    #[test]
    fn path_resolution_uses_the_given_path() {
        let dir = std::env::temp_dir().join(format!("gimbal-app-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let executable = dir.join("runnable");
        std::fs::write(&executable, b"#!/bin/true\n").expect("write");
        let mut permissions = std::fs::metadata(&executable)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&executable, permissions).expect("chmod");
        let plain = dir.join("plain");
        std::fs::write(&plain, b"x").expect("write");

        let path = std::ffi::OsString::from(dir.as_os_str());
        assert_eq!(
            resolve_command("runnable", Some(&path)),
            Ok(executable.clone())
        );
        assert_eq!(
            resolve_command("plain", Some(&path)),
            Err(ResolveError::NotExecutable)
        );
        assert_eq!(
            resolve_command("missing", Some(&path)),
            Err(ResolveError::NotFound)
        );
        assert_eq!(
            resolve_command(executable.to_str().unwrap(), None),
            Ok(executable)
        );

        let _ = std::fs::remove_file(&plain);
        let _ = std::fs::remove_file(dir.join("runnable"));
        let _ = std::fs::remove_dir(&dir);
    }
}
