//! Everything Mango-specific: the argv, the readiness pipe, the finalize
//! command, `MANGO_NO_SESSION`, and the environment the unit needs.
//!
//! A later compositor change rewrites only this file.

use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use zbus::Variant;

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

/// Transient-unit properties for Mango.
///
/// Mango's own argv is `-r 3 -s <constant>`. `readiness` is the write end of
/// the readiness pipe; `ExtraFileDescriptors` hands it to the service, where
/// systemd places it at fd 3. S1's `exec-fd3` shim and FIFO are gone.
///
/// systemd also sets the four `LISTEN_*` names whenever it passes extra file
/// descriptors (`exec-invoke.c`, `build_environment`), and every child Mango
/// spawns would inherit them. `UnsetEnvironment` removes them after the
/// manager's own variables are merged, so Mango still gets fd 3 but the names
/// stay out of its environment.
pub fn unit_properties(
    readiness: OwnedFd,
    compositor: &Path,
    extra: &[(String, String)],
) -> Result<Vec<(String, Variant<'static>)>, String> {
    let args = vec![
        "-r".to_string(),
        "3".to_string(),
        "-s".to_string(),
        finalize_command(),
    ];
    let exec = units::exec_start(compositor, &args)?;
    // Extra names for this start only: the card list (M28, S6).
    let mut environment = unit_environment();
    environment.extend(extra.iter().cloned());
    let mut props = units::base_service_properties(
        "Mango (gimbal-session)",
        exec,
        &environment,
        Some("session-graphical.slice"),
    );
    let fds: Vec<(zbus::Fd<'static>, String)> =
        vec![(zbus::Fd::from(readiness), "readiness".to_string())];
    props.push(("ExtraFileDescriptors".into(), Variant::from(fds)));
    let unset: Vec<String> = units::LISTEN_VARS
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    props.push(("UnsetEnvironment".into(), Variant::from(unset)));
    // oomd prefers to kill other cgroups before the compositor. The check only
    // applies when the cgroup owner matches the monitored ancestor's owner,
    // which Mango (a user unit) satisfies.
    props.push((
        "ManagedOOMPreference".into(),
        Variant::from("avoid".to_string()),
    ));
    Ok(props)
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
