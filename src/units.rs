//! systemd user manager and session-bus interactions, over D-Bus.
//!
//! Everything here is a thin wrapper around zbus. The core of the program
//! talks to these wrappers; host unit tests never construct a `Manager`, so
//! `cargo test` does not open a D-Bus connection.
//!
//! Unit waits are driven by the `JobRemoved` signal. Polling `GetUnit` alone
//! treats a garbage-collected transient unit as "still loading", which made
//! every stop wait out its timeout. Polling is kept only as a short backstop.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use zbus::export::futures_core::Stream;
use zbus::{
    Array, Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Signature,
    Structure, Variant, block_on,
};

use crate::logging;

const SYSTEMD: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const UNIT_IFACE: &str = "org.freedesktop.systemd1.Unit";
const SERVICE_IFACE: &str = "org.freedesktop.systemd1.Service";
const SCOPE_IFACE: &str = "org.freedesktop.systemd1.Scope";
const SLICE_IFACE: &str = "org.freedesktop.systemd1.Slice";
const SOCKET_IFACE: &str = "org.freedesktop.systemd1.Socket";
const MOUNT_IFACE: &str = "org.freedesktop.systemd1.Mount";
const SWAP_IFACE: &str = "org.freedesktop.systemd1.Swap";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

pub const MANGO_UNIT: &str = "gimbal-mango.service";
pub const SESSION_TARGET: &str = "gimbal-session.target";
pub const PRE_TARGET: &str = "gimbal-session-pre.target";
pub const APP_SLICE: &str = "app-graphical.slice";
pub const BACKGROUND_SLICE: &str = "background-graphical.slice";
pub const AUTOSTART_TARGET: &str = "xdg-desktop-autostart.target";

/// systemd sets these for services that receive file descriptors. They name
/// the parent's descriptors and must never leak into Mango or an application.
pub const LISTEN_VARS: &[&str] = &[
    "LISTEN_FDS",
    "LISTEN_PID",
    "LISTEN_FDNAMES",
    "LISTEN_PIDFDID",
];

/// Per-start watcher unit. Naming it after the `start` pid means a leftover
/// unit from an earlier start cannot block this one.
pub fn watcher_unit(start_pid: i32) -> String {
    format!("gimbal-session-bindpid-{start_pid}.service")
}

pub struct Manager {
    connection: Connection,
    /// Only `start` and the selftest need the second connection, for D-Bus
    /// activation environment changes and notifications. `app` does not, and
    /// so does not pay for opening it.
    activation: Option<Connection>,
}

fn is_no_such_unit(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.systemd1.NoSuchUnit"
    )
}

impl Manager {
    pub fn connect() -> zbus::Result<Self> {
        let connection = block_on(Connection::session())?;
        let activation = Some(block_on(Connection::session())?);
        Self::subscribe(connection, activation)
    }

    /// A manager for `app`: one connection, and every method call bounded by
    /// `timeout`. A busy user manager must not hold up a launcher.
    pub fn connect_app(timeout: Duration) -> zbus::Result<Self> {
        let connection = block_on(
            zbus::connection::Builder::session()
                .method_timeout(timeout)
                .build(),
        )?;
        Self::subscribe(connection, None)
    }

    fn subscribe(connection: Connection, activation: Option<Connection>) -> zbus::Result<Self> {
        // systemd only emits manager signals (including JobRemoved) to
        // clients that subscribed. Without this, a fresh user manager sends
        // nothing and every job wait falls back to its timeout.
        block_on(connection.call_method(
            Some(SYSTEMD),
            SYSTEMD_PATH,
            Some(MANAGER),
            "Subscribe",
            &(),
        ))?;
        Ok(Self {
            connection,
            activation,
        })
    }

    fn activation(&self) -> Result<&Connection, String> {
        self.activation
            .as_ref()
            .ok_or_else(|| "this manager has no activation connection".to_string())
    }

    fn call(
        &self,
        path: &str,
        iface: &str,
        method: &str,
        body: &(impl zbus::export::serde::Serialize + zbus::DynamicType),
    ) -> zbus::Result<zbus::Message> {
        block_on(
            self.connection
                .call_method(Some(SYSTEMD), path, Some(iface), method, body),
        )
    }

