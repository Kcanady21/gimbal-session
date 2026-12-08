//! gimbal-session: the session manager for Mango.
//!
//! S1 implements start, stop, status, the internal finalize/watch helpers,
//! and selftest. S2 adds `app`. The NixOS branch drops the S3/S4 update gate
//! (canary, `check-update`, apt hook, manifest, run records and the greetd/PAM
//! walk): NixOS generations and the `nixosTest` replace it.

mod app;
mod compositor;
mod config;
mod env;
mod fallback;
mod gpu;
mod logging;
mod logind;
mod process;
mod selftest;
mod units;

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FlockOperation, Mode};

use rustix::process::{Pid, PidfdFlags, Signal, Uid, kill_process, pidfd_open, test_kill_process};

use crate::compositor::mango;
use crate::config::Config;
use crate::env::Record;
use crate::process::{FileIdentity, ProcessId};
use crate::units::{
    APP_SLICE, AUTOSTART_TARGET, BACKGROUND_SLICE, MANGO_UNIT, PRE_TARGET, SESSION_TARGET,
};

/// Internal switch used only by `selftest` when it spawns a real `start`.
/// Honoured only when the test host has opted in by creating
/// `/etc/gimbal-session/selftest-allowed`.
pub const SELFTEST_ENV: &str = "GIMBAL_SESSION_SKIP_LOGIND_CHECK";
pub const SELFTEST_ALLOWED: &str = "/etc/gimbal-session/selftest-allowed";

const FINALIZE_MAX: usize = 64 * 1024;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    match command {
        Some("start") if args.len() == 1 => cmd_start(),
        Some("stop") if args.len() == 1 => cmd_stop(),
        Some("switch-card") if args.len() == 1 => cmd_switch_card(),
        Some("status") if args.len() == 1 => cmd_status(),
        Some("selftest") if args.len() == 1 => selftest::run(),
        Some("finalize") if args.len() == 1 => cmd_finalize(),
        Some("watch") if args.len() == 2 => match args[1].parse::<i32>() {
            Ok(pid) if pid > 0 => cmd_watch(pid),
            _ => usage("watch needs a positive PID"),
        },
        Some("app") => app::run(&args[1..]),
        Some("help") | Some("-h") | Some("--help") if args.len() == 1 => {
            print_usage();
            ExitCode::SUCCESS
        }
        None => usage("missing subcommand"),
        Some(other) => usage(&format!("unknown subcommand or arguments: {other}")),
    }
}

fn print_usage() {
    eprintln!(
        "usage: gimbal-session start | stop | switch-card | status | selftest | finalize\n\
         app [--name <id>] [--background] -- <cmd> [args...]\n\
         internal: watch <pid>"
    );
}

fn usage(message: &str) -> ExitCode {
    eprintln!("gimbal-session: error: {message}");
    print_usage();
    ExitCode::from(2)
}

fn failure(message: &str) -> ExitCode {
    logging::error(message);
    ExitCode::FAILURE
}

fn load_config() -> Config {
    let (cfg, warnings) = Config::load();
    for warning in warnings {
        logging::warn(&warning);
    }
    cfg
}

fn selftest_allowed() -> bool {
    Path::new(SELFTEST_ALLOWED).is_file()
}

fn process_alive(id: &ProcessId) -> bool {
    id.is_alive()
}

// ---------------------------------------------------------------------------
// start

/// What a bad binary path means for `start` (design §7.2 / R3).
///
/// A missing or unusable compositor with a usable fallback is a failure
/// *before* readiness: mark it and `exec` the fallback, exactly as a readiness
/// failure does. If the fallback is unusable there is nothing safe to fall back
/// to, so `start` keeps the clean "configuration error" exit it always used.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StartPaths {
    Ready,
    UseFallback(String),
    ConfigError(String),
}

fn check_start_paths(cfg: &Config) -> StartPaths {
    // The combined validator is the fast path and keeps the "both paths must
    // be configured" rule in one place. Only on failure do we need to know
    // which one is bad, to decide whether a safe fallback still exists.
    if let Err(err) = cfg.validate_binary_paths() {
        let compositor = Config::validate_binary_path("compositor.path", &cfg.compositor_path);
        let fallback = Config::validate_binary_path("fallback.path", &cfg.fallback_path);
        return match (compositor, fallback) {
            // Only the compositor is bad: the fallback can still run the login.
            (Err(reason), Ok(())) => StartPaths::UseFallback(reason),
            (Ok(()), Err(reason)) => StartPaths::ConfigError(reason),
            // Both are bad: report the compositor first, as the old combined
            // validation did, and exit cleanly.
            (Err(reason), Err(_)) => StartPaths::ConfigError(reason),
            (Ok(()), Ok(())) => StartPaths::ConfigError(err),
        };
    }
    StartPaths::Ready
}

