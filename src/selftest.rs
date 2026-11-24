//! Contract tests 1–5 and 7–10 from design section 6.3, run against the live
//! user manager. Test 10 is the static greetd, session-entry and PAM check;
//! it reads files and starts nothing.
//!
//! This is destructive by nature, so it refuses to run unless
//! `/etc/gimbal-session/selftest-allowed` exists. Only the canary's throwaway
//! snapshot has that file.

use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, kill_process};
use zbus::Variant;

use crate::env::{self, write_atomic};
use crate::fallback;
use crate::logind;
use crate::process::ProcessId;
use crate::units::{
    self, APP_SLICE, AUTOSTART_TARGET, BACKGROUND_SLICE, MANGO_UNIT, Manager, SESSION_TARGET,
    watcher_unit,
};
use crate::{Origin, SELFTEST_ALLOWED, SELFTEST_ENV, config};

const STUB_UNIT: &str = "gimbal-selftest-stub.service";
const PORTAL_UNIT: &str = "xdg-desktop-portal.service";
const PORTAL_STUB_MARKER: &str = "/etc/gimbal-session/portal-unit-stub";
const FIXTURE_DIR: &str = "/usr/lib/gimbal-session/selftest";
const NEVER_READY: &str = "/usr/lib/gimbal-session/selftest/never-ready";
const EXIT_NOW: &str = "/usr/lib/gimbal-session/selftest/exit-now";
const FALLBACK_RECORDER: &str = "/usr/lib/gimbal-session/selftest/fallback-recorder";
const APP_RECORDER: &str = "/usr/lib/gimbal-session/selftest/app-recorder";
const AUTOSTART_RECORDER: &str = "/usr/lib/gimbal-session/selftest/autostart-recorder";
const AUTOSTART_GNOME_RECORDER: &str = "/usr/lib/gimbal-session/selftest/autostart-recorder-gnome";

/// One `start` child this selftest spawned, with the watcher unit that tears
/// it down when it is signalled.
///
/// Teardown timings are the point of this (review D1). The start child's log
/// lives under `$XDG_RUNTIME_DIR`, which a container discards; the watcher
/// writes to the user journal instead, and that is who runs a `stop`
/// teardown.
struct StartLog {
    path: PathBuf,
    watcher: String,
}

static START_LOGS: Mutex<Vec<StartLog>> = Mutex::new(Vec::new());

fn start_logs() -> MutexGuard<'static, Vec<StartLog>> {
    START_LOGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn run() -> ExitCode {
    if !Path::new(SELFTEST_ALLOWED).is_file() {
        eprintln!("gimbal-session: selftest refuses to run without {SELFTEST_ALLOWED}");
        return ExitCode::from(2);
    }
    if !Path::new(FIXTURE_DIR).is_dir() {
        eprintln!("gimbal-session: selftest fixtures missing from {FIXTURE_DIR}");
        return ExitCode::FAILURE;
    }

    println!("gimbal-session selftest: contract tests 1-10");
    let headless = match ensure_headless() {
        Ok(previous) => previous,
        Err(err) => {
            eprintln!("gimbal-session: selftest: {err}");
            return ExitCode::FAILURE;
        }
    };
    // Keep the host's autostart entries out of every test. They are reviewed
    // in notes/S2.md; running them in the throwaway container would only add
    // unrelated processes and teardown delays. Test 6e adds its own stubs.
    if let Err(err) = hide_host_autostart() {
        eprintln!("gimbal-session: selftest: cannot hide host autostart entries: {err}");
    }

    type TestFn = fn() -> Result<(), String>;
    let tests: [(&str, TestFn); 14] = [
        ("1 logind sessions", test_logind),
        ("2 readiness and finalize", test_readiness),
        ("3 Mango leaves session alone", test_mango_isolated),
        ("4 environment restore", test_environment_restore),
        ("5 target graph", test_target_graph),
        ("6a app scopes", test_app_scopes),
        ("6b oomd preference", test_oom_preference),
        ("6c CPU weights", test_cpu_weights),
        ("6d app teardown order", test_app_teardown_order),
        ("6e autostart", test_autostart),
        ("7 SIGKILL start", test_kill_start),
        ("8 SIGKILL Mango", test_kill_mango),
        ("9 fallback", test_fallback),
        ("10 greetd", test_greetd),
    ];

    let mut failed = 0;
    for (name, test) in tests {
        let first_log = start_logs().len();
        match test() {
            Ok(()) => println!("PASS {name}"),
            Err(err) => {
                println!("FAIL {name}: {err}");
                failed += 1;
            }
        }
        cleanup();
        print_start_logs(first_log);
    }

    restore_headless(headless);
    probe_extra_fds();
    // A probe that cannot see a positive proves nothing: first run without
    // the unset list and require all four names, then run with exactly the
    // list Mango's unit uses and require none.
    if let Err(err) = probe_listen_env(&[]) {
        println!("FAIL listen-env probe (no UnsetEnvironment): {err}");
        failed += 1;
    }
    if let Err(err) = probe_listen_env(units::LISTEN_VARS) {
        println!("FAIL listen-env probe (with Mango's UnsetEnvironment): {err}");
        failed += 1;
    }
    if failed > 0 {
        println!("selftest: {failed} test(s) failed");
        ExitCode::FAILURE
    } else {
        println!("selftest: all tests passed");
        ExitCode::SUCCESS
    }
}

fn cleanup() {
    if let Err(err) = crate::teardown(Origin::Selftest) {
        eprintln!("gimbal-session: selftest cleanup: {err}");
    }
    let _ = std::fs::remove_file(env::socket_path());
    std::thread::sleep(Duration::from_millis(100));
}

/// Print the `start` children a test spawned, indented under its verdict: the
/// log file, then the watcher unit's journal, which holds the teardown a real
/// logout runs (review D1).
fn print_start_logs(first: usize) {
    let logs: Vec<(PathBuf, String)> = start_logs()[first..]
        .iter()
        .map(|entry| (entry.path.clone(), entry.watcher.clone()))
        .collect();
    for (log, watcher) in logs {
        let name = log
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("start log");
        let text = match std::fs::read_to_string(&log) {
            Ok(text) if !text.is_empty() => text,
            Ok(_) => "(empty)".into(),
            Err(err) => format!("(unreadable: {err})"),
        };
        print_indented(&format!("--- {name} ---"), &text);
        print_indented(
            &format!("--- journal {watcher} ---"),
            &unit_journal(&watcher),
        );
    }
}

/// The user journal of one unit, or a note that there is nothing to show.
fn unit_journal(unit: &str) -> String {
    match Command::new("/usr/bin/journalctl")
        .args(["--user", "--unit", unit, "--no-pager", "-o", "cat"])
        .output()
    {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            if text.trim().is_empty() {
                "(no entries)".into()
            } else {
                text
            }
        }
        Ok(output) => format!(
            "(journalctl exited with {}: {})",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(err) => format!("(cannot read the journal: {err})"),
    }
}

fn print_indented(heading: &str, text: &str) {
    println!("  {heading}");
    for line in text.lines() {
        println!("    {line}");
    }
}

fn cfg() -> config::Config {
    let (cfg, warnings) = config::Config::load();
    for warning in warnings {
        eprintln!("gimbal-session: warning: {warning}");
    }
    cfg
}

