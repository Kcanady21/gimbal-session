//! Everything Mango-specific: the argv, the readiness pipe, the finalize
//! command, `MANGO_NO_SESSION`, and the environment the unit needs.
//!
//! A later compositor change rewrites only this file.

use std::ffi::OsStr;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustix::fs::{Mode, OFlags};
use zbus::Variant;

use crate::fdpass;
use crate::units;

/// Absolute path of the installed binary. Overridable only at build time, so
/// the canary build can point at its own install path. Never a PATH lookup.
pub const FINALIZE_PATH: &str = match option_env!("GIMBAL_SESSION_FINALIZE") {
    Some(path) => path,
    None => "/usr/bin/gimbal-session",
};

/// The constant string handed to Mango's `-s`. Mango runs it through
/// `/bin/sh -c`; this is the only shell in the login path, and the string is
/// built from compile-time constants only (design requirement 5).
pub fn finalize_command() -> String {
    format!("{FINALIZE_PATH} finalize")
}

pub const MANGO_NO_SESSION: &str = "MANGO_NO_SESSION";

/// The login environment Mango needs. Everything else is dropped.
///
/// - `XDG_RUNTIME_DIR`, `XDG_SESSION_ID`, `XDG_SEAT`, `XDG_VTNR`,
///   `XDG_SESSION_TYPE`, `XDG_SESSION_CLASS`: Mango and libseat's logind
///   backend use these to find the session and seat. `XDG_SESSION_ID` is what
///   libseat tries first (`libseat/backend/logind.c`, `get_display_session()`),
///   which is how a user service can still reach the seat.
/// - `DBUS_SESSION_BUS_ADDRESS`: Mango talks to the session bus.
/// - `PATH`, `HOME`, `LANG`: normal process basics; Mango's `exec=`/`exec-once`
///   commands and Xwayland need them.
///
/// `MANGO_NO_SESSION=1` is always added, explicitly.
pub const PASS_ENV: &[&str] = &[
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_ID",
    "XDG_SEAT",
    "XDG_VTNR",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_CLASS",
    "DBUS_SESSION_BUS_ADDRESS",
    "PATH",
    "HOME",
    "LANG",
];

pub fn unit_environment() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in PASS_ENV {
        if let Ok(value) = std::env::var(name) {
            out.push((name.to_string(), value));
        }
    }
    if let Ok(value) = std::env::var("LC_ALL") {
        out.push(("LC_ALL".into(), value));
    }
    out.push((MANGO_NO_SESSION.into(), "1".into()));
    out
}

/// Argv for the transient unit's `ExecStart=`: our `exec-fd3` shim, the FIFO,
/// then Mango's own argv (`-r 3 -s <constant>`).
pub fn argv(fifo: &Path, compositor: &Path) -> Vec<String> {
    vec![
        "exec-fd3".into(),
        fifo.to_string_lossy().into_owned(),
        compositor.to_string_lossy().into_owned(),
        "-r".into(),
        "3".into(),
        "-s".into(),
        finalize_command(),
    ]
}

pub fn unit_properties(
    fifo: &Path,
    compositor: &Path,
) -> Result<Vec<(String, Variant<'static>)>, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let args = argv(fifo, compositor);
    let exec = units::exec_start(&exe, &args)?;
    let mut props = units::base_service_properties(
        "Mango (gimbal-session)",
        exec,
        &unit_environment(),
        Some("session-graphical.slice"),
    );
    // oomd prefers to kill other cgroups before the compositor. The check only
    // applies when the cgroup owner matches the monitored ancestor's owner,
    // which Mango (a user unit) satisfies.
    props.push((
        "ManagedOOMPreference".into(),
        Variant::from("avoid".to_string()),
    ));
    Ok(props)
}

/// The internal `exec-fd3` shim. Opens the readiness FIFO for writing (which
/// blocks until `start` has the read end), puts it at fd 3, and replaces this
/// process with Mango so Mango stays the unit's main process.
pub fn exec_fd3(args: &[String]) -> u8 {
    let [fifo, program, rest @ ..] = args else {
        eprintln!("gimbal-session: error: exec-fd3 needs a FIFO and a program");
        return 2;
    };
    let fd = match rustix::fs::open(
        fifo.as_str(),
        OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            eprintln!("gimbal-session: error: cannot open readiness FIFO: {err}");
            return 1;
        }
    };
    if let Err(err) = fdpass::move_to_fd3(fd) {
        eprintln!("gimbal-session: error: cannot move readiness FIFO to fd 3: {err}");
        return 1;
    }
    let err = Command::new(program).args(rest).exec();
    eprintln!("gimbal-session: error: cannot exec compositor: {err}");
    1
}

/// Create a fresh readiness FIFO with mode 0600.
pub fn create_ready_fifo(path: &Path) -> io::Result<()> {
    let _ = std::fs::remove_file(path);
    rustix::fs::mkfifoat(rustix::fs::CWD, path, Mode::from_bits_truncate(0o600))?;
    Ok(())
}

/// Open the read end without blocking on a writer.
pub fn open_ready_fifo(path: &Path) -> io::Result<OwnedFd> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(fd)
}

/// Resolve the path Mango's binary should be executed from, for diagnostics.
pub fn describe_argv(compositor: &Path) -> String {
    let name: &OsStr = compositor.as_os_str();
    format!(
        "{} -r 3 -s {}",
        PathBuf::from(name).display(),
        finalize_command()
    )
}