fn cmd_start() -> ExitCode {
    let marker = fallback::state_path();
    logging::start_log(&marker);
    let cfg = load_config();
    match check_start_paths(&cfg) {
        StartPaths::Ready => {}
        StartPaths::UseFallback(reason) => {
            // Only compositor.path is invalid. Log the reason and take the
            // same path as a readiness failure (teardown, marker, exec).
            return start_failed(&cfg, &format!("configuration error: {reason}"));
        }
        StartPaths::ConfigError(reason) => {
            return failure(&format!("configuration error: {reason}"));
        }
    }
    logging::info(&format!(
        "compositor argv: {}",
        mango::describe_argv(&cfg.compositor_path)
    ));
    let me = match ProcessId::current() {
        Some(me) => me,
        None => return failure("cannot read this process's /proc entry"),
    };
    let dir = env::session_dir();
    if let Err(err) = env::prepare_session_dir(&dir) {
        return failure(&format!("cannot prepare session directory: {err}"));
    }

    // 1. Stale state: under linger the runtime dir survives logout.
    match env::read_record(&env::record_path()) {
        Ok(Some(record)) => {
            if process_alive(&record.start) {
                return failure("another gimbal-session start is already running");
            }
            logging::info("found a stale teardown record; tearing it down first");
            if let Err(err) = teardown(Origin::Stale) {
                logging::warn(&format!("stale teardown failed: {err}"));
            }
        }
        Ok(None) => {}
        Err(err) => logging::warn(&format!("cannot read teardown record: {err}")),
    }

    // Refuse a second start even before a teardown record exists.
    if let Ok(Some(running)) = env::read_start_pid()
        && process_alive(&running)
        && running.pid != me.pid
    {
        return failure("another gimbal-session start is already running");
    }
    if let Err(err) = env::write_start_pid(&me) {
        logging::warn(&format!("cannot write start pid: {err}"));
    }

    // 2. Refuse a second graphical session.
    if std::env::var(SELFTEST_ENV).as_deref() == Ok("1") && selftest_allowed() {
        logging::info("selftest mode: logind check skipped");
    } else {
        match logind::connection() {
            Ok(conn) => match logind::check(&conn) {
                Ok(check) => {
                    if check.is_conflict() {
                        let ids: Vec<String> = check
                            .conflicts
                            .iter()
                            .map(|s| format!("{} ({}, {})", s.id, s.kind, s.state))
                            .collect();
                        let _ = std::fs::remove_file(env::start_pid_path());
                        return failure(&format!(
                            "another graphical session is active for this user: {}; not starting a second one",
                            ids.join(", ")
                        ));
                    }
                    if let Some(own) = &check.own {
                        logging::info(&format!(
                            "logind session {} type={} class={} state={}",
                            own.id, own.kind, own.class, own.state
                        ));
                    } else {
                        logging::warn("logind does not know this process's session");
                    }
                }
                Err(err) => logging::warn(&format!("logind check failed: {err}")),
            },
            Err(err) => {
                return start_failed(&cfg, &format!("cannot reach logind: {err}"));
            }
        }
    }

    // 3. After two consecutive failures of the same compositor, go straight to
    // fallback. A different binary identity (a rebuilt or updated Mango) earns
    // one more managed attempt.
    let identity = FileIdentity::of(&cfg.compositor_path);
    let state = fallback::read(&marker);
    if state.should_skip_managed(identity.as_ref()) {
        let reason = state.last_failure_reason().unwrap_or("unknown");
        logging::warn(&format!(
            "{} managed starts failed in a row (last: {reason}); going straight to fallback",
            state.count
        ));
        let _ = std::fs::remove_file(env::start_pid_path());
        fallback::exec_fallback(&cfg.fallback_path);
    }
    if state.count >= 2 {
        logging::info("the compositor changed since the last failure; trying one managed start");
    }

    // 4. The bindpid watcher comes first, so a crash from here on is covered.
    let manager = match units::Manager::connect() {
        Ok(manager) => manager,
        Err(err) => {
            logging::warn(&format!("cannot connect to the user manager: {err}"));
            return start_failed(&cfg, "the systemd user manager is unreachable");
        }
    };
    let watcher = match start_watcher(&manager, me.pid) {
        Ok(watcher) => watcher,
        // Without the watcher a crash or `stop` would leave the environment
        // imported and Mango running, so this is a failed start.
        Err(err) => return start_failed(&cfg, &format!("cannot start the bindpid watcher: {err}")),
    };

    // From here on the session can be switched to another card (S6): the
    // steps run again with the login kept. `switched` is set while starting
    // again after a switch; if the chosen card doesn't come up, wlroots' own
    // choice is tried once before the usual failure path.
    let mut switched = false;
    let mut use_card = true;
    loop {
        // 5. Preparatory target.
        if let Err(err) = manager.start_unit(PRE_TARGET) {
            return start_failed(&cfg, &format!("{PRE_TARGET} failed to start: {err}"));
        }

        // 6. Mango as a transient service, with the readiness pipe at fd 3 for `-r`.
        let session = match Prepared::new(&cfg, use_card) {
            Ok(session) => session,
            Err(err) => return start_failed(&cfg, &format!("cannot prepare readiness: {err}")),
        };

        // 7 + 8. Wait for the `-r` byte and one valid finalize.
        let finalized = match session.wait_for_ready(&manager, &cfg) {
            Ok(vars) => vars,
            Err(reason) if switched && use_card => {
                logging::warn(&format!(
                    "switching cards: Mango didn't start ({reason}); trying wlroots' own choice"
                ));
                drop(session);
                if let Err(err) = teardown(Origin::Switch) {
                    logging::warn(&format!("teardown before the retry: {err}"));
                }
                use_card = false;
                continue;
            }
            Err(reason) => return start_failed(&cfg, &reason),
        };

        // 9 + 10. Import, record, then the session target.
        if let Err(err) = import_environment(&manager, &finalized, &cfg, &me, &watcher) {
            return start_failed(&cfg, &format!("environment import failed: {err}"));
        }
        if let Err(err) = manager.start_unit(SESSION_TARGET) {
            return start_failed(&cfg, &format!("{SESSION_TARGET} failed to start: {err}"));
        }

        // 11. Ready.
        let failures = state.failures_since_success();
        if let Err(err) = fallback::record_success(&marker) {
            logging::warn(&format!("cannot update fallback marker: {err}"));
        }
        logging::info(&format!(
            "ready: {} names imported, {} active",
            finalized.len(),
            SESSION_TARGET
        ));
        // `xdg-desktop-autostart.target` has RefuseManualStart=yes, so it cannot be
        // started with StartUnit. `gimbal-session.target` carries
        // Wants=xdg-desktop-autostart.target; systemd starts it as a dependency of
        // the target above. Wants= keeps a failure non-fatal: the session is
        // already ready, so only the state is logged.
        match manager.unit_active_state(AUTOSTART_TARGET) {
            Ok(state) => {
                // An inactive target with a queued job is still starting, not a
                // failure (review N1).
                let job = manager.unit_job_id(AUTOSTART_TARGET).unwrap_or(None);
                let (warning, line) = autostart_line(&state, job);
                if warning {
                    logging::warn(&line);
                } else {
                    logging::info(&line);
                }
            }
            Err(err) => logging::warn(&format!(
                "cannot read {AUTOSTART_TARGET} state: {err}; the session is ready anyway"
            )),
        }
        if failures > 0 {
            let reason = state.last_failure_reason().unwrap_or("unknown").to_string();
            std::thread::spawn(move || {
                if let Ok(manager) = units::Manager::connect() {
                    manager.notify(
                    "Gimbal session recovered",
                    &format!(
                        "The managed session failed {failures} time(s) before this one. Last reason: {reason}."
                    ),
                );
                }
            });
        }

        // Wait for Mango to stop, or for `switch-card` (S6). A crash here is the
        // watcher's job; a `stop` signal also ends this process and the watcher
        // cleans up. Only an explicit request through the control socket starts
        // Mango again (requirement 6 still holds for crashes).
        let control = bind_control();
        let end = match manager.unit_main_pid(MANGO_UNIT) {
            Ok(Some(pid)) => match pidfd_open(Pid::from_raw(pid).unwrap(), PidfdFlags::empty()) {
                Ok(pidfd) => wait_for_end(pidfd, control.as_ref()),
                Err(_) => End::Exited,
            },
            Ok(None) => {
                logging::warn("Mango is already gone after readiness");
                End::Exited
            }
            Err(err) => {
                logging::warn(&format!("cannot read Mango's main PID: {err}"));
                End::Exited
            }
        };
        drop(control);
        let _ = std::fs::remove_file(env::control_path());
        match end {
            End::Exited => break,
            End::Switch => {
                logging::info(
                    "switch-card: closing the desktop and starting it again on the chosen card; the login stays",
                );
                if let Err(err) = teardown(Origin::Switch) {
                    logging::warn(&format!("switch teardown: {err}"));
                }
                switched = true;
                use_card = true;
            }
        }
    }

    if let Err(err) = teardown(Origin::Start) {
        logging::warn(&format!("teardown failed: {err}"));
    }
    ExitCode::SUCCESS
}

