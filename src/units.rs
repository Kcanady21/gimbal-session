//! systemd user manager and session-bus interactions, over D-Bus.
//!
//! Everything here is a thin wrapper around zbus. The core of the program
//! talks to these wrappers; host unit tests never construct a `Manager`, so
//! `cargo test` does not open a D-Bus connection.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use zbus::block_on;
use zbus::{
    Array, Connection, OwnedObjectPath, OwnedVariant, Signature, Structure, Variant,
};

use crate::logging;

const SYSTEMD: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const UNIT_IFACE: &str = "org.freedesktop.systemd1.Unit";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

pub const MANGO_UNIT: &str = "gimbal-mango.service";
pub const WATCHER_UNIT: &str = "gimbal-session-bindpid.service";
pub const SESSION_TARGET: &str = "gimbal-session.target";
pub const PRE_TARGET: &str = "gimbal-session-pre.target";

pub struct Manager {
    connection: Connection,
    activation: Connection,
}

impl Manager {
    pub fn connect() -> zbus::Result<Self> {
        let connection = block_on(Connection::session())?;
        let activation = block_on(Connection::session())?;
        Ok(Self {
            connection,
            activation,
        })
    }

    fn call(
        &self,
        path: &str,
        iface: &str,
        method: &str,
        body: &(impl zbus::export::serde::Serialize + zbus::DynamicType),
    ) -> zbus::Result<zbus::Message> {
        block_on(self.connection.call_method(Some(SYSTEMD), path, Some(iface), method, body))
    }

    /// Start a unit and wait until it reports `active`.
    pub fn start_unit(&self, name: &str) -> Result<(), String> {
        self.call(
            SYSTEMD_PATH,
            MANAGER,
            "StartUnit",
            &(name, "replace"),
        )
        .map_err(|e| format!("StartUnit {name}: {e}"))?;
        self.wait_for(name, &["active"], Duration::from_secs(20))
    }

    /// Stop a unit and wait until it is gone. Unknown units are fine.
    pub fn stop_unit(&self, name: &str) -> Result<(), String> {
        match self.call(SYSTEMD_PATH, MANAGER, "StopUnit", &(name, "replace")) {
            Ok(_) => {}
            Err(zbus::Error::MethodError(_, _, _)) => return Ok(()),
            Err(e) => return Err(format!("StopUnit {name}: {e}")),
        }
        self.wait_for(name, &["inactive", "failed"], Duration::from_secs(20))
    }

    /// Start a transient service and wait until its payload was exec'd.
    pub fn start_transient(
        &self,
        name: &str,
        properties: Vec<(String, Variant<'static>)>,
    ) -> Result<(), String> {
        let aux: Vec<(String, Vec<(String, Variant<'static>)>)> = Vec::new();
        self.call(
            SYSTEMD_PATH,
            MANAGER,
            "StartTransientUnit",
            &(name, "replace", properties, aux),
        )
        .map_err(|e| format!("StartTransientUnit {name}: {e}"))?;
        self.wait_for(name, &["active"], Duration::from_secs(20))
    }

    pub fn unit_active_state(&self, name: &str) -> Result<String, String> {
        let unit = self.unit_object(name)?;
        self.property(&unit, UNIT_IFACE, "ActiveState")
    }

    pub fn unit_main_pid(&self, name: &str) -> Result<Option<i32>, String> {
        let unit = self.unit_object(name)?;
        let value = self.property(&unit, UNIT_IFACE, "MainPID")?;
        let pid: u32 = value.parse().map_err(|_| "bad MainPID".to_string())?;
        Ok(if pid == 0 { None } else { Some(pid as i32) })
    }

    pub fn unit_is_active(&self, name: &str) -> bool {
        matches!(self.unit_active_state(name).as_deref(), Ok("active"))
    }

    pub fn wait_inactive(&self, name: &str, timeout: Duration) -> Result<(), String> {
        self.wait_for(name, &["inactive", "failed"], timeout)
    }

    fn unit_object(&self, name: &str) -> Result<String, String> {
        let reply = self
            .call(SYSTEMD_PATH, MANAGER, "GetUnit", &(name,))
            .map_err(|e| format!("GetUnit {name}: {e}"))?;
        let path: OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|e| format!("GetUnit reply: {e}"))?;
        Ok(path.to_string())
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

    pub fn wait_for(&self, name: &str, wanted: &[&str], timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.unit_active_state(name) {
                Ok(state) if wanted.contains(&state.as_str()) => return Ok(()),
                Ok(state) if state == "failed" && !wanted.contains(&"failed") => {
                    return Err(format!("{name} entered failed state"));
                }
                Ok(_) | Err(_) => {}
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
        let list: Vec<String> = Vec::<String>::try_from(value)
            .map_err(|e| format!("Manager.Environment type: {e}"))?;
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
        block_on(self.activation.call_method(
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
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let hints: BTreeMap<String, Variant<'static>> = BTreeMap::new();
            let actions: Vec<String> = Vec::new();
            let result = block_on(self.activation.call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &("gimbal-session", 0u32, "", summary, body, actions, hints, 5000i32),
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

/// Build the `ExecStart=` property for a transient service.
pub fn exec_start(program: &Path, args: &[String]) -> Result<Variant<'static>, String> {
    let signature = Signature::from_bytes(b"(sasbttttuii)")
        .map_err(|e| format!("ExecStart signature: {e}"))?;
    let mut array = Array::new(&signature);
    let argv: Vec<String> = std::iter::once(program.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .collect();
    let item = (
        program.to_string_lossy().into_owned(),
        argv,
        false,
        0u64,
        0u64,
        0u64,
        0u64,
        0u32,
        0i32,
        0i32,
    );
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
            &["exec-fd3".into(), "/tmp/f".into(), "/usr/bin/mango".into()],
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

}