/// The canary has no DRM output; Mango must run on wlroots' headless backend.
/// These are put in the user manager environment for the duration of the test
/// and removed afterwards. The render node is pinned as well, so wlroots
/// cannot search `/dev/dri` and pick a different one.
type PreviousEnvironment = [(&'static str, Option<String>); 3];

fn ensure_headless() -> Result<Option<PreviousEnvironment>, String> {
    let node = pick_render_node(&render_nodes()?)?;
    let Ok(manager) = Manager::connect() else {
        eprintln!(
            "gimbal-session: selftest: no user manager; the headless environment stays unset"
        );
        return Ok(None);
    };
    let env = manager.environment().unwrap_or_default();
    let previous: PreviousEnvironment = [
        ("WLR_BACKENDS", env.get("WLR_BACKENDS").cloned()),
        ("WLR_RENDERER", env.get("WLR_RENDERER").cloned()),
        (
            "WLR_RENDER_DRM_DEVICE",
            env.get("WLR_RENDER_DRM_DEVICE").cloned(),
        ),
    ];
    if let Err(err) = manager.set_environment(&[
        ("WLR_BACKENDS".into(), "headless".into()),
        ("WLR_RENDERER".into(), "gles2".into()),
        ("WLR_RENDER_DRM_DEVICE".into(), node.display().to_string()),
    ]) {
        eprintln!("gimbal-session: selftest: cannot set headless backend: {err}");
    }
    Ok(Some(previous))
}

/// The render nodes the container can see, each with whether this process can
/// open it read-write. The selftest runs as the user Mango will run as.
fn render_nodes() -> Result<Vec<(PathBuf, bool)>, String> {
    let dir = Path::new("/dev/dri");
    let entries =
        std::fs::read_dir(dir).map_err(|err| format!("cannot list {}: {err}", dir.display()))?;
    let mut nodes = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| format!("cannot list {}: {err}", dir.display()))?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix("renderD")) else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let path = entry.path();
        let usable = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .is_ok();
        nodes.push((path, usable));
    }
    Ok(nodes)
}

/// wlroots would search `/dev/dri` itself. A second usable node would make
/// that choice arbitrary, so require exactly one and say why otherwise.
fn pick_render_node(nodes: &[(PathBuf, bool)]) -> Result<PathBuf, String> {
    let mut usable = nodes
        .iter()
        .filter(|(_, usable)| *usable)
        .map(|(path, _)| path);
    let Some(first) = usable.next() else {
        return Err(
            "no /dev/dri/renderD* node can be opened read-write; Mango cannot start headless"
                .into(),
        );
    };
    if let Some(second) = usable.next() {
        return Err(format!(
            "more than one /dev/dri/renderD* node can be opened read-write ({} and {}); \
             refusing to guess",
            first.display(),
            second.display()
        ));
    }
    Ok(first.clone())
}

fn restore_headless(previous: Option<PreviousEnvironment>) {
    let Some(previous) = previous else {
        return;
    };
    let Ok(manager) = Manager::connect() else {
        return;
    };
    let mut set = Vec::new();
    let mut unset = Vec::new();
    for (name, value) in previous {
        match value {
            Some(value) => set.push((name.to_string(), value)),
            None => unset.push(name.to_string()),
        }
    }
    let _ = manager.set_environment(&set);
    let _ = manager.unset_environment(&unset);
}

// ---------------------------------------------------------------------------
// 1: logind