/// How the start log reports `xdg-desktop-autostart.target` (review N1).
///
/// A target reads `inactive` until its start job finishes. With the job still
/// queued behind `graphical-session.target` and the autostart entry, that is
/// `starting`, not a failure. Only a failed state, or `inactive` with no job
/// at all, is worth a warning.
fn autostart_line(state: &str, job: Option<u32>) -> (bool, String) {
    match state {
        "failed" => (
            true,
            format!("{AUTOSTART_TARGET} failed; the session is ready anyway"),
        ),
        "inactive" => match job {
            Some(job) => (
                false,
                format!("{AUTOSTART_TARGET}: starting (job {job} queued)"),
            ),
            None => (
                true,
                format!(
                    "{AUTOSTART_TARGET}: inactive with no queued job; the session is ready anyway"
                ),
            ),
        },
        _ => (false, format!("{AUTOSTART_TARGET}: {state}")),
    }
}

fn start_watcher(manager: &units::Manager, start_pid: i32) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let args = vec!["watch".to_string(), start_pid.to_string()];
    let exec = units::exec_start(&exe, &args)?;
    let mut environment = Vec::new();
    for name in [
        "XDG_RUNTIME_DIR",
        "XDG_STATE_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
        "PATH",
        "HOME",
    ] {
        if let Ok(value) = std::env::var(name) {
            environment.push((name.to_string(), value));
        }
    }
    let props =
        units::base_service_properties("gimbal-session bindpid watcher", exec, &environment, None);
    let unit = units::watcher_unit(start_pid);
    manager.start_transient(&unit, props)?;
    Ok(unit)
}

fn start_failed(cfg: &Config, reason: &str) -> ExitCode {
    let reason = fallback::clean_reason(reason);
    logging::error(&format!("managed start failed before readiness: {reason}"));
    if let Err(err) = teardown(Origin::Start) {
        logging::warn(&format!("teardown after failed start: {err}"));
    }
    let marker = fallback::state_path();
    if let Err(err) =
        fallback::record_failure(&marker, &reason, FileIdentity::of(&cfg.compositor_path))
    {
        logging::warn(&format!("cannot update fallback marker: {err}"));
    }
    logging::warn(&format!("falling back to {}", cfg.fallback_path.display()));
    fallback::exec_fallback(&cfg.fallback_path);
}

pub(crate) fn import_environment(
    manager: &units::Manager,
    finalized: &[(String, String)],
    cfg: &Config,
    me: &ProcessId,
    watcher: &str,
) -> Result<Record, String> {
    let allow = cfg.allowlist();
    let filtered: Vec<(String, String)> = finalized
        .iter()
        .filter(|(name, value)| allow.contains(name) && env::sanitize(name, value))
        .cloned()
        .collect();
    let manager_env = manager.environment()?;
    let record = Record::new(MANGO_UNIT, *me, watcher, &manager_env, &filtered);
    // The record must exist before anything changes.
    env::write_record(&env::record_path(), &record)
        .map_err(|e| format!("cannot write teardown record: {e}"))?;
    manager.set_environment(&filtered)?;
    if let Err(err) = manager.set_activation_environment(&filtered) {
        logging::warn(&format!("D-Bus activation environment: {err}"));
    }
    logging::info(&format!(
        "imported {} names: {}",
        filtered.len(),
        filtered
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    ));
    Ok(record)
}

/// Mango's readiness pipe and finalize socket, created before the unit starts.
struct Prepared {
    ready: OwnedFd,
    listener: UnixListener,
}