    /// Subscribe to `JobRemoved` *before* the caller issues the unit method.
    fn job_stream(&self) -> Result<MessageStream, String> {
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(SYSTEMD)
            .interface(MANAGER)
            .member("JobRemoved")
            .path(SYSTEMD_PATH)
            .build()
            .map_err(|e| format!("JobRemoved match rule: {e}"))?;
        block_on(MessageStream::for_match_rule(
            rule,
            &self.connection,
            Some(NonZeroUsize::new(64).expect("nonzero")),
        ))
        .map_err(|e| format!("JobRemoved subscription: {e}"))
    }

    fn reply_job(reply: zbus::Message) -> Result<OwnedObjectPath, String> {
        reply
            .body()
            .deserialize::<OwnedObjectPath>()
            .map_err(|e| format!("unit method reply: {e}"))
    }

    /// Wait for `job` to finish, then check `name` reached one of `wanted`.
    fn finish_job(
        &self,
        stream: &mut MessageStream,
        action: &str,
        name: &str,
        job: &str,
        wanted: &[&str],
    ) -> Result<(), String> {
        self.finish_job_with(
            stream,
            action,
            name,
            job,
            wanted,
            Duration::from_secs(20),
            Duration::from_secs(2),
        )
    }

    /// `finish_job` with an explicit job timeout and polling backstop. The
    /// app-scope stop is bounded so logout never hangs on an application.
    #[allow(clippy::too_many_arguments)]
    fn finish_job_with(
        &self,
        stream: &mut MessageStream,
        action: &str,
        name: &str,
        job: &str,
        wanted: &[&str],
        timeout: Duration,
        backstop: Duration,
    ) -> Result<(), String> {
        let started = Instant::now();
        let (outcome, source) = match wait_job(stream, job, timeout) {
            Ok(result) if result == "done" => {
                // Backstop: the signal says done, but confirm the unit state.
                (self.wait_for(name, wanted, backstop), "signal")
            }
            Ok(result) => (
                Err(format!("{action} {name}: job result {result}")),
                "signal",
            ),
            Err(err) => {
                logging::warn(&format!("{action} {name}: {err}; polling as a backstop"));
                (self.wait_for(name, wanted, backstop), "poll")
            }
        };
        // One line, no values: the source and duration are what Part C checks
        // (a poll or a wait over 2 s is a finding, not a silent success).
        logging::info(&format!(
            "{action} {name}: job finished from the {source} after {} ms",
            started.elapsed().as_millis()
        ));
        outcome
    }

    /// Load a unit into the manager without starting it, returning its object
    /// path. `GetUnit` only returns units systemd already has in memory, and
    /// an inactive unit may be collected again immediately; read properties
    /// through the returned path instead of a second `GetUnit`.
    pub fn load_unit(&self, name: &str) -> Result<String, String> {
        match self.call(SYSTEMD_PATH, MANAGER, "LoadUnit", &(name,)) {
            Ok(reply) => {
                let path: OwnedObjectPath = reply
                    .body()
                    .deserialize()
                    .map_err(|err| format!("LoadUnit {name} reply: {err}"))?;
                Ok(path.to_string())
            }
            Err(err) if is_no_such_unit(&err) => {
                Err(format!("LoadUnit {name}: unit is not loaded"))
            }
            Err(err) => Err(format!("LoadUnit {name}: {err}")),
        }
    }

    /// Start a unit and wait until it reports `active`.
    pub fn start_unit(&self, name: &str) -> Result<(), String> {
        let mut stream = self.job_stream()?;
        let job = match self.call(SYSTEMD_PATH, MANAGER, "StartUnit", &(name, "replace")) {
            Ok(reply) => Self::reply_job(reply)?,
            Err(err) if is_no_such_unit(&err) => {
                return Err(format!("StartUnit {name}: unit is not loaded"));
            }
            Err(err) => return Err(format!("StartUnit {name}: {err}")),
        };
        self.finish_job(&mut stream, "StartUnit", name, job.as_str(), &["active"])
    }