fn test_logind() -> Result<(), String> {
    let conn = logind::connection()?;
    let sessions = logind::list_sessions(&conn)?;
    println!("  logind has {} session(s)", sessions.len());
    let own = logind::own_session(&conn)?;
    let own = own.ok_or("selftest is not inside a logind session")?;
    println!(
        "  own session: {} type={} class={} state={}",
        own.id, own.kind, own.class, own.state
    );
    for session in &sessions {
        println!(
            "  session {} uid={} type={} class={} state={}",
            session.id, session.uid, session.kind, session.class, session.state
        );
    }
    let check = logind::check(&conn)?;
    if check.conflicts.is_empty() {
        return Err(
            "no other live graphical session was detected; the canary must create one".into(),
        );
    }
    println!(
        "  detected other graphical session(s): {}",
        check
            .conflicts
            .iter()
            .map(|s| format!("{} ({}, {})", s.id, s.kind, s.state))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 2: readiness byte plus one valid finalize, and a foreign finalize rejected

fn test_readiness() -> Result<(), String> {
    let cfg = cfg();
    cleanup();

    // A finalize from outside Mango's tree must be rejected. We bind the real
    // socket path, spawn `finalize` as our own child, but tell the validator
    // that Mango is PID 1.
    env::prepare_session_dir(&env::session_dir()).map_err(|e| format!("session dir: {e}"))?;
    let socket = env::socket_path();
    let _ = std::fs::remove_file(&socket);
    let old = rustix::process::umask(rustix::fs::Mode::from_bits_truncate(0o077));
    let listener = std::os::unix::net::UnixListener::bind(&socket);
    rustix::process::umask(old);
    let listener = listener.map_err(|e| format!("bind finalize socket: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("finalize socket: {e}"))?;

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut foreign = Command::new(&exe)
        .arg("finalize")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn foreign finalize: {e}"))?;
    let verdict = crate::accept_finalize(
        &listener,
        1,
        rustix::process::geteuid(),
        &exe,
        &cfg.allowlist(),
    );
    let _ = foreign.wait();
    let _ = std::fs::remove_file(&socket);
    match verdict {
        Ok(_) => return Err("a finalize from outside Mango's tree was accepted".into()),
        Err(reason) => {
            if !reason.contains("peer is not a child of Mango") {
                return Err(format!(
                    "foreign finalize rejected for the wrong reason: {reason}"
                ));
            }
            println!("  foreign finalize rejected: {reason}");
        }
    }

    cleanup();
    let mut session = StartSession::spawn("s2")?;
    session.wait_ready(Duration::from_secs(40))?;

    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    if !manager.unit_is_active(MANGO_UNIT) {
        return Err("Mango is not active after readiness".into());
    }

    // ExtraFileDescriptors makes systemd set the LISTEN_* names. The Mango
    // unit must not keep them, and no child may inherit them.
    let main_pid = manager
        .unit_main_pid(MANGO_UNIT)?
        .ok_or("Mango has no main PID")?;
    let environ = std::fs::read(format!("/proc/{main_pid}/environ"))
        .map_err(|e| format!("read Mango's environ: {e}"))?;
    for name in units::LISTEN_VARS {
        if environ_has_name(&environ, name) {
            return Err(format!(
                "Mango's environment still has {name} (pid {main_pid})"
            ));
        }
    }
    println!(
        "  Mango's environ has none of {}",
        units::LISTEN_VARS.join(" ")
    );

    // The socket is gone, so a second finalize cannot connect.
    let second = Command::new(&exe)
        .arg("finalize")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("spawn finalize: {e}"))?;
    if second.success() {
        return Err("a finalize was accepted after readiness".into());
    }

    // `stop` signals the running start; the watcher performs teardown.
    Command::new(&exe)
        .arg("stop")
        .status()
        .map_err(|e| format!("spawn stop: {e}"))?;
    session.wait_exit(Duration::from_secs(30))?;
    wait_clean(Duration::from_secs(90))
}

// ---------------------------------------------------------------------------
// 3: Mango did not import env or start/stop targets

fn test_mango_isolated() -> Result<(), String> {
    cleanup();
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let env_before = manager.environment_bytes()?;
    let targets_before = active_targets()?;

    let mango = crate::SelftestMango::start(&cfg())?;

    // Mango imports the environment and starts its target with `--no-block`
    // unless MANGO_NO_SESSION is set, so a change it makes and undoes on exit
    // would only show up after readiness. Give that asynchronous call a
    // moment, then compare while Mango is still running (review D3).
    std::thread::sleep(Duration::from_secs(1));
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let env_running = manager.environment_bytes()?;
    let targets_running = active_targets()?;
    if env_before != env_running {
        return Err("the user manager environment changed after Mango became ready".into());
    }
    if targets_before != targets_running {
        return Err("the active target list changed after Mango became ready".into());
    }

    let waited = mango.stop()?;
    println!(
        "  Mango went inactive {} ms after SIGTERM{}",
        waited.as_millis(),
        if waited > Duration::from_secs(2) {
            " (over the 2 s bound)"
        } else {
            ""
        }
    );

    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let env_after = manager.environment_bytes()?;
    let targets_after = active_targets()?;
    if env_before != env_after {
        return Err("the user manager environment changed while Mango ran".into());
    }
    if targets_before != targets_after {
        return Err("the active target list changed while Mango ran".into());
    }
    Ok(())
}

fn active_targets() -> Result<String, String> {
    let output = Command::new("systemctl")
        .args([
            "--user",
            "--no-pager",
            "--no-legend",
            "--plain",
            "list-units",
            "--type=target",
            "--state=active",
        ])
        .output()
        .map_err(|e| format!("systemctl: {e}"))?;
    if !output.status.success() {
        return Err("systemctl list-units failed".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

// ---------------------------------------------------------------------------
// 4: import, then teardown restores the exact previous bytes

fn test_environment_restore() -> Result<(), String> {
    cleanup();
    let cfg = cfg();
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let original = manager.environment()?;

    // One name set to a different value, one unset beforehand.
    manager
        .set_environment(&[("XCURSOR_SIZE".into(), "99".into())])
        .map_err(|e| format!("prepare XCURSOR_SIZE: {e}"))?;
    manager
        .unset_environment(&["XDG_SESSION_DESKTOP".into()])
        .map_err(|e| format!("prepare XDG_SESSION_DESKTOP: {e}"))?;
    let before = manager.environment_bytes()?;

    let entries = vec![
        ("XCURSOR_SIZE".to_string(), "41".to_string()),
        ("XDG_SESSION_DESKTOP".to_string(), "mango".to_string()),
        (
            "WAYLAND_DISPLAY".to_string(),
            "wayland-selftest".to_string(),
        ),
    ];
    let me = ProcessId::current().ok_or("cannot read /proc/self/stat")?;
    let watcher = watcher_unit(me.pid);
    crate::import_environment(&manager, &entries, &cfg, &me, &watcher)?;

    let record_text = std::fs::read_to_string(env::record_path()).unwrap_or_default();
    crate::teardown(Origin::Selftest)?;

    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let after = manager.environment_bytes()?;
    if before != after {
        return Err(format!(
            "environment after teardown is not byte-identical:\n{}record:\n{record_text}",
            line_diff(&before, &after),
        ));
    }
    println!("  {} bytes before and after", before.len());

    // Put the session's own values back.
    let mut set = Vec::new();
    let mut unset = Vec::new();
    for name in ["XCURSOR_SIZE", "XDG_SESSION_DESKTOP"] {
        match original.get(name) {
            Some(value) => set.push((name.to_string(), value.clone())),
            None => unset.push(name.to_string()),
        }
    }
    let _ = manager.set_environment(&set);
    let _ = manager.unset_environment(&unset);
    Ok(())
}

// ---------------------------------------------------------------------------
// 5: gimbal-session.target pulls in graphical-session.target; the stub is
// gated on it, and it can start again in a second session

fn test_target_graph() -> Result<(), String> {
    cleanup();
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;

    // The shipped portal drop-in must be loaded. Start it before the session:
    // Requisite=graphical-session.target makes that fail at once. The canary
    // installs a stub unit with the same name when the real portal is absent,
    // so the drop-in is always measured.
    let portal_stub = Path::new(PORTAL_STUB_MARKER).is_file();
    // Load the unit and read Requisite through the returned object path.
    // GetUnit only sees units systemd already has in memory, and a start
    // refused by Requisite leaves an inactive unit that systemd collects
    // again (observed in the S4 canary).
    let portal_object = manager.load_unit(PORTAL_UNIT)?;
    let requisite = manager.unit_requisite_at(&portal_object)?;
    let started = Instant::now();
    let portal_start = manager.start_unit(PORTAL_UNIT);
    let portal_ms = started.elapsed().as_millis();
    if portal_start.is_ok() {
        let _ = manager.stop_unit(PORTAL_UNIT);
        return Err(format!(
            "{PORTAL_UNIT} started before graphical-session.target"
        ));
    }
    if portal_ms > 5_000 {
        return Err(format!(
            "{PORTAL_UNIT} took {portal_ms} ms to fail before the session"
        ));
    }
    if !requisite
        .iter()
        .any(|dep| dep == "graphical-session.target")
    {
        return Err(format!(
            "{PORTAL_UNIT} does not require graphical-session.target (Requisite={requisite:?})"
        ));
    }
    let _ = manager.stop_unit(PORTAL_UNIT);
    if portal_stub {
        println!("  xdg-desktop-portal is not installed; checked the stub unit's drop-in");
    } else {
        println!("  {PORTAL_UNIT} Requisite includes graphical-session.target");
    }
    println!("  portal start before the session failed in {portal_ms} ms");

    manager.start_unit(SESSION_TARGET)?;
    if !manager.unit_is_active("graphical-session.target") {
        return Err("gimbal-session.target did not bring up graphical-session.target".into());
    }
    manager.start_unit(STUB_UNIT)?;
    if !manager.unit_is_active(STUB_UNIT) {
        return Err("the gated stub did not start".into());
    }

    crate::teardown(Origin::Selftest)?;
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    if manager.unit_is_active(STUB_UNIT) || manager.unit_is_active("graphical-session.target") {
        return Err("teardown left the session targets or the stub active".into());
    }
    if manager.start_unit(STUB_UNIT).is_ok() {
        return Err("the stub started without graphical-session.target".into());
    }

    // A second session, exactly the case that broke the host's portal.
    manager.start_unit(SESSION_TARGET)?;
    manager.start_unit(STUB_UNIT)?;
    if !manager.unit_is_active(STUB_UNIT) {
        return Err("the stub could not start in a second session".into());
    }
    crate::teardown(Origin::Selftest)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 7: SIGKILL start; the watcher tears down

fn test_kill_start() -> Result<(), String> {
    cleanup();
    let before = Manager::connect()
        .map_err(|e| format!("user manager: {e}"))?
        .environment_bytes()?;
    let mut session = StartSession::spawn("s7")?;
    session.wait_ready(Duration::from_secs(40))?;

    if env::read_record(&env::record_path())
        .map_err(|e| format!("record: {e}"))?
        .is_none()
    {
        return Err("no teardown record after readiness".into());
    }

    session.kill()?;
    wait_clean(Duration::from_secs(90))?;

    let after = Manager::connect()
        .map_err(|e| format!("user manager: {e}"))?
        .environment_bytes()?;
    if before != after {
        return Err("the watcher did not restore the environment".into());
    }
    println!("  watcher tore down after SIGKILL");
    Ok(())
}

// ---------------------------------------------------------------------------
// 8: SIGKILL Mango after readiness

fn test_kill_mango() -> Result<(), String> {
    cleanup();
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let before = manager.environment_bytes()?;
    let marker_before = fallback::read(&fallback::state_path()).count;
    let mut session = StartSession::spawn("s8")?;
    session.wait_ready(Duration::from_secs(40))?;

    let pid = manager
        .unit_main_pid(MANGO_UNIT)?
        .ok_or("Mango has no main PID")?;
    let pid = Pid::from_raw(pid).ok_or("bad Mango PID")?;
    kill_process(pid, Signal::KILL).map_err(|e| format!("kill Mango: {e}"))?;

    let status = session.wait_exit(Duration::from_secs(40))?;
    if !status.success() {
        return Err(format!("start exited with {status} after a Mango crash"));
    }
    std::thread::sleep(Duration::from_secs(2));
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    if manager.unit_is_active(MANGO_UNIT) {
        return Err("Mango was restarted after a crash".into());
    }
    wait_clean(Duration::from_secs(90))?;
    let after = manager.environment_bytes()?;
    if before != after {
        return Err("environment was not restored after the Mango crash".into());
    }
    if fallback::read(&fallback::state_path()).count != marker_before {
        return Err("a fallback was recorded after readiness".into());
    }
    println!("  Mango stayed stopped; session ended cleanly");
    Ok(())
}

// ---------------------------------------------------------------------------
// 9: fallback

fn test_fallback() -> Result<(), String> {
    cleanup();
    let cfg_path = config_path();
    let saved_config = std::fs::read(&cfg_path).ok();
    let marker = fallback::state_path();
    let _ = std::fs::remove_file(&marker);
    let recorder_log = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("selftest-fallback.log");
    let _ = std::fs::remove_file(&recorder_log);

    let result = fallback_body(&cfg_path, &marker, &recorder_log);

    // Restore the config file and the marker.
    match saved_config {
        Some(bytes) => {
            if let Some(dir) = cfg_path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&cfg_path, bytes);
        }
        None => {
            let _ = std::fs::remove_file(&cfg_path);
        }
    }
    let _ = std::fs::remove_file(&recorder_log);
    let _ = std::fs::remove_file(&marker);
    result
}

// ---------------------------------------------------------------------------
// 10: greetd config, session entries and PAM

fn test_greetd() -> Result<(), String> {
    let report = crate::greetd::check()?;
    println!(
        "  greetd config: {} ({})",
        report.config_path.display(),
        report.config_source
    );
    for entry in &report.session_entries {
        println!("  {entry}");
    }
    println!("  PAM chain: {}", report.pam_chain.join(" -> "));
    println!("  pam_systemd.so: {}", report.pam_module.display());
    Ok(())
}

// ---------------------------------------------------------------------------
// 6a-6e: app scopes, oomd preference, CPU weights, teardown order, autostart

/// Kills a selftest child even when a test returns early with `?`.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().map(Child::id).unwrap_or(0)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn app_scope_logs(name: &str) -> (PathBuf, PathBuf) {
    let pid = std::process::id();
    (
        PathBuf::from(format!("/tmp/gimbal-s2-app-{name}-{pid}.log")),
        PathBuf::from(format!("/tmp/gimbal-s2-app-{name}-{pid}.err")),
    )
}

/// Start `app --name <name> [--background] -- <recorder> 'a b;c'`, wait for
/// the recorder's argv line, and return the scope name and the child.
fn start_app_scope(name: &str, background: bool) -> Result<(String, ChildGuard), String> {
    let (log, err) = app_scope_logs(name);
    let _ = std::fs::remove_file(&log);
    let _ = std::fs::remove_file(&err);
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut args = vec!["app".to_string()];
    if background {
        args.push("--background".into());
    }
    args.extend([
        "--name".into(),
        name.into(),
        "--".into(),
        APP_RECORDER.into(),
        "a b;c".into(),
    ]);
    let err_file = File::create(&err).map_err(|e| format!("app stderr: {e}"))?;
    let child = Command::new(&exe)
        .args(&args)
        .env("GIMBAL_APP_RECORDER_LOG", &log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(err_file))
        .spawn()
        .map_err(|e| format!("spawn app: {e}"))?;
    let guard = ChildGuard::new(child);
    let pid = guard.pid();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.lines().any(|line| line == "a b;c") {
            break;
        }
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return Err(format!(
                "app exited before the recorder ran; stderr:\n{}",
                std::fs::read_to_string(&err).unwrap_or_default()
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the recorder did not see 'a b;c' within 10 s; stderr:\n{}",
                std::fs::read_to_string(&err).unwrap_or_default()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let cgroup = read_cgroup(pid)?;
    let scope = cgroup
        .rsplit('/')
        .next()
        .filter(|name| name.starts_with("app-gimbal-") && name.ends_with(".scope"))
        .ok_or_else(|| format!("unexpected cgroup for pid {pid}: {cgroup}"))?
        .to_string();
    let expected = if background {
        BACKGROUND_SLICE
    } else {
        APP_SLICE
    };
    if !cgroup.contains(&format!("/{expected}/")) {
        return Err(format!("{scope} is not in {expected}: {cgroup}"));
    }
    Ok((scope, guard))
}

fn read_cgroup(pid: u32) -> Result<String, String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .map_err(|e| format!("read /proc/{pid}/cgroup: {e}"))?;
    let path = text
        .lines()
        .find_map(|line| line.split_once("::").map(|(_, path)| path.trim()))
        .ok_or_else(|| format!("no cgroup v2 line in /proc/{pid}/cgroup"))?;
    Ok(path.to_string())
}

/// `true` when a `/proc/<pid>/environ` blob (NUL-separated `NAME=value`
/// entries) contains `NAME=`. Values are never compared or printed.
fn environ_has_name(environ: &[u8], name: &str) -> bool {
    environ.split(|byte| *byte == 0).any(|entry| {
        entry
            .strip_prefix(name.as_bytes())
            .is_some_and(|rest| rest.starts_with(b"="))
    })
}

fn unit_cgroup_path(manager: &Manager, unit: &str) -> Result<PathBuf, String> {
    let cgroup = manager.unit_control_group(unit)?;
    Ok(Path::new("/sys/fs/cgroup").join(cgroup.trim_start_matches('/')))
}

/// `true` only for a set `user.oomd_avoid`. The user manager writes `1`.
fn read_oomd_avoid(path: &Path) -> Result<bool, String> {
    let mut buffer = [0u8; 64];
    match rustix::fs::getxattr(path, "user.oomd_avoid", &mut buffer[..]) {
        Ok(len) => {
            let value = String::from_utf8_lossy(&buffer[..len]);
            Ok(value != "0" && !value.is_empty())
        }
        Err(rustix::io::Errno::NODATA) => Ok(false),
        Err(err) => Err(format!(
            "getxattr user.oomd_avoid on {}: {err}",
            path.display()
        )),
    }
}

fn read_u64(path: &Path) -> Result<u64, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    text.trim()
        .parse()
        .map_err(|e| format!("parse {}: {e}", path.display()))
}

fn user_manager_prefix(cgroup: &str) -> Option<String> {
    let marker = cgroup.find("/user@")?;
    let after = &cgroup[marker + 1..];
    let end = after
        .find('/')
        .map(|index| marker + 1 + index)
        .unwrap_or(cgroup.len());
    Some(cgroup[..end].to_string())
}

/// 6a: `app` puts a sleeper in the right slice and passes argv untouched.
fn test_app_scopes() -> Result<(), String> {
    cleanup();
    for (name, background, slice) in [
        ("sleeper", false, APP_SLICE),
        ("sleeper-bg", true, BACKGROUND_SLICE),
    ] {
        let started = Instant::now();
        let (scope, guard) = start_app_scope(name, background)?;
        println!(
            "  {scope} is in /{slice} after {} ms",
            started.elapsed().as_millis()
        );
        drop(guard);
        let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
        manager.wait_inactive(&scope, Duration::from_secs(5))?;
    }
    Ok(())
}

/// 6b: Mango asks oomd to avoid it; app scopes do not inherit that.
fn test_oom_preference() -> Result<(), String> {
    cleanup();

    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let (app_scope, guard) = start_app_scope("oom-app", false)?;
    let app_cgroup = unit_cgroup_path(&manager, &app_scope)?;
    if read_oomd_avoid(&app_cgroup)? {
        return Err(format!("{app_scope} carries user.oomd_avoid"));
    }
    if let Some(slice) = app_cgroup.parent()
        && let Ok(entries) = std::fs::read_dir(slice)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with("app-gimbal-") && read_oomd_avoid(&entry.path())? {
                return Err(format!("{name} carries user.oomd_avoid"));
            }
        }
    }
    drop(guard);
    manager.wait_inactive(&app_scope, Duration::from_secs(5))?;

    let mango = crate::SelftestMango::start(&cfg())?;
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let preference = manager.unit_managed_oom_preference(MANGO_UNIT)?;
    if preference != "avoid" {
        return Err(format!(
            "{MANGO_UNIT} has ManagedOOMPreference={preference}, expected avoid"
        ));
    }
    let cgroup = unit_cgroup_path(&manager, MANGO_UNIT)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if read_oomd_avoid(&cgroup)? {
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{} has ManagedOOMPreference=avoid but no user.oomd_avoid",
                cgroup.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!(
        "  {MANGO_UNIT}: ManagedOOMPreference=avoid, user.oomd_avoid set on {}",
        cgroup.display()
    );
    let waited = mango.stop()?;
    println!(
        "  Mango went inactive {} ms after SIGTERM",
        waited.as_millis()
    );
    Ok(())
}

/// 6c: the static drop-in weights session.slice above app.slice, read from
/// the kernel, not from systemd.
fn test_cpu_weights() -> Result<(), String> {
    cleanup();
    let mango = crate::SelftestMango::start(&cfg())?;
    // app.slice is created on demand; keep one app scope alive while reading.
    let (scope, guard) = start_app_scope("weights", false)?;
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let cgroup = manager.unit_control_group(MANGO_UNIT)?;
    let prefix = user_manager_prefix(&cgroup)
        .ok_or_else(|| format!("cannot find the user manager in {cgroup}"))?;
    let root = Path::new("/sys/fs/cgroup").join(prefix.trim_start_matches('/'));
    let session = read_u64(&root.join("session.slice/cpu.weight"))?;
    let app = read_u64(&root.join("app.slice/cpu.weight"))?;
    println!("  session.slice cpu.weight={session}, app.slice cpu.weight={app}");
    drop(guard);
    let _ = manager.wait_inactive(&scope, Duration::from_secs(5));
    let waited = mango.stop()?;
    println!(
        "  Mango went inactive {} ms after SIGTERM",
        waited.as_millis()
    );
    if session != 200 {
        return Err(format!(
            "session.slice cpu.weight is {session}, expected 200 (is the 50-gimbal-session drop-in installed?)"
        ));
    }
    if app != 100 {
        return Err(format!("app.slice cpu.weight is {app}, expected 100"));
    }
    Ok(())
}

/// 6d: a live app scope is stopped by the hook before gimbal-session.target.
fn test_app_teardown_order() -> Result<(), String> {
    cleanup();
    let mut session = StartSession::spawn("s6d")?;
    session.wait_ready(Duration::from_secs(40))?;
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let (scope, guard) = start_app_scope("teardown", false)?;
    let cgroup = unit_cgroup_path(&manager, &scope)?;
    println!("  live app scope {scope} at {}", cgroup.display());

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let started = Instant::now();
    let status = Command::new(&exe)
        .arg("stop")
        .status()
        .map_err(|e| format!("stop: {e}"))?;
    if !status.success() {
        return Err(format!("stop exited with {status}"));
    }
    session.wait_exit(Duration::from_secs(30))?;
    wait_clean(Duration::from_secs(20))?;
    let elapsed = started.elapsed();

    let watcher = session.watcher();
    let journal = unit_journal(&watcher);
    let app_at = journal
        .find("app scopes: app-graphical.slice: stop took")
        .ok_or_else(|| format!("watcher journal has no finished app-slice stop:\n{journal}"))?;
    let target_at = journal
        .find("StopUnit gimbal-session.target")
        .ok_or_else(|| format!("watcher journal has no target stop:\n{journal}"))?;
    if app_at >= target_at {
        return Err(format!(
            "the app slice did not stop before {SESSION_TARGET}:\n{journal}"
        ));
    }

    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    if manager.unit_is_active(&scope) {
        return Err(format!("{scope} is still active after teardown"));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while cgroup.exists() {
        if Instant::now() >= deadline {
            return Err(format!(
                "the cgroup {} still exists after teardown",
                cgroup.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(guard);
    println!(
        "  app scope stopped before {SESSION_TARGET}; teardown took {} ms",
        elapsed.as_millis()
    );
    if elapsed > Duration::from_secs(20) {
        return Err(format!(
            "teardown took {} ms, over the 20 s bound",
            elapsed.as_millis()
        ));
    }
    Ok(())
}

/// Stubs in the user's own autostart directory, removed on every exit path.
struct AutostartStubs {
    files: Vec<PathBuf>,
    logs: Vec<PathBuf>,
    pids: Vec<PathBuf>,
}

impl Drop for AutostartStubs {
    fn drop(&mut self) {
        for path in &self.files {
            let _ = std::fs::remove_file(path);
        }
        if let Ok(manager) = Manager::connect() {
            let _ = manager.daemon_reload();
        }
        for path in self.logs.iter().chain(self.pids.iter()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn home_dir(uid: u32) -> Result<PathBuf, String> {
    let passwd =
        std::fs::read_to_string("/etc/passwd").map_err(|e| format!("read /etc/passwd: {e}"))?;
    for line in passwd.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 6 && fields[2].parse::<u32>().ok() == Some(uid) {
            return Ok(PathBuf::from(fields[5]));
        }
    }
    Err(format!("no /etc/passwd entry for uid {uid}"))
}

/// Hide every system autostart entry for the tests by writing a same-named
/// user override with `Hidden=true`. Only the throwaway container's `gs` home
/// is written; the host entries are untouched and reviewed in notes/S2.md.
fn hide_host_autostart() -> Result<(), String> {
    let uid = rustix::process::geteuid().as_raw();
    let home = home_dir(uid)?;
    let dir = home.join(".config/autostart");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let entries = match std::fs::read_dir("/etc/xdg/autostart") {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("read /etc/xdg/autostart: {err}")),
    };
    let mut hidden = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.ends_with(".desktop") {
            continue;
        }
        let path = dir.join(name);
        if path.exists() {
            continue;
        }
        std::fs::write(&path, "[Desktop Entry]\nHidden=true\n")
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        hidden += 1;
    }
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    manager.daemon_reload()?;
    println!(
        "  hid {hidden} host autostart entr{} for the tests",
        if hidden == 1 { "y" } else { "ies" }
    );
    Ok(())
}

/// The unit `systemd-xdg-autostart-generator` makes for a desktop file:
/// `app-<stem with the unit-name escapes>@autostart.service`. The stubs use
/// only letters and dashes, so escaping `-` is enough.
fn generated_autostart_unit(desktop_file: &str) -> String {
    let stem = desktop_file
        .strip_suffix(".desktop")
        .unwrap_or(desktop_file);
    format!("app-{}@autostart.service", stem.replace('-', "\\x2d"))
}

fn write_desktop_stub(
    path: &Path,
    name: &str,
    exec: &str,
    only_show_in: Option<&str>,
) -> Result<(), String> {
    let mut text = format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n");
    if let Some(value) = only_show_in {
        text.push_str(&format!("OnlyShowIn={value}\n"));
    }
    std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
}

/// Read-only state dump for a 6e failure. `systemctl --user` runs as the
/// selftest user and shares the manager the test is talking to.
fn autostart_diagnostics(uid: u32, unit: &str) -> String {
    let mut out = String::new();
    let generated = PathBuf::from(format!("/run/user/{uid}/systemd/generator.late"));
    out.push_str(&format!("generator.late {}:\n", generated.display()));
    match std::fs::read_dir(&generated) {
        Ok(entries) => {
            let mut names: Vec<String> = entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for name in names {
                out.push_str(&format!("  {name:?}\n"));
            }
        }
        Err(err) => out.push_str(&format!("  read: {err}\n")),
    }
    for args in [
        vec!["cat", unit],
        vec!["show", unit, "-p", "Id,LoadState,LoadError,ActiveState"],
        vec![
            "show",
            AUTOSTART_TARGET,
            "-p",
            "ActiveState,SubState,Result,Job,Wants",
        ],
        vec![
            "show",
            SESSION_TARGET,
            "-p",
            "ActiveState,SubState,Result,Job,Wants",
        ],
        vec![
            "list-units",
            "--all",
            "--no-legend",
            "--no-pager",
            "*autostart*",
        ],
    ] {
        out.push_str(&format!("systemctl --user {}:\n", args.join(" ")));
        match Command::new("/usr/bin/systemctl")
            .arg("--user")
            .args(&args)
            .output()
        {
            Ok(output) => {
                out.push_str(&String::from_utf8_lossy(&output.stdout));
                out.push_str(&String::from_utf8_lossy(&output.stderr));
            }
            Err(err) => out.push_str(&format!("  {err}\n")),
        }
    }
    out
}

/// 6e: the autostart target starts after readiness, the GNOME-only stub
/// skips, and teardown stops the recorder.
fn test_autostart() -> Result<(), String> {
    cleanup();
    let uid = rustix::process::geteuid().as_raw();
    let home = home_dir(uid)?;
    let autostart = home.join(".config/autostart");
    std::fs::create_dir_all(&autostart)
        .map_err(|e| format!("create {}: {e}", autostart.display()))?;

    let run_log = PathBuf::from(format!("/tmp/gimbal-s2-autostart-{uid}.log"));
    let gnome_log = PathBuf::from(format!("/tmp/gimbal-s2-autostart-gnome-{uid}.log"));
    let run_pid = PathBuf::from(format!("/tmp/gimbal-s2-autostart-{uid}.pid"));
    let gnome_pid = PathBuf::from(format!("/tmp/gimbal-s2-autostart-gnome-{uid}.pid"));
    for path in [&run_log, &gnome_log, &run_pid, &gnome_pid] {
        let _ = std::fs::remove_file(path);
    }

    let run_stub = autostart.join("gimbal-selftest-autostart.desktop");
    let gnome_stub = autostart.join("gimbal-selftest-autostart-gnome.desktop");
    let stubs = AutostartStubs {
        files: vec![run_stub.clone(), gnome_stub.clone()],
        logs: vec![run_log.clone(), gnome_log.clone()],
        pids: vec![run_pid.clone(), gnome_pid.clone()],
    };
    write_desktop_stub(
        &run_stub,
        "Gimbal selftest autostart",
        AUTOSTART_RECORDER,
        None,
    )?;
    write_desktop_stub(
        &gnome_stub,
        "Gimbal selftest GNOME autostart",
        AUTOSTART_GNOME_RECORDER,
        Some("GNOME;"),
    )?;

    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    manager.daemon_reload()?;
    manager.stop_unit_bounded(AUTOSTART_TARGET, Duration::from_secs(5))?;

    let run_unit = generated_autostart_unit("gimbal-selftest-autostart.desktop");
    println!(
        "  before start: {SESSION_TARGET}={}, {AUTOSTART_TARGET}={}",
        manager.unit_active_state(SESSION_TARGET)?,
        manager.unit_active_state(AUTOSTART_TARGET)?
    );

    let mut session = StartSession::spawn("s6e")?;
    session.wait_ready(Duration::from_secs(40))?;
    println!(
        "  after ready: {SESSION_TARGET}={}, {AUTOSTART_TARGET}={}",
        manager.unit_active_state(SESSION_TARGET)?,
        manager.unit_active_state(AUTOSTART_TARGET)?
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let line = loop {
        if let Ok(text) = std::fs::read_to_string(&run_log)
            && !text.trim().is_empty()
        {
            break text.lines().next().unwrap_or("").to_string();
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the autostart stub did not run within 10 s; start log:\n{}\n{}",
                std::fs::read_to_string(&session.log).unwrap_or_default(),
                autostart_diagnostics(uid, &run_unit)
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if recorder_lines(&run_log) != 1 {
        return Err(format!(
            "the autostart stub ran {} times, expected once",
            recorder_lines(&run_log)
        ));
    }
    let state = line.split_whitespace().nth(1).unwrap_or("");
    if state != "active" {
        return Err(format!(
            "the stub ran while {SESSION_TARGET} was '{state}', not active"
        ));
    }
    // "The GNOME log is empty" also passes if the generator never saw the
    // stub. Prove the unit exists, that the target started it (so its
    // ExecCondition ran), and only then that it logged nothing.
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let gnome_unit = generated_autostart_unit("gimbal-selftest-autostart-gnome.desktop");
    let gnome_state = manager.unit_active_state(&gnome_unit)?;
    if gnome_state == "not loaded" {
        return Err(format!(
            "{gnome_unit} was not generated; the generator never saw the stub"
        ));
    }
    let gnome_started = manager.unit_property_u64(
        &gnome_unit,
        "org.freedesktop.systemd1.Unit",
        "InactiveExitTimestampMonotonic",
    )?;
    if gnome_started == 0 {
        return Err(format!(
            "{gnome_unit} never left inactive; the target did not run its ExecCondition"
        ));
    }
    std::thread::sleep(Duration::from_secs(1));
    if recorder_lines(&gnome_log) != 0 {
        return Err("the OnlyShowIn=GNOME stub ran under XDG_CURRENT_DESKTOP=mango".into());
    }
    if !manager.unit_is_active(SESSION_TARGET) {
        return Err(format!("{SESSION_TARGET} is not active while the stub ran"));
    }
    let recorder = std::fs::read_to_string(&run_pid)
        .map_err(|e| format!("read {}: {e}", run_pid.display()))?
        .trim()
        .to_string();
    println!("  autostart stub ran once while {SESSION_TARGET} was active (pid {recorder})");

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let status = Command::new(&exe)
        .arg("stop")
        .status()
        .map_err(|e| format!("stop: {e}"))?;
    if !status.success() {
        return Err(format!("stop exited with {status}"));
    }
    session.wait_exit(Duration::from_secs(30))?;
    wait_clean(Duration::from_secs(20))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Path::new(&format!("/proc/{recorder}")).exists() {
        if Instant::now() >= deadline {
            return Err(format!(
                "the autostart recorder pid {recorder} survived teardown"
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(stubs);
    println!("  the autostart recorder stopped at teardown");
    Ok(())
}

fn fallback_body(cfg_path: &Path, marker: &Path, recorder_log: &Path) -> Result<(), String> {
    // Two failed managed starts.
    write_config(cfg_path, NEVER_READY, FALLBACK_RECORDER, 3)?;
    run_start_to_exit("s9a", Duration::from_secs(40))?;
    let count = fallback::read(marker).count;
    if count != 1 {
        return Err(format!("first failure left counter at {count}, expected 1"));
    }
    let recorded = recorder_lines(recorder_log);
    if recorded != 1 {
        return Err(format!("fallback ran {recorded} times after one failure"));
    }

    write_config(cfg_path, EXIT_NOW, FALLBACK_RECORDER, 3)?;
    run_start_to_exit("s9b", Duration::from_secs(40))?;
    let count = fallback::read(marker).count;
    if count != 2 {
        return Err(format!(
            "second failure left counter at {count}, expected 2"
        ));
    }

    // Third start goes straight to fallback, without another managed attempt.
    run_start_to_exit("s9c", Duration::from_secs(40))?;
    if fallback::read(marker).count != 2 {
        return Err("the straight-to-fallback start changed the counter".into());
    }
    if recorder_lines(recorder_log) != 3 {
        return Err("the third start did not go straight to fallback".into());
    }
    let recorded = std::fs::read_to_string(recorder_log).unwrap_or_default();
    if recorded
        .lines()
        .any(|line| line != "fallback MANGO_NO_SESSION=")
    {
        return Err("fallback kept MANGO_NO_SESSION or recorded a bad line".into());
    }

    // The compositor identity changed (a different fixture, standing in for a
    // rebuilt Mango), so the next start gets one more managed attempt.
    write_config(cfg_path, NEVER_READY, FALLBACK_RECORDER, 3)?;
    run_start_to_exit("s9e", Duration::from_secs(40))?;
    let count = fallback::read(marker).count;
    if count != 3 {
        return Err(format!(
            "a changed compositor did not retry the managed path (counter {count}, expected 3)"
        ));
    }
    if recorder_lines(recorder_log) != 4 {
        return Err("the retry did not fall back after failing".into());
    }

    // The same identity is now the last failure, so the next start goes
    // straight to fallback again.
    run_start_to_exit("s9f", Duration::from_secs(40))?;
    if fallback::read(marker).count != 3 {
        return Err("the same-compositor retry changed the counter".into());
    }
    if recorder_lines(recorder_log) != 5 {
        return Err("the same-compositor start did not go straight to fallback".into());
    }

    // Simulate Kyle clearing the counter but keeping the history.
    let mut state = fallback::read(marker);
    state.count = 1;
    write_atomic(marker, fallback::serialize(&state).as_bytes())
        .map_err(|e| format!("rewrite marker: {e}"))?;

    // A good managed start resets the counter and sends the notification.
    write_config(cfg_path, "/usr/bin/mango", FALLBACK_RECORDER, 20)?;

    let monitor_path = recorder_log.with_extension("monitor");
    let _ = std::fs::remove_file(&monitor_path);
    let monitor = File::create(&monitor_path).map_err(|e| format!("monitor log: {e}"))?;
    let mut watcher = Command::new("busctl")
        .args(["--user", "monitor", "--json=short"])
        .stdout(Stdio::from(monitor))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("busctl monitor: {e}"))?;
    std::thread::sleep(Duration::from_millis(300));

    let mut session = StartSession::spawn("s9d")?;
    session.wait_ready(Duration::from_secs(40))?;
    std::thread::sleep(Duration::from_secs(2));
    let _ = watcher.kill();
    let _ = watcher.wait();

    if fallback::read(marker).count != 0 {
        return Err("a good start did not reset the fallback counter".into());
    }
    let monitor_text = std::fs::read_to_string(&monitor_path).unwrap_or_default();
    if !monitor_text.contains("Notify") {
        return Err("no notification call was observed after recovery".into());
    }

    // A failure after readiness must not fall back.
    let before = recorder_lines(recorder_log);
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let pid = manager
        .unit_main_pid(MANGO_UNIT)?
        .ok_or("Mango has no main PID")?;
    kill_process(Pid::from_raw(pid).ok_or("bad Mango PID")?, Signal::KILL)
        .map_err(|e| format!("kill Mango: {e}"))?;
    session.wait_exit(Duration::from_secs(40))?;
    wait_clean(Duration::from_secs(90))?;
    if recorder_lines(recorder_log) != before {
        return Err("a failure after readiness triggered the fallback".into());
    }
    if fallback::read(marker).count != 0 {
        return Err("a failure after readiness changed the counter".into());
    }
    let _ = std::fs::remove_file(&monitor_path);
    Ok(())
}

fn write_config(path: &Path, compositor: &str, fallback: &str, timeout: u64) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("config dir: {e}"))?;
    }
    let text = format!(
        "# written by gimbal-session selftest\ncompositor.path = {compositor}\nfallback.path = {fallback}\nready.timeout = {timeout}\n"
    );
    std::fs::write(path, text).map_err(|e| format!("write config: {e}"))
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("gimbal-session/config")
}

fn recorder_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// helpers

struct StartSession {
    child: Child,
    log: PathBuf,
}

impl StartSession {
    fn spawn(name: &str) -> Result<Self, String> {
        let dir = env::session_dir();
        env::prepare_session_dir(&dir).map_err(|e| format!("session dir: {e}"))?;
        let log = dir
            .parent()
            .unwrap_or_else(|| Path::new("/tmp"))
            .join(format!("gimbal-selftest-{name}.log"));
        let file = File::create(&log).map_err(|e| format!("start log: {e}"))?;
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let child = Command::new(exe)
            .arg("start")
            .env(SELFTEST_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(file))
            .spawn()
            .map_err(|e| format!("spawn start: {e}"))?;
        start_logs().push(StartLog {
            path: log.clone(),
            // `start` names its watcher after its own pid, which is the pid
            // this child got.
            watcher: units::watcher_unit(child.id() as i32),
        });
        Ok(Self { child, log })
    }

    fn wait_ready(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(text) = std::fs::read_to_string(&self.log)
                && text.contains("ready:")
            {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait().map_err(|e| format!("wait: {e}"))? {
                let text = std::fs::read_to_string(&self.log).unwrap_or_default();
                return Err(format!(
                    "start exited with {status} before readiness; log:\n{text}"
                ));
            }
            if Instant::now() >= deadline {
                let text = std::fs::read_to_string(&self.log).unwrap_or_default();
                return Err(format!("start did not become ready; log:\n{text}"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().map_err(|e| format!("wait: {e}"))? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                let text = std::fs::read_to_string(&self.log).unwrap_or_default();
                return Err(format!("start did not exit; log:\n{text}"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn kill(&mut self) -> Result<(), String> {
        self.child.kill().map_err(|e| format!("kill start: {e}"))
    }

    /// The watcher unit `start` created for this child. Its journal holds the
    /// teardown a real logout runs.
    fn watcher(&self) -> String {
        units::watcher_unit(self.child.id() as i32)
    }
}

impl Drop for StartSession {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn run_start_to_exit(name: &str, timeout: Duration) -> Result<ExitStatus, String> {
    let mut session = StartSession::spawn(name)?;
    session.wait_exit(timeout)
}

/// Wait until teardown has removed the record and stopped the units.
fn wait_clean(timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let record_gone = match env::read_record(&env::record_path()) {
            Ok(None) => true,
            Ok(Some(_)) => false,
            Err(_) => false,
        };
        let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
        let mango_gone = !manager.unit_is_active(MANGO_UNIT);
        let target_gone = !manager.unit_is_active(SESSION_TARGET);
        if record_gone && mango_gone && target_gone {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "teardown did not finish (record_gone={record_gone} mango_gone={mango_gone} target_gone={target_gone})"
            ));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Kept for the canary's benefit: the fixture scripts must not be writable by
/// the test user. This is a sanity check, not a hard requirement.
#[allow(dead_code)]
fn fixtures_are_root_owned() -> bool {
    std::fs::metadata(FIXTURE_DIR)
        .map(|meta| meta.uid() == 0)
        .unwrap_or(false)
}

/// Part C probe for `ExtraFileDescriptors=` on `StartTransientUnit` (r1 B9).
///
/// The property is a `a(hs)` array: `(fd, name)`. This starts a throwaway
/// transient unit that reads `/proc/self/fd/3` and reports what arrived. It is
/// informational: a failure here does not fail the selftest, because the shim
/// is the working path until Part C decides otherwise.
fn probe_extra_fds() {
    match probe_extra_fds_inner() {
        Ok(report) => println!("extra-fd probe: {report}"),
        Err(err) => println!("extra-fd probe: inconclusive: {err}"),
    }
}

fn probe_extra_fds_inner() -> Result<String, String> {
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let dir = env::session_dir();
    env::prepare_session_dir(&dir).map_err(|e| format!("session dir: {e}"))?;

    let (read_end, write_end) = rustix::pipe::pipe().map_err(|e| format!("pipe: {e}"))?;
    let expected = rustix::fs::fstat(&read_end)
        .map_err(|e| format!("fstat the readiness pipe: {e}"))?
        .st_ino;
    let fd = zbus::Fd::from(write_end);
    let fds: Vec<(zbus::Fd<'static>, String)> = vec![(fd, "readiness".to_string())];

    // readlink's answer comes back through a pipe of its own. The journal
    // holds every invocation of the unit, so a second run could read the first
    // run's answer (review D2).
    let (answer_read, answer_write) = rustix::pipe::pipe().map_err(|e| format!("pipe: {e}"))?;

    let exec = units::exec_start(Path::new("/usr/bin/readlink"), &["/proc/self/fd/3".into()])?;
    let mut props = units::base_service_properties("extra fd probe", exec, &[], None);
    // A throwaway probe: run once and stay active, so the job result says
    // whether the payload ran at all.
    for (name, value) in &mut props {
        if name == "Type" {
            *value = Variant::from("oneshot");
        }
    }
    props.push(("RemainAfterExit".into(), Variant::from(true)));
    props.push(("ExtraFileDescriptors".into(), Variant::from(fds)));
    props.push((
        "StandardOutputFileDescriptor".into(),
        Variant::from(zbus::Fd::from(answer_write)),
    ));

    let unit = "gimbal-extra-fd-probe.service";
    let result = manager.start_transient(unit, props);
    // Keep the readiness pipe's read end open for as long as the unit runs: a
    // write end with no reader would give away EPIPE instead of a pipe.
    let _read_end = read_end;
    match result {
        Ok(()) => {
            let answer = read_pipe_line(&answer_read, Duration::from_secs(5))?;
            let _ = manager.stop_unit(unit);
            Ok(describe_probe(&answer, expected))
        }
        Err(err) => Ok(format!("the probe unit did not start: {err}")),
    }
}

/// Read one line, or whatever arrived before the write ends closed.
fn read_pipe_line(fd: &OwnedFd, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let mut text = String::new();
    let mut buf = [0u8; 256];
    while Instant::now() < deadline && !text.contains('\n') {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: remaining.as_secs() as i64,
            tv_nsec: remaining.subsec_nanos() as i64,
        };
        let revents = {
            let borrowed = fd.as_fd();
            let mut fds = [PollFd::new(&borrowed, PollFlags::IN | PollFlags::HUP)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(_) => fds[0].revents(),
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(format!("poll on the probe's output: {err}")),
            }
        };
        if !revents.intersects(PollFlags::IN | PollFlags::HUP) {
            continue;
        }
        let read =
            rustix::io::read(fd, &mut buf).map_err(|e| format!("read the probe's output: {e}"))?;
        if read == 0 {
            break; // every write end is closed
        }
        text.push_str(&String::from_utf8_lossy(&buf[..read]));
    }
    Ok(text)
}

/// Say whether fd 3 was the pipe we passed, by inode.
fn describe_probe(answer: &str, expected: u64) -> String {
    let answer = answer.trim();
    let reported = answer
        .strip_prefix("pipe:[")
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|inode| inode.parse::<u64>().ok());
    match reported {
        Some(inode) if inode == expected => format!("fd 3 is the passed pipe (inode {expected})"),
        Some(inode) => {
            format!("fd 3 is {answer}, not the passed pipe (inode {expected}, reported {inode})")
        }
        None if answer.is_empty() => "no answer from fd 3".to_string(),
        None => format!("fd 3 is {answer}, not the passed pipe (inode {expected})"),
    }
}

/// Probe for the `LISTEN_*` variables `ExtraFileDescriptors` injects.
///
/// GNU `printenv NAME` prints only the value, with no `NAME=`, so the old
/// parser could not see a positive and reported "none set" whatever systemd
/// did. This uses the exit status instead: one oneshot unit per name, and the
/// job's result says whether the name was set. Only names are reported; the
/// value never leaves the unit (stdout is /dev/null).
fn probe_listen_env(unset: &[&str]) -> Result<(), String> {
    let label = if unset.is_empty() {
        "no UnsetEnvironment"
    } else {
        "with Mango's UnsetEnvironment"
    };
    let set = probe_listen_env_inner(unset)?;
    println!(
        "listen-env probe ({label}): {}",
        describe_listen_names(&set)
    );
    if unset.is_empty() {
        let missing: Vec<&str> = units::LISTEN_VARS
            .iter()
            .copied()
            .filter(|name| !set.iter().any(|found| found == name))
            .collect();
        if !missing.is_empty() {
            return Err(format!("not set: {}", missing.join(" ")));
        }
    } else if !set.is_empty() {
        return Err(format!("still set: {}", set.join(" ")));
    }
    Ok(())
}

fn probe_listen_env_inner(unset: &[&str]) -> Result<Vec<String>, String> {
    let manager = Manager::connect().map_err(|e| format!("user manager: {e}"))?;
    let dir = env::session_dir();
    env::prepare_session_dir(&dir).map_err(|e| format!("session dir: {e}"))?;

    let mut set = Vec::new();
    for name in units::LISTEN_VARS {
        // A fresh pipe per unit: ExtraFileDescriptors is what makes systemd
        // set the names, and the read end must stay open while the unit runs.
        let (read_end, write_end) = rustix::pipe::pipe().map_err(|e| format!("pipe: {e}"))?;
        let fds: Vec<(zbus::Fd<'static>, String)> =
            vec![(zbus::Fd::from(write_end), "readiness".to_string())];

        let exec = units::exec_start(Path::new("/usr/bin/printenv"), &[(*name).to_string()])?;
        let mut props =
            units::base_service_properties(&format!("listen env probe {name}"), exec, &[], None);
        for (prop, value) in &mut props {
            if prop == "Type" {
                *value = Variant::from("oneshot");
            }
        }
        props.push(("RemainAfterExit".into(), Variant::from(true)));
        props.push(("ExtraFileDescriptors".into(), Variant::from(fds)));
        // The exit status is the answer; never put the value in the journal.
        props.push(("StandardOutput".into(), Variant::from("null")));
        props.push(("StandardError".into(), Variant::from("null")));
        if !unset.is_empty() {
            let names: Vec<String> = unset.iter().map(|name| (*name).to_string()).collect();
            props.push(("UnsetEnvironment".into(), Variant::from(names)));
        }

        let unit = format!(
            "gimbal-listen-env-probe-{}.service",
            name.to_ascii_lowercase()
        );
        let result = manager.start_transient(&unit, props);
        // Keep the readiness pipe's read end open for the unit's lifetime.
        let _read_end = read_end;
        match result {
            Ok(()) => {
                let _ = manager.stop_unit(&unit);
                set.push((*name).to_string());
            }
            // `printenv` exits 1 when the name is unset, which fails the
            // oneshot job. Any other failure is not an answer.
            Err(err) if err.contains("job result failed") => {}
            Err(err) => return Err(format!("{name}: {err}")),
        }
    }
    Ok(set)
}

fn describe_listen_names(set: &[String]) -> String {
    if set.is_empty() {
        "none of LISTEN_FDS/LISTEN_PID/LISTEN_FDNAMES/LISTEN_PIDFDID is set".to_string()
    } else {
        format!("set: {}", set.join(" "))
    }
}

/// One `-`/`+` line per environment entry that differs, for a readable failure.
fn line_diff(before: &[u8], after: &[u8]) -> String {
    let before = String::from_utf8_lossy(before);
    let after = String::from_utf8_lossy(after);
    let before: Vec<&str> = before.lines().collect();
    let after: Vec<&str> = after.lines().collect();
    let mut out = String::new();
    for line in &before {
        if !after.contains(line) {
            out.push_str(&format!("-{line}\n"));
        }
    }
    for line in &after {
        if !before.contains(line) {
            out.push_str(&format!("+{line}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(path: &str, usable: bool) -> (PathBuf, bool) {
        (PathBuf::from(path), usable)
    }

    #[test]
    fn line_diff_reports_only_changed_entries() {
        assert_eq!(
            line_diff(b"A=1\nB=2\n", b"A=3\nB=2\n"),
            "-A=1\n+A=3\n".to_string()
        );
        assert_eq!(line_diff(b"A=1\n", b"A=1\n"), "");
    }

    #[test]
    fn probe_matches_the_pipe_it_passed() {
        assert_eq!(
            describe_probe("pipe:[4242]\n", 4242),
            "fd 3 is the passed pipe (inode 4242)"
        );
        assert!(describe_probe("pipe:[4243]\n", 4242).contains("not the passed pipe"));
    }

    #[test]
    fn probe_reports_what_fd_3_was_otherwise() {
        assert_eq!(
            describe_probe("/dev/null\n", 4242),
            "fd 3 is /dev/null, not the passed pipe (inode 4242)"
        );
        assert_eq!(describe_probe("\n", 4242), "no answer from fd 3");
    }

    #[test]
    fn listen_probe_reports_names_only() {
        assert_eq!(
            describe_listen_names(&["LISTEN_FDS".into(), "LISTEN_PID".into()]),
            "set: LISTEN_FDS LISTEN_PID"
        );
        assert_eq!(
            describe_listen_names(&[]),
            "none of LISTEN_FDS/LISTEN_PID/LISTEN_FDNAMES/LISTEN_PIDFDID is set"
        );
    }

    #[test]
    fn environ_match_compares_names_not_values() {
        let environ = b"PATH=/bin\0LISTEN_FDS=1\0LISTEN_FDS_EXTRA=2\0";
        assert!(environ_has_name(environ, "LISTEN_FDS"));
        assert!(!environ_has_name(environ, "LISTEN_PID"));
        assert!(!environ_has_name(environ, "LISTEN"));
        assert!(environ_has_name(environ, "LISTEN_FDS_EXTRA"));
    }

    #[test]
    fn autostart_unit_name_matches_the_generator() {
        assert_eq!(
            generated_autostart_unit("gimbal-selftest-autostart-gnome.desktop"),
            "app-gimbal\\x2dselftest\\x2dautostart\\x2dgnome@autostart.service"
        );
    }

    #[test]
    fn exactly_one_usable_render_node_is_picked() {
        let nodes = [
            node("/dev/dri/renderD128", false),
            node("/dev/dri/renderD129", true),
        ];
        assert_eq!(
            pick_render_node(&nodes).unwrap(),
            PathBuf::from("/dev/dri/renderD129")
        );
    }

    #[test]
    fn no_usable_render_node_is_an_error() {
        let nodes = [node("/dev/dri/renderD129", false)];
        let err = pick_render_node(&nodes).unwrap_err();
        assert!(err.contains("no /dev/dri/renderD*"), "{err}");
    }

    #[test]
    fn two_usable_render_nodes_are_an_error() {
        let nodes = [
            node("/dev/dri/renderD128", true),
            node("/dev/dri/renderD129", true),
        ];
        let err = pick_render_node(&nodes).unwrap_err();
        assert!(err.contains("more than one"), "{err}");
    }
}