impl Prepared {
    fn new(cfg: &Config, use_card: bool) -> Result<Self, String> {
        let dir = env::session_dir();
        env::prepare_session_dir(&dir).map_err(|e| format!("session directory: {e}"))?;
        // The write end goes to Mango through ExtraFileDescriptors; systemd
        // places it at fd 3, which is what `-r 3` expects. The read end stays
        // here. This replaces S1's FIFO + exec-fd3 shim. systemd sets the
        // LISTEN_* names whenever it passes extra descriptors, so the Mango
        // unit unsets them (see `compositor::mango`).
        let (ready, ready_write) =
            rustix::pipe::pipe().map_err(|e| format!("readiness pipe: {e}"))?;

        let socket = env::socket_path();
        let _ = std::fs::remove_file(&socket);
        let old = rustix::process::umask(Mode::from_bits_truncate(0o077));
        let listener = UnixListener::bind(&socket);
        rustix::process::umask(old);
        let listener = listener.map_err(|e| format!("finalize socket: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("finalize socket: {e}"))?;

        let manager = units::Manager::connect().map_err(|e| format!("user manager: {e}"))?;
        // The card Mango draws with (M28 GG10, S6): read at every start, so
        // a switch and the next login both follow `graphics.json`.
        let extra: Vec<(String, String)> = if use_card {
            let (devices, words) = gpu::for_start();
            logging::info(&format!("drawing card: {words}"));
            devices
                .map(|d| vec![("WLR_DRM_DEVICES".to_string(), d)])
                .unwrap_or_default()
        } else {
            logging::warn("drawing card: wlroots' own choice (the chosen card didn't start)");
            Vec::new()
        };
        let props = mango::unit_properties(ready_write, &cfg.compositor_path, &extra)?;
        manager.start_transient(MANGO_UNIT, props)?;
        Ok(Self { ready, listener })
    }

    fn wait_for_ready(
        &self,
        manager: &units::Manager,
        cfg: &Config,
    ) -> Result<Vec<(String, String)>, String> {
        let main_pid = match manager.unit_main_pid(MANGO_UNIT) {
            Ok(Some(pid)) => pid,
            Ok(None) => return Err("Mango exited before readiness".into()),
            Err(err) => return Err(format!("cannot read Mango's main PID: {err}")),
        };
        let pidfd = pidfd_open(
            Pid::from_raw(main_pid).ok_or("bad Mango PID")?,
            PidfdFlags::empty(),
        )
        .map_err(|err| format!("pidfd for Mango: {err}"))?;

        let deadline = Instant::now() + cfg.ready_timeout;
        let allow = cfg.allowlist();
        let self_exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let uid = rustix::process::geteuid();

        let mut got_byte = false;
        let mut finalized: Option<Vec<(String, String)>> = None;
        let mut attempts = 0usize;

        while !(got_byte && finalized.is_some()) {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "timed out after {}s waiting for {}",
                    cfg.ready_timeout.as_secs(),
                    if got_byte {
                        "the finalize handshake"
                    } else {
                        "Mango's readiness byte"
                    }
                ));
            }
            let remaining = deadline - now;
            let timeout = Timespec {
                tv_sec: remaining.as_secs() as i64,
                tv_nsec: remaining.subsec_nanos() as i64,
            };

            let ready_fd = self.ready.as_fd();
            let pidfd_ref = pidfd.as_fd();
            let listener_fd = self.listener.as_fd();
            let mut fds = Vec::with_capacity(3);
            if !got_byte {
                fds.push(PollFd::new(&ready_fd, PollFlags::IN | PollFlags::HUP));
            }
            if finalized.is_none() {
                fds.push(PollFd::new(&listener_fd, PollFlags::IN));
            }
            fds.push(PollFd::new(&pidfd_ref, PollFlags::IN));

            match poll(&mut fds, Some(&timeout)) {
                Ok(0) => continue,
                Ok(_) => {}
                Err(err) if err == rustix::io::Errno::INTR => continue,
                Err(err) => return Err(format!("poll: {err}")),
            }

            let mut index = 0;
            let pid_index = fds.len() - 1;
            if !got_byte {
                let revents = fds[index].revents();
                index += 1;
                if revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                    let byte = read_ready_byte(self.ready.as_fd())?;
                    if byte != b"\n" {
                        return Err("readiness pipe carried unexpected data".into());
                    }
                    got_byte = true;
                }
            }
            if finalized.is_none() && index < pid_index {
                let revents = fds[index].revents();
                if revents.contains(PollFlags::IN) {
                    attempts += 1;
                    match accept_finalize(&self.listener, main_pid, uid, &self_exe, &allow) {
                        Ok(vars) => finalized = Some(vars),
                        Err(err) => {
                            logging::warn(&format!("rejected finalize: {err}"));
                            if attempts >= 8 {
                                return Err("too many invalid finalize attempts".into());
                            }
                        }
                    }
                }
            }
            if fds[pid_index]
                .revents()
                .intersects(PollFlags::IN | PollFlags::HUP)
            {
                return Err("Mango exited before readiness completed".into());
            }
        }

        // Readiness is complete; the socket must not accept anything else.
        let _ = std::fs::remove_file(env::socket_path());
        Ok(finalized.unwrap_or_default())
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(env::socket_path());
    }
}

fn read_ready_byte(fd: std::os::fd::BorrowedFd<'_>) -> Result<Vec<u8>, String> {
    // `owned_fd` is borrowed: read without taking ownership.
    let mut buf = [0u8; 16];
    let result = rustix::io::read(fd, &mut buf);
    match result {
        Ok(0) => Err("readiness pipe closed without a byte".into()),
        Ok(n) => Ok(buf[..n].to_vec()),
        Err(err) if err == rustix::io::Errno::AGAIN => Err("readiness pipe not ready".into()),
        Err(err) => Err(format!("readiness pipe: {err}")),
    }
}

pub(crate) fn accept_finalize(
    listener: &UnixListener,
    mango_pid: i32,
    expected_uid: Uid,
    self_exe: &Path,
    allow: &[String],
) -> Result<Vec<(String, String)>, String> {
    let fd = listener.as_fd();
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: 5,
        tv_nsec: 0,
    };
    match poll(&mut fds, Some(&timeout)) {
        Ok(0) => return Err("timed out waiting for a finalize connection".into()),
        Ok(_) => {}
        Err(err) if err == rustix::io::Errno::INTR => {
            return Err("interrupted while waiting for finalize".into());
        }
        Err(err) => return Err(format!("poll on finalize socket: {err}")),
    }
    let (mut stream, _addr) = listener.accept().map_err(|e| format!("accept: {e}"))?;
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("accepted socket: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("accepted socket: {e}"))?;

    let cred =
        rustix::net::sockopt::socket_peercred(&stream).map_err(|e| format!("SO_PEERCRED: {e}"))?;
    if cred.uid != expected_uid {
        return Err("peer uid does not match".into());
    }
    let peer_pid = cred.pid.as_raw_pid();
    if peer_pid <= 0 {
        return Err("peer has no pid".into());
    }
    if !peer_descends_from(peer_pid, mango_pid, self_exe) {
        return Err("peer is not a child of Mango".into());
    }
    // The peer is provably alive here: finalize waits for our ack before it
    // exits, so /proc/<peer> cannot disappear between the checks and the read.
    let Some(peer) = Pid::from_raw(peer_pid) else {
        return Err("peer has no pid".into());
    };
    if test_kill_process(peer).is_err() {
        return Err("peer exited before the finalize message was read".into());
    }

    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if data.len() > FINALIZE_MAX {
                    return Err("finalize message too large".into());
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(err) => return Err(format!("reading finalize message: {err}")),
        }
    }
    let vars = parse_finalize(&data, allow)?;
    if let Err(err) = stream.write_all(b"K") {
        return Err(format!("cannot acknowledge finalize: {err}"));
    }
    Ok(vars)
}