    /// Stop a unit and wait until it is gone. Only `NoSuchUnit` means
    /// "already stopped"; every other method error is real. That case says so
    /// in the log: the compositor is often stopped by its slice before this
    /// call, and a missing line would otherwise look like a skipped step.
    pub fn stop_unit(&self, name: &str) -> Result<(), String> {
        let mut stream = self.job_stream()?;
        let job = match self.call(SYSTEMD_PATH, MANAGER, "StopUnit", &(name, "replace")) {
            Ok(reply) => Self::reply_job(reply)?,
            Err(err) if is_no_such_unit(&err) => {
                logging::info(&format!("StopUnit {name}: not loaded; nothing to stop"));
                return Ok(());
            }
            Err(err) => return Err(format!("StopUnit {name}: {err}")),
        };
        self.finish_job(
            &mut stream,
            "StopUnit",
            name,
            job.as_str(),
            &["inactive", "failed"],
        )
    }

    /// Stop a unit with a bounded job wait. Used for the app slices: a slow
    /// application must never hold logout past the timeout.
    pub fn stop_unit_bounded(&self, name: &str, timeout: Duration) -> Result<(), String> {
        let mut stream = self.job_stream()?;
        let job = match self.call(SYSTEMD_PATH, MANAGER, "StopUnit", &(name, "replace")) {
            Ok(reply) => Self::reply_job(reply)?,
            Err(err) if is_no_such_unit(&err) => {
                logging::info(&format!("StopUnit {name}: not loaded; nothing to stop"));
                return Ok(());
            }
            Err(err) => return Err(format!("StopUnit {name}: {err}")),
        };
        self.finish_job_with(
            &mut stream,
            "StopUnit",
            name,
            job.as_str(),
            &["inactive", "failed"],
            timeout,
            // A short backstop only; the job timeout is the real bound.
            Duration::from_millis(250),
        )
    }

    /// Start a transient service and wait until its payload was exec'd.
    pub fn start_transient(
        &self,
        name: &str,
        properties: Vec<(String, Variant<'static>)>,
    ) -> Result<(), String> {
        self.start_transient_timeout(name, properties, Duration::from_secs(20))
    }

    /// Like `start_transient`, with an explicit job wait. `app` uses a short
    /// one so a launcher cannot be held up by the manager.
    pub fn start_transient_timeout(
        &self,
        name: &str,
        properties: Vec<(String, Variant<'static>)>,
        timeout: Duration,
    ) -> Result<(), String> {
        let mut stream = self.job_stream()?;
        let aux: Vec<(String, Vec<(String, Variant<'static>)>)> = Vec::new();
        let reply = self
            .call(
                SYSTEMD_PATH,
                MANAGER,
                "StartTransientUnit",
                &(name, "replace", properties, aux),
            )
            .map_err(|e| format!("StartTransientUnit {name}: {e}"))?;
        let job = Self::reply_job(reply)?;
        self.finish_job_with(
            &mut stream,
            "StartTransientUnit",
            name,
            job.as_str(),
            &["active"],
            timeout,
            Duration::from_secs(2),
        )
    }

    pub fn unit_active_state(&self, name: &str) -> Result<String, String> {
        Ok(match self.unit_object_opt(name)? {
            Some(unit) => self.property(&unit, UNIT_IFACE, "ActiveState")?,
            None => "not loaded".into(),
        })
    }

    fn unit_active_state_opt(&self, name: &str) -> Result<Option<String>, String> {
        match self.unit_object_opt(name)? {
            Some(unit) => self.property(&unit, UNIT_IFACE, "ActiveState").map(Some),
            None => Ok(None),
        }
    }

    pub fn unit_main_pid(&self, name: &str) -> Result<Option<i32>, String> {
        let iface = main_pid_interface(name)?;
        let unit = self
            .unit_object_opt(name)?
            .ok_or_else(|| format!("{name} is not loaded"))?;
        let pid = self.property_u32(&unit, iface, "MainPID")?;
        Ok(if pid == 0 { None } else { Some(pid as i32) })
    }

    pub fn unit_is_active(&self, name: &str) -> bool {
        matches!(self.unit_active_state(name).as_deref(), Ok("active"))
    }

    /// Read one string property from a loaded unit's own interface.
    pub fn unit_property(
        &self,
        name: &str,
        iface: &str,
        property_name: &str,
    ) -> Result<String, String> {
        let unit = self
            .unit_object_opt(name)?
            .ok_or_else(|| format!("{name} is not loaded"))?;
        self.property(&unit, iface, property_name)
    }

    /// The unit's `Requisite=` dependencies, read through an object path
    /// already returned by `load_unit`. The unit may be inactive and therefore
    /// eligible for systemd's garbage collection; a path from `LoadUnit` is
    /// still the right object to ask. Used by contract test 5 to prove the
    /// shipped portal drop-in was loaded.
    pub fn unit_requisite_at(&self, path: &str) -> Result<Vec<String>, String> {
        self.property_strings(path, UNIT_IFACE, "Requisite")
    }

    /// The unit's queued or running job id, or `None` when it has no job.
    ///
    /// `Job` is `(uo)` on the generic Unit interface, and job id 0 means no
    /// job (review N1). A target that is `inactive` because its start job is
    /// still queued behind another unit is not a failure.
    pub fn unit_job_id(&self, name: &str) -> Result<Option<u32>, String> {
        let Some(unit) = self.unit_object_opt(name)? else {
            return Ok(None);
        };
        let reply = block_on(self.connection.call_method(
            Some(SYSTEMD),
            unit,
            Some(PROPERTIES),
            "Get",
            &(UNIT_IFACE, "Job"),
        ))
        .map_err(|e| format!("Get {UNIT_IFACE}.Job: {e}"))?;
        let value: OwnedVariant = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Get Job reply: {e}"))?;
        let (id, _path) =
            <(u32, OwnedObjectPath)>::try_from(value).map_err(|e| format!("Get Job type: {e}"))?;
        Ok(if id == 0 { None } else { Some(id) })
    }

    /// Read one `t`-typed property from a loaded unit's own interface.
    pub fn unit_property_u64(
        &self,
        name: &str,
        iface: &str,
        property_name: &str,
    ) -> Result<u64, String> {
        let unit = self
            .unit_object_opt(name)?
            .ok_or_else(|| format!("{name} is not loaded"))?;
        self.property_u64(&unit, iface, property_name)
    }

    pub fn unit_control_group(&self, name: &str) -> Result<String, String> {
        self.unit_property(name, cgroup_interface(name)?, "ControlGroup")
    }

    pub fn unit_managed_oom_preference(&self, name: &str) -> Result<String, String> {
        self.unit_property(name, SERVICE_IFACE, "ManagedOOMPreference")
    }

    /// Ask the manager to re-run its generators. The selftest uses this after
    /// installing autostart stubs.
    pub fn daemon_reload(&self) -> Result<(), String> {
        self.call(SYSTEMD_PATH, MANAGER, "Reload", &())
            .map(|_| ())
            .map_err(|e| format!("Reload: {e}"))
    }

    pub fn wait_inactive(&self, name: &str, timeout: Duration) -> Result<(), String> {
        self.wait_for(name, &["inactive", "failed"], timeout)
    }

    fn unit_object_opt(&self, name: &str) -> Result<Option<String>, String> {
        match self.call(SYSTEMD_PATH, MANAGER, "GetUnit", &(name,)) {
            Ok(reply) => {
                let path: OwnedObjectPath = reply
                    .body()
                    .deserialize()
                    .map_err(|e| format!("GetUnit reply: {e}"))?;
                Ok(Some(path.to_string()))
            }
            Err(err) if is_no_such_unit(&err) => Ok(None),
            Err(err) => Err(format!("GetUnit {name}: {err}")),
        }
    }

    fn property(&self, path: &str, iface: &str, name: &str) -> Result<String, String> {
        let reply = block_on(self.connection.call_method(
            Some(SYSTEMD),
            path,
            Some(PROPERTIES),
            "Get",
            &(iface, name),
        ))
        .map_err(|e| format!("Get {iface}.{name}: {e}"))?;
        let value: OwnedVariant = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Get {name} reply: {e}"))?;
        String::try_from(value).map_err(|e| format!("Get {name} type: {e}"))
    }

    /// Like `property`, for a property typed `as` (e.g. `Requisite`).
    fn property_strings(&self, path: &str, iface: &str, name: &str) -> Result<Vec<String>, String> {
        let reply = block_on(self.connection.call_method(
            Some(SYSTEMD),
            path,
            Some(PROPERTIES),
            "Get",
            &(iface, name),
        ))
        .map_err(|e| format!("Get {iface}.{name}: {e}"))?;
        let value: OwnedVariant = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Get {name} reply: {e}"))?;
        Vec::<String>::try_from(value).map_err(|e| format!("Get {name} type: {e}"))
    }

    /// Like `property`, for the properties typed `u` (e.g. `MainPID`).
    fn property_u32(&self, path: &str, iface: &str, name: &str) -> Result<u32, String> {
        let reply = block_on(self.connection.call_method(
            Some(SYSTEMD),
            path,
            Some(PROPERTIES),
            "Get",
            &(iface, name),
        ))
        .map_err(|e| format!("Get {iface}.{name}: {e}"))?;
        let value: OwnedVariant = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Get {name} reply: {e}"))?;
        u32::try_from(value).map_err(|e| format!("Get {name} type: {e}"))
    }

    /// Like `property`, for the properties typed `t` (e.g. a timestamp).
    fn property_u64(&self, path: &str, iface: &str, name: &str) -> Result<u64, String> {
        let reply = block_on(self.connection.call_method(
            Some(SYSTEMD),
            path,
            Some(PROPERTIES),
            "Get",
            &(iface, name),
        ))
        .map_err(|e| format!("Get {iface}.{name}: {e}"))?;
        let value: OwnedVariant = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Get {name} reply: {e}"))?;
        u64::try_from(value).map_err(|e| format!("Get {name} type: {e}"))
    }

    pub fn wait_for(&self, name: &str, wanted: &[&str], timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.unit_active_state_opt(name) {
                Ok(Some(state)) if wanted.contains(&state.as_str()) => return Ok(()),
                Ok(Some(state)) if state == "failed" && !wanted.contains(&"failed") => {
                    return Err(format!("{name} entered failed state"));
                }
                Ok(Some(_)) => {}
                // A transient unit with CollectMode=inactive-or-failed is
                // garbage-collected once it stops. For a stop that is the
                // success condition; for a start it means the unit never came
                // up.
                Ok(None) if wanted.contains(&"inactive") => return Ok(()),
                Ok(None) if wanted.contains(&"active") => {
                    return Err(format!("{name} is not loaded after start"));
                }
                Ok(None) => {}
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                let state = self
                    .unit_active_state(name)
                    .unwrap_or_else(|_| "unknown".into());
                return Err(format!("timed out waiting for {name} ({state})"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The manager's current `Environment=`, values included. The caller keeps
    /// these in the 0600 record only, never in logs.
    pub fn environment(&self) -> Result<BTreeMap<String, String>, String> {
        let reply = block_on(self.connection.call_method(
            Some(SYSTEMD),
            SYSTEMD_PATH,
            Some(PROPERTIES),
            "Get",
            &(MANAGER, "Environment"),
        ))
        .map_err(|e| format!("Get Manager.Environment: {e}"))?;
        let value: OwnedVariant = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Manager.Environment reply: {e}"))?;
        let list: Vec<String> =
            Vec::<String>::try_from(value).map_err(|e| format!("Manager.Environment type: {e}"))?;
        let mut map = BTreeMap::new();
        for item in list {
            if let Some((name, value)) = item.split_once('=') {
                map.insert(name.to_string(), value.to_string());
            }
        }
        Ok(map)
    }

    pub fn set_environment(&self, values: &[(String, String)]) -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        let list: Vec<String> = values
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        self.call(SYSTEMD_PATH, MANAGER, "SetEnvironment", &(list,))
            .map(|_| ())
            .map_err(|e| format!("SetEnvironment: {e}"))
    }

    pub fn unset_environment(&self, names: &[String]) -> Result<(), String> {
        if names.is_empty() {
            return Ok(());
        }
        self.call(SYSTEMD_PATH, MANAGER, "UnsetEnvironment", &(names,))
            .map(|_| ())
            .map_err(|e| format!("UnsetEnvironment: {e}"))
    }

    /// The manager's `Environment` as a stable, byte-comparable string, for
    /// selftest 4.
    pub fn environment_bytes(&self) -> Result<Vec<u8>, String> {
        let map = self.environment()?;
        let mut out = String::new();
        for (name, value) in map {
            out.push_str(&format!("{name}={value}\n"));
        }
        Ok(out.into_bytes())
    }

    pub fn set_activation_environment(&self, values: &[(String, String)]) -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        let map: BTreeMap<String, String> = values.iter().cloned().collect();
        block_on(self.activation()?.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "UpdateActivationEnvironment",
            &(map,),
        ))
        .map(|_| ())
        .map_err(|e| format!("UpdateActivationEnvironment: {e}"))
    }

    pub fn unset_activation_environment(&self, names: &[String]) -> Result<(), String> {
        // D-Bus has no "unset"; an empty value is the documented equivalent.
        let values = names
            .iter()
            .map(|name| (name.clone(), String::new()))
            .collect::<Vec<_>>();
        self.set_activation_environment(&values)
    }

    /// Send a desktop notification, retrying for up to 30 seconds. Only the
    /// failure is logged.
    pub fn notify(&self, summary: &str, body: &str) {
        let Ok(activation) = self.activation() else {
            logging::warn("notification skipped: this manager has no activation connection");
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let hints: BTreeMap<String, Variant<'static>> = BTreeMap::new();
            let actions: Vec<String> = Vec::new();
            let result = block_on(activation.call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "gimbal-session",
                    0u32,
                    "",
                    summary,
                    body,
                    actions,
                    hints,
                    5000i32,
                ),
            ));
            match result {
                Ok(_) => return,
                Err(err) => {
                    logging::warn(&format!("notification failed: {err}"));
                    if Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
    }
}

/// Read `JobRemoved` messages until `job` finishes. Returns the job result
/// string (`done`, `failed`, `canceled`, ...).
///
/// A timer thread wakes the executor at the deadline, so a job that never
/// reports cannot hang the login path.
fn wait_job(stream: &mut MessageStream, job: &str, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&waker_slot);
    std::thread::spawn(move || {
        std::thread::sleep(timeout);
        if let Ok(mut slot) = slot.lock()
            && let Some(waker) = slot.take()
        {
            waker.wake();
        }
    });

    block_on(std::future::poll_fn(|cx| {
        if let Ok(mut slot) = waker_slot.lock() {
            *slot = Some(cx.waker().clone());
        }
        if Instant::now() >= deadline {
            return Poll::Ready(Err("timed out waiting for the systemd job".to_string()));
        }
        loop {
            match Pin::new(&mut *stream).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    return Poll::Ready(Err("the user manager connection closed".into()));
                }
                Poll::Ready(Some(Err(err))) => {
                    return Poll::Ready(Err(format!("JobRemoved: {err}")));
                }
                Poll::Ready(Some(Ok(message))) => {
                    if let Some(result) = job_removed(&message, job) {
                        return Poll::Ready(result);
                    }
                }
            }
        }
    }))
}

/// `MainPID` is a property of the per-type interface, not of `Unit`; asking
/// `Unit` answers `UnknownProperty` (canary run 3).
fn main_pid_interface(name: &str) -> Result<&'static str, String> {
    if name.ends_with(".service") {
        Ok(SERVICE_IFACE)
    } else {
        Err(format!(
            "{name} is not a service; MainPID is a per-type property"
        ))
    }
}

/// Cgroup properties such as `ControlGroup` are also per-type, not on
/// `Unit`: v259 registers the cgroup vtable under the unit's own interface
/// (`src/core/dbus.c`, the `bus_unit_cgroup_find` fallback). Asking `Unit`
/// answers `UnknownProperty` (Part B run 1).
fn cgroup_interface(name: &str) -> Result<&'static str, String> {
    if name.ends_with(".service") {
        Ok(SERVICE_IFACE)
    } else if name.ends_with(".scope") {
        Ok(SCOPE_IFACE)
    } else if name.ends_with(".slice") {
        Ok(SLICE_IFACE)
    } else if name.ends_with(".socket") {
        Ok(SOCKET_IFACE)
    } else if name.ends_with(".mount") {
        Ok(MOUNT_IFACE)
    } else if name.ends_with(".swap") {
        Ok(SWAP_IFACE)
    } else {
        Err(format!("{name} has no cgroup context"))
    }
}

fn job_removed(message: &zbus::Message, job: &str) -> Option<Result<String, String>> {
    let body = message.body();
    let (_, path, _unit, result) = body
        .deserialize::<(u32, OwnedObjectPath, String, String)>()
        .ok()?;
    if path.as_str() != job {
        return None;
    }
    Some(Ok(result))
}

/// Build the `ExecStart=` property for a transient service.
///
/// The property is *declared* as `a(sasbttttuii)` (the getter's type), but the
/// transient setter accepts only the short `(sasb)` element: path, argv and
/// ignore-failure. That is what `systemd-run` itself sends; a variant carrying
/// the full ten fields is rejected with `System.Error.ENXIO: Failed to set
/// unit properties: Unexpected message contents` (canary run 2). The fields
/// left out are the ones we never set: timeouts, nice and oom all at default.
pub fn exec_start(program: &Path, args: &[String]) -> Result<Variant<'static>, String> {
    let signature =
        Signature::from_bytes(b"(sasb)").map_err(|e| format!("ExecStart signature: {e}"))?;
    let mut array = Array::new(&signature);
    let argv: Vec<String> = std::iter::once(program.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .collect();
    let item = (program.to_string_lossy().into_owned(), argv, false);
    let structure = Structure::from(item);
    array
        .append(Variant::Structure(structure))
        .map_err(|e| format!("ExecStart value: {e}"))?;
    Ok(Variant::Array(array))
}

/// The common properties every transient service we create gets.
pub fn base_service_properties(
    description: &str,
    exec: Variant<'static>,
    environment: &[(String, String)],
    slice: Option<&str>,
) -> Vec<(String, Variant<'static>)> {
    let env: Vec<String> = environment
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let mut props: Vec<(String, Variant<'static>)> = vec![
        ("Description".into(), Variant::from(description.to_string())),
        ("Type".into(), Variant::from("exec")),
        ("ExecStart".into(), exec),
        ("Environment".into(), Variant::from(env)),
        ("SyslogIdentifier".into(), Variant::from("gimbal-session")),
        ("CollectMode".into(), Variant::from("inactive-or-failed")),
        // The compositor must never be restarted (design requirement 6).
        ("Restart".into(), Variant::from("no")),
    ];
    if let Some(slice) = slice {
        props.push(("Slice".into(), Variant::from(slice.to_string())));
    }
    props
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use zbus::zvariant::DynamicType;

    /// Building the transient-unit properties must produce exactly the
    /// signature `StartTransientUnit` expects. This catches a malformed
    /// `ExecStart` structure without opening a D-Bus connection.
    #[test]
    fn start_transient_body_has_the_right_signature() {
        let exec = exec_start(
            Path::new("/usr/bin/gimbal-session"),
            &["watch".into(), "1".into()],
        )
        .unwrap();
        let props = base_service_properties(
            "Mango",
            exec,
            &[("MANGO_NO_SESSION".into(), "1".into())],
            Some("session-graphical.slice"),
        );
        let aux: Vec<(String, Vec<(String, Variant<'static>)>)> = Vec::new();
        let body = ("gimbal-mango.service", "replace", props, aux);
        assert_eq!(body.signature().to_string(), "(ssa(sv)a(sa(sv)))");
    }

    /// The transient setter only accepts `a(sasb)`; the full declared type is
    /// rejected (canary run 2). Keep this pinned.
    #[test]
    fn exec_start_uses_the_short_transient_form() {
        let exec = exec_start(Path::new("/usr/bin/gimbal-session"), &["watch".into()]).unwrap();
        assert_eq!(exec.value_signature().to_string(), "a(sasb)");
    }

    #[test]
    fn main_pid_is_read_from_the_service_interface() {
        assert_eq!(
            main_pid_interface("gimbal-mango.service").unwrap(),
            SERVICE_IFACE
        );
        assert!(main_pid_interface("gimbal-session.target").is_err());
    }

    #[test]
    fn cgroup_properties_use_the_per_type_interface() {
        assert_eq!(
            cgroup_interface("gimbal-mango.service").unwrap(),
            SERVICE_IFACE
        );
        assert_eq!(
            cgroup_interface("app-gimbal-sleeper-1234.scope").unwrap(),
            SCOPE_IFACE
        );
        assert_eq!(cgroup_interface("app.slice").unwrap(), SLICE_IFACE);
        assert!(cgroup_interface("gimbal-session.target").is_err());
    }

    #[test]
    fn watcher_unit_name_is_per_start() {
        assert_eq!(watcher_unit(4242), "gimbal-session-bindpid-4242.service");
    }
}