/// `peer` must be Mango's own child, or one `/bin/sh` hop below it. dash does
/// not exec a `-c` command in place, so `finalize` is normally a grandchild.
fn peer_descends_from(peer: i32, mango: i32, self_exe: &Path) -> bool {
    if !peer_exe_is(peer, self_exe) {
        return false;
    }
    let Some(parent) = read_ppid(peer) else {
        return false;
    };
    if parent == mango {
        return true;
    }
    if is_shell(parent) {
        return read_ppid(parent) == Some(mango);
    }
    false
}

fn peer_exe_is(pid: i32, expected: &Path) -> bool {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(path) => crate::process::exe_link_matches(&path, expected),
        Err(_) => false,
    }
}

fn is_shell(pid: i32) -> bool {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(path) => matches!(
            path.to_str(),
            Some("/usr/bin/dash") | Some("/bin/dash") | Some("/bin/sh") | Some("/usr/bin/sh") // shell-grep allow: detection only, never executed
        ),
        Err(_) => false,
    }
}

/// Read `PPid` from `/proc/<pid>/stat`. The comm field can contain spaces and
/// parentheses, so parse after the last `)`.
fn read_ppid(pid: i32) -> Option<i32> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &text[text.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

fn parse_finalize(data: &[u8], allow: &[String]) -> Result<Vec<(String, String)>, String> {
    if data.is_empty() {
        return Err("empty finalize message".into());
    }
    if !data.ends_with(&[0]) {
        return Err("finalize message is not NUL terminated".into());
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for item in data[..data.len() - 1].split(|b| *b == 0) {
        let text = std::str::from_utf8(item).map_err(|_| "finalize entry is not UTF-8")?;
        let (name, value) = text
            .split_once('=')
            .ok_or("finalize entry is not NAME=VALUE")?;
        if !allow.iter().any(|n| n == name) {
            return Err(format!("name {name} is not allowlisted"));
        }
        if !env::sanitize(name, value) {
            return Err(format!("name {name} failed validation"));
        }
        if out.iter().any(|(n, _)| n == name) {
            return Err(format!("name {name} appears twice"));
        }
        out.push((name.to_string(), value.to_string()));
    }
    if out.is_empty() {
        return Err("finalize message has no allowed names".into());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// finalize (internal, run by Mango's `-s`)

fn cmd_finalize() -> ExitCode {
    // stdin is Mango's status pipe. Replace it with /dev/null at once, without
    // reading or closing it: closing fd 0 would let the next socket take that
    // number.
    if let Err(err) = detach_stdin() {
        return failure(&format!("cannot detach stdin: {err}"));
    }

    let cfg = load_config();
    let allow = cfg.allowlist();
    let vars = config::collect_allowed(&allow);
    let mut payload = Vec::new();
    for (name, value) in &vars {
        payload.extend_from_slice(name.as_bytes());
        payload.push(b'=');
        payload.extend_from_slice(value.as_bytes());
        payload.push(0);
    }
    if payload.len() > FINALIZE_MAX {
        return failure("finalize message would be too large");
    }
    if payload.is_empty() {
        return failure("finalize has nothing to send");
    }

    let mut stream = match UnixStream::connect(env::socket_path()) {
        Ok(stream) => stream,
        Err(err) => return failure(&format!("cannot connect to start: {err}")),
    };
    if let Err(err) = stream.write_all(&payload) {
        return failure(&format!("cannot send finalize: {err}"));
    }
    // The server reads until EOF, so end our write side but keep reading.
    let _ = stream.shutdown(std::net::Shutdown::Write);
    // Wait for start's one-byte ack. `start` keeps us alive while it checks
    // our /proc entry, then acks; exiting immediately would race that check.
    let mut ack = [0u8; 1];
    let accepted = match stream.set_read_timeout(Some(Duration::from_secs(5))) {
        Ok(()) => stream.read_exact(&mut ack).is_ok() && ack[0] == b'K',
        Err(err) => return failure(&format!("cannot set ack timeout: {err}")),
    };
    if !accepted {
        return failure("start did not acknowledge the finalize message");
    }
    ExitCode::SUCCESS
}

/// Point fd 0 at `/dev/null` without closing it.
fn detach_stdin() -> std::io::Result<()> {
    let null = rustix::fs::open(
        "/dev/null",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    rustix::stdio::dup2_stdin(&null)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// stop / teardown

fn cmd_stop() -> ExitCode {
    load_config();
    let record = match env::read_record(&env::record_path()) {
        Ok(record) => record,
        Err(err) => return failure(&format!("cannot read teardown record: {err}")),
    };
    let running = record
        .as_ref()
        .map(|record| record.start)
        .filter(process_alive)
        .or_else(|| env::read_start_pid().ok().flatten().filter(process_alive));
    if let Some(start) = running {
        logging::info("signalling the running start; it will tear down");
        if let Some(pid) = Pid::from_raw(start.pid)
            && let Err(err) = kill_process(pid, Signal::TERM)
        {
            return failure(&format!("cannot signal start: {err}"));
        }
        return ExitCode::SUCCESS;
    }
    match teardown(Origin::Stop) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => failure(&format!("teardown failed: {err}")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Start,
    /// A switch to another card (S6): the login, the start process and its
    /// watcher stay; everything else stops as at logout.
    Switch,
    Stop,
    Watcher,
    Stale,
    Selftest,
}

fn acquire_lock() -> Result<std::fs::File, String> {
    let path = env::lock_path();
    let file = match env::open_lock(&path) {
        Ok(file) => file,
        Err(err) => return Err(format!("cannot open teardown lock: {err}")),
    };
    // A watcher or a signalled `start` may still be tearing down. Wait for it
    // instead of returning success without doing anything: a silent no-op left
    // the session half torn down and every later test ran on that state
    // (canary run 4).
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(file),
            Err(err) if err == rustix::io::Errno::WOULDBLOCK => {
                if Instant::now() >= deadline {
                    return Err("another teardown is still running after 30 s".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => return Err(format!("cannot take teardown lock: {err}")),
        }
    }
}

pub(crate) fn teardown(origin: Origin) -> Result<(), String> {
    // Teardown can run before any start created the directory (the selftest
    // calls it ahead of its first start) and the lock lives inside it.
    env::prepare_session_dir(&env::session_dir()).map_err(|e| format!("session directory: {e}"))?;
    let _lock = acquire_lock()?;
    let manager = match units::Manager::connect() {
        Ok(manager) => manager,
        Err(err) => {
            // Without the manager nothing can be stopped or restored; keep the
            // record so a later teardown can retry the environment restore.
            remove_runtime_files(false, false);
            return Err(format!("user manager: {err}"));
        }
    };
    let record = match env::read_record(&env::record_path()) {
        Ok(record) => record,
        Err(err) => {
            logging::warn(&format!("cannot read teardown record: {err}"));
            None
        }
    };
    let start_pid = env::read_start_pid().ok().flatten();
    let watcher = record
        .as_ref()
        .map(|record| record.watcher.clone())
        .or_else(|| start_pid.map(|start| units::watcher_unit(start.pid)))
        .or_else(|| ProcessId::current().map(|me| units::watcher_unit(me.pid)));

    // Teardown is best-effort: every step runs even when an earlier one fails,
    // so Mango and the targets are never left up because of one D-Bus error.
    let mut errors = Vec::new();

    // Hook point for S2: stop app scopes first. The stop is bounded so a
    // running application can never hold logout past its slice's timeout.
    stop_app_scopes_hook(&manager);

    // The compositor lives in a slice that is `PartOf=graphical-session.target`,
    // which the target stop below propagates to, so Mango may already be gone
    // by the time its own StopUnit is reached. Record which, so a slow logout
    // can be attributed to the target job or to the compositor (review D1).
    if let Ok(state) = manager.unit_active_state(MANGO_UNIT) {
        logging::info(&format!("{MANGO_UNIT} before the target stop: {state}"));
    }

    if let Err(err) = manager.stop_unit(SESSION_TARGET) {
        logging::warn(&format!("stopping {SESSION_TARGET}: {err}"));
        errors.push(format!("stopping {SESSION_TARGET}: {err}"));
    }

    let environment_restored = match restore_environment(&manager) {
        Ok(()) => true,
        Err(err) => {
            logging::warn(&format!("restoring the environment: {err}"));
            errors.push(format!("restoring the environment: {err}"));
            false
        }
    };

    if let Err(err) = manager.stop_unit(MANGO_UNIT) {
        logging::warn(&format!("stopping {MANGO_UNIT}: {err}"));
        errors.push(format!("stopping {MANGO_UNIT}: {err}"));
    }
    if let Err(err) = manager.stop_unit(PRE_TARGET) {
        logging::warn(&format!("stopping {PRE_TARGET}: {err}"));
        errors.push(format!("stopping {PRE_TARGET}: {err}"));
    }

    remove_runtime_files(environment_restored, origin == Origin::Switch);
    if !environment_restored {
        logging::warn(
            "keeping the teardown record; a later teardown will retry the environment restore",
        );
    }

    if origin != Origin::Watcher
        && origin != Origin::Switch
        && let Some(watcher) = watcher
        && let Err(err) = manager.stop_unit(&watcher)
    {
        logging::warn(&format!("stopping {watcher}: {err}"));
        errors.push(format!("stopping {watcher}: {err}"));
    }

    if environment_restored && origin != Origin::Switch {
        let dir = env::session_dir();
        let _ = std::fs::remove_dir(&dir);
    }
    if errors.is_empty() {
        logging::info("teardown complete");
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Remove the runtime files. The teardown record is kept when the environment
/// restore failed, so a later teardown can retry it.
fn remove_runtime_files(remove_record: bool, keep_start: bool) {
    if remove_record {
        let _ = std::fs::remove_file(env::record_path());
    }
    if !keep_start {
        let _ = std::fs::remove_file(env::start_pid_path());
    }
    let _ = std::fs::remove_file(env::socket_path());
    let _ = std::fs::remove_file(env::control_path());
    // An S1 session left this FIFO behind; the readiness path is a pipe now.
    let _ = std::fs::remove_file(env::session_dir().join("ready.fifo"));
}

fn stop_app_scopes_hook(manager: &units::Manager) {
    for slice in [APP_SLICE, BACKGROUND_SLICE] {
        logging::info(&format!("app scopes: stopping {slice}"));
        let started = Instant::now();
        if let Err(err) = manager.stop_unit_bounded(slice, Duration::from_secs(15)) {
            logging::warn(&format!("app scopes: {slice}: {err}; continuing"));
        }
        logging::info(&format!(
            "app scopes: {slice}: stop took {} ms",
            started.elapsed().as_millis()
        ));
    }
}

fn restore_environment(manager: &units::Manager) -> Result<(), String> {
    let record = match env::read_record(&env::record_path()) {
        Ok(Some(record)) => record,
        Ok(None) => return Ok(()),
        Err(err) => return Err(format!("cannot read teardown record: {err}")),
    };

    let mut set = Vec::new();
    let mut unset = Vec::new();
    for (name, previous) in &record.entries {
        match previous {
            env::Previous::Value(value) => set.push((name.clone(), value.clone())),
            env::Previous::Unset => unset.push(name.clone()),
        }
    }

    // The activation environment goes first: the D-Bus daemon forwards
    // `UpdateActivationEnvironment` to the manager as `SetEnvironment`, and an
    // "unset" there is an empty value, which would leave `NAME=` behind in the
    // manager environment (canary run 3). Restoring the manager last overwrites
    // that forward with the exact previous state.
    //
    // This order is only enough if the daemon's forwarded `SetEnvironment`
    // reaches systemd before the reply to our `UpdateActivationEnvironment`.
    // dbus-daemon, which the canary and Kyle's desktop run, does that, and
    // test 4 passes repeatedly; dbus-broker has not been tested.
    if !set.is_empty() || !unset.is_empty() {
        let activation_set: Vec<(String, String)> = record
            .entries
            .iter()
            .filter_map(|(name, previous)| match previous {
                env::Previous::Value(value) => Some((name.clone(), value.clone())),
                env::Previous::Unset => None,
            })
            .collect();
        if let Err(err) = manager.set_activation_environment(&activation_set) {
            logging::warn(&format!("restoring D-Bus activation environment: {err}"));
        }
        if let Err(err) = manager.unset_activation_environment(&unset) {
            logging::warn(&format!("restoring D-Bus activation environment: {err}"));
        }
    }
    if !set.is_empty() {
        manager.set_environment(&set)?;
    }
    if !unset.is_empty() {
        manager.unset_environment(&unset)?;
    }
    logging::info(&format!(
        "restored {} names: {}",
        record.entries.len(),
        record.names().join(" ")
    ));
    Ok(())
}

// ---------------------------------------------------------------------------
// watch (internal, the bindpid unit)

fn cmd_watch(pid: i32) -> ExitCode {
    load_config();
    let Some(pid) = Pid::from_raw(pid) else {
        return failure("watch needs a positive PID");
    };
    let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::SRCH) => {
            logging::info("start is already gone; tearing down");
            return match teardown(Origin::Watcher) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => failure(&format!("teardown failed: {err}")),
            };
        }
        Err(err) => return failure(&format!("pidfd_open: {err}")),
    };
    wait_forever(pidfd);
    logging::info("start ended; tearing down");
    match teardown(Origin::Watcher) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => failure(&format!("teardown failed: {err}")),
    }
}

/// How the wait after readiness ended.
enum End {
    /// Mango stopped (logout, `stop`, or a crash).
    Exited,
    /// `gimbal-session switch-card` asked for the desktop on another card.
    Switch,
}

/// The control socket `switch-card` connects to (S6), private to this user.
fn bind_control() -> Option<UnixListener> {
    let path = env::control_path();
    let _ = std::fs::remove_file(&path);
    let old = rustix::process::umask(Mode::from_bits_truncate(0o077));
    let listener = UnixListener::bind(&path);
    rustix::process::umask(old);
    match listener {
        Ok(l) => {
            let _ = l.set_nonblocking(true);
            Some(l)
        }
        Err(err) => {
            logging::warn(&format!(
                "control socket: {err}; switch-card won't work in this session"
            ));
            None
        }
    }
}

/// Waits for Mango's exit or a valid `switch-card` request: same user,
/// exactly `switch-card\n`. Anything else is answered `no` and ignored.
fn wait_for_end(pidfd: OwnedFd, control: Option<&UnixListener>) -> End {
    let me = rustix::process::geteuid();
    loop {
        let pid_fd = pidfd.as_fd();
        let mut fds = vec![PollFd::new(&pid_fd, PollFlags::IN | PollFlags::HUP)];
        let control_fd = control.map(|l| l.as_fd());
        if let Some(fd) = &control_fd {
            fds.push(PollFd::new(fd, PollFlags::IN));
        }
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return End::Exited,
        }
        if fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP) {
            return End::Exited;
        }
        if let Some(l) = control
            && let Ok((mut stream, _)) = l.accept()
        {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let same_user =
                rustix::net::sockopt::socket_peercred(&stream).is_ok_and(|c| c.uid == me);
            let mut buf = [0u8; 32];
            let n = stream.read(&mut buf).unwrap_or(0);
            if same_user && &buf[..n] == b"switch-card\n" {
                let _ = stream.write_all(b"ok\n");
                return End::Switch;
            }
            let _ = stream.write_all(b"no\n");
        }
    }
}

/// `gimbal-session switch-card` (S6): asks the running session to start the
/// desktop again on the card `graphics.json` names. Apps close; the login
/// stays.
fn cmd_switch_card() -> ExitCode {
    let path = env::control_path();
    let mut stream = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(err) => {
            return failure(&format!(
                "no running Gimbal session here to switch ({}: {err})",
                path.display()
            ));
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    if let Err(err) = stream.write_all(b"switch-card\n") {
        return failure(&format!("cannot ask the session: {err}"));
    }
    let mut buf = [0u8; 8];
    match stream.read(&mut buf) {
        Ok(n) if &buf[..n] == b"ok\n" => {
            println!("The desktop is moving to {}.", gpu::for_start().1);
            ExitCode::SUCCESS
        }
        Ok(_) => failure("the session refused the request"),
        Err(err) => failure(&format!("no answer from the session: {err}")),
    }
}

fn wait_forever(pidfd: OwnedFd) {
    loop {
        let fd = pidfd.as_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN | PollFlags::HUP)];
        match poll(&mut fds, None) {
            Ok(_) => return,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return,
        }
    }
}

/// Selftest helper: Mango started exactly as `start` starts it, but without
/// the environment import and without the session target, so test 3 can
/// compare the manager state while it runs.
pub(crate) struct SelftestMango {
    prepared: Prepared,
}

impl SelftestMango {
    pub(crate) fn start(cfg: &Config) -> Result<Self, String> {
        let manager = units::Manager::connect().map_err(|e| format!("user manager: {e}"))?;
        let prepared = Prepared::new(cfg, true)?;
        let vars = prepared.wait_for_ready(&manager, cfg)?;
        logging::info(&format!(
            "selftest Mango ready with {} finalized names",
            vars.len()
        ));
        Ok(Self { prepared })
    }

    /// SIGTERM Mango and wait for the unit to go inactive. Returns the time
    /// from the signal to inactive: this is the stop a real logout performs,
    /// and it had never been measured (review D1).
    pub(crate) fn stop(self) -> Result<Duration, String> {
        let manager = units::Manager::connect().map_err(|e| format!("user manager: {e}"))?;
        let pid = manager
            .unit_main_pid(MANGO_UNIT)?
            .ok_or("Mango disappeared after readiness")?;
        if let Some(pid) = Pid::from_raw(pid) {
            let _ = kill_process(pid, Signal::TERM);
        }
        let started = Instant::now();
        let _prepared = self.prepared;
        manager.wait_inactive(MANGO_UNIT, Duration::from_secs(15))?;
        Ok(started.elapsed())
    }
}

// ---------------------------------------------------------------------------
// status
fn cmd_status() -> ExitCode {
    let cfg = load_config();
    let record = match env::read_record(&env::record_path()) {
        Ok(record) => record,
        Err(err) => {
            logging::warn(&format!("cannot read teardown record: {err}"));
            None
        }
    };
    let running = record
        .as_ref()
        .map(|r| process_alive(&r.start))
        .unwrap_or(false);
    println!("running: {}", if running { "yes" } else { "no" });
    println!("drawing card at the next start: {}", gpu::for_start().1);
    if let Some(record) = &record {
        println!(
            "record start pid: {} (start time {})",
            record.start.pid, record.start.start_time
        );
        println!("record mango unit: {}", record.unit);
        println!("record watcher unit: {}", record.watcher);
        println!("imported: {}", record.names().join(" "));
        if !running {
            println!("record: stale (start is gone)");
        }
    } else {
        println!("record: none");
    }
    if let Ok(Some(start)) = env::read_start_pid()
        && process_alive(&start)
    {
        println!("start pid: {} (start time {})", start.pid, start.start_time);
    }
    println!("mango unit: {MANGO_UNIT}");
    if let Ok(manager) = units::Manager::connect() {
        println!(
            "mango state: {}",
            manager
                .unit_active_state(MANGO_UNIT)
                .unwrap_or_else(|_| "not loaded".into())
        );
        println!(
            "session target: {}",
            manager
                .unit_active_state(SESSION_TARGET)
                .unwrap_or_else(|_| "not loaded".into())
        );
        if let Ok(env) = manager.environment() {
            println!("manager environment: {} names", env.len());
        }
    }
    let state = fallback::read(&fallback::state_path());
    println!("fallback count: {}", state.count);
    if let Some(reason) = state.last_failure_reason() {
        println!("last fallback reason: {reason}");
    }
    let identity = FileIdentity::of(&cfg.compositor_path);
    if state.should_skip_managed(identity.as_ref()) {
        println!("next login: fallback (the same compositor failed twice)");
    } else if state.count >= 2 {
        println!("next login: one managed retry (the compositor changed)");
    } else {
        println!("next login: managed start");
    }
    println!("compositor: {}", cfg.compositor_path.display());
    println!("fallback: {}", cfg.fallback_path.display());
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// A real, executable file that `validate_binary_path` will accept.
    fn executable(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gimbal-start-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/true\n").unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn good_paths_are_ready() {
        let exe = executable("mango-good");
        let cfg = Config {
            compositor_path: exe.clone(),
            fallback_path: exe.clone(),
            ..Default::default()
        };
        assert_eq!(check_start_paths(&cfg), StartPaths::Ready);
        std::fs::remove_file(&exe).unwrap();
    }

    #[test]
    fn bad_compositor_with_good_fallback_uses_the_fallback_path() {
        let exe = executable("mango-fallback");
        let cfg = Config {
            compositor_path: exe.with_file_name("absent-mango"),
            fallback_path: exe.clone(),
            ..Default::default()
        };
        match check_start_paths(&cfg) {
            StartPaths::UseFallback(reason) => {
                assert!(reason.contains("compositor.path"), "{reason}");
                assert!(!reason.contains("fallback.path"), "{reason}");
            }
            other => panic!("expected the fallback path, got {other:?}"),
        }
        std::fs::remove_file(&exe).unwrap();
    }

    #[test]
    fn bad_fallback_is_a_clean_configuration_error() {
        let exe = executable("mango-compositor");
        let cfg = Config {
            compositor_path: exe.clone(),
            fallback_path: exe.with_file_name("absent-fallback"),
            ..Default::default()
        };
        match check_start_paths(&cfg) {
            StartPaths::ConfigError(reason) => {
                assert!(reason.contains("fallback.path"), "{reason}");
            }
            other => panic!("expected a configuration error, got {other:?}"),
        }
        std::fs::remove_file(&exe).unwrap();
    }

    #[test]
    fn both_bad_is_a_clean_configuration_error() {
        let cfg = Config {
            compositor_path: PathBuf::from("/nonexistent/gimbal-test-mango"),
            fallback_path: PathBuf::from("/nonexistent/gimbal-test-fallback"),
            ..Default::default()
        };
        match check_start_paths(&cfg) {
            // The compositor is still reported first, as before.
            StartPaths::ConfigError(reason) => {
                assert!(reason.contains("compositor.path"), "{reason}");
            }
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    #[test]
    fn autostart_inactive_with_a_queued_job_is_starting() {
        assert_eq!(
            autostart_line("inactive", Some(7)),
            (
                false,
                format!("{AUTOSTART_TARGET}: starting (job 7 queued)")
            )
        );
    }

    #[test]
    fn autostart_inactive_without_a_job_is_a_warning() {
        let (warning, line) = autostart_line("inactive", None);
        assert!(warning);
        assert!(line.contains("no queued job"), "{line}");
    }

    #[test]
    fn autostart_failed_is_a_warning_and_active_is_not() {
        assert!(autostart_line("failed", None).0);
        assert!(autostart_line("failed", Some(9)).0);
        assert_eq!(
            autostart_line("active", None),
            (false, format!("{AUTOSTART_TARGET}: active"))
        );
    }
}
