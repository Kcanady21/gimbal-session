//! logind session checks (design requirement 2).
//!
//! Read-only: `ListSessions`, `GetSessionByPID`, `GetSession` and `GetAll` on
//! a session object. Nothing here changes logind state.

use std::collections::HashMap;

use zbus::block_on;
use zbus::{Connection, OwnedObjectPath, OwnedVariant};

const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: String,
    pub uid: u32,
    pub kind: String,
    pub class: String,
    pub state: String,
}

impl SessionInfo {
    pub fn is_graphical(&self) -> bool {
        matches!(self.kind.as_str(), "wayland" | "x11")
    }

    pub fn is_live(&self) -> bool {
        matches!(self.state.as_str(), "active" | "online")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// This process's own session, if logind knows it.
    pub own: Option<SessionInfo>,
    /// Other live graphical sessions of the same uid.
    pub conflicts: Vec<SessionInfo>,
}

impl Check {
    pub fn is_conflict(&self) -> bool {
        !self.conflicts.is_empty()
    }
}

pub fn connection() -> Result<Connection, String> {
    block_on(Connection::system()).map_err(|e| format!("system bus: {e}"))
}

/// Find our own session: `GetSessionByPID`, then `XDG_SESSION_ID`.
pub fn own_session(conn: &Connection) -> Result<Option<SessionInfo>, String> {
    let own_pid = std::process::id();
    let reply = block_on(conn.call_method(
        Some(LOGIND),
        LOGIND_PATH,
        Some(MANAGER),
        "GetSessionByPID",
        &(own_pid,),
    ));
    let path = match reply {
        Ok(reply) => reply
            .body()
            .deserialize::<OwnedObjectPath>()
            .map_err(|e| format!("GetSessionByPID reply: {e}"))?,
        Err(_) => match std::env::var("XDG_SESSION_ID") {
            Ok(id) if !id.is_empty() => {
                let reply = block_on(conn.call_method(
                    Some(LOGIND),
                    LOGIND_PATH,
                    Some(MANAGER),
                    "GetSession",
                    &(id.as_str(),),
                ))
                .map_err(|e| format!("GetSession: {e}"))?;
                reply
                    .body()
                    .deserialize::<OwnedObjectPath>()
                    .map_err(|e| format!("GetSession reply: {e}"))?
            }
            _ => return Ok(None),
        },
    };
    let info = session_info(conn, &path)?;
    Ok(Some(info))
}

pub fn list_sessions(conn: &Connection) -> Result<Vec<SessionInfo>, String> {
    let reply = block_on(conn.call_method(
        Some(LOGIND),
        LOGIND_PATH,
        Some(MANAGER),
        "ListSessions",
        &(),
    ))
    .map_err(|e| format!("ListSessions: {e}"))?;
    let list: Vec<(String, u32, String, String, OwnedObjectPath)> = reply
        .body()
        .deserialize()
        .map_err(|e| format!("ListSessions reply: {e}"))?;
    list.into_iter()
        .map(|(_, _, _, _, path)| session_info(conn, &path))
        .collect()
}

fn session_info(conn: &Connection, path: &OwnedObjectPath) -> Result<SessionInfo, String> {
    let reply = block_on(conn.call_method(
        Some(LOGIND),
        path.as_str(),
        Some(PROPERTIES),
        "GetAll",
        &(SESSION,),
    ))
    .map_err(|e| format!("GetAll {path}: {e}"))?;
    let values: HashMap<String, OwnedVariant> = reply
        .body()
        .deserialize()
        .map_err(|e| format!("GetAll reply: {e}"))?;
    let get = |name: &str| -> Result<String, String> {
        values
            .get(name)
            .cloned()
            .ok_or_else(|| format!("session has no {name}"))
            .and_then(|v| String::try_from(v).map_err(|e| format!("{name}: {e}")))
    };
    Ok(SessionInfo {
        id: get("Id")?,
        uid: user_uid(
            values
                .get("User")
                .cloned()
                .ok_or("session has no User")?,
        )?,
        kind: get("Type")?,
        class: get("Class")?,
        state: get("State")?,
    })
}

/// `Session.User` is `(uo)`, the uid plus the user's object path, in current
/// logind (checked on 259.9); it used to be a bare `u`.
fn user_uid(value: OwnedVariant) -> Result<u32, String> {
    let (uid, _path): (u32, OwnedObjectPath) =
        value.try_into().map_err(|e| format!("User: {e}"))?;
    Ok(uid)
}

/// Requirement 2: refuse if any *other* session of this uid is a live
/// graphical session.
pub fn check(conn: &Connection) -> Result<Check, String> {
    let own = own_session(conn)?;
    let sessions = list_sessions(conn)?;
    let uid = rustix::process::getuid().as_raw();
    let conflicts = sessions
        .into_iter()
        .filter(|s| s.uid == uid)
        .filter(|s| Some(&s.id) != own.as_ref().map(|o| &o.id))
        .filter(|s| s.is_graphical() && s.is_live())
        .collect();
    Ok(Check { own, conflicts })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Structure;

    fn user_variant(uid: u32, path: &str) -> OwnedVariant {
        let structure = Structure::from((uid, OwnedObjectPath::try_from(path).expect("object path")));
        OwnedVariant::try_from(structure).expect("owned user value")
    }

    #[test]
    fn user_property_is_a_uid_and_object_path() {
        assert_eq!(
            user_uid(user_variant(1000, "/org/freedesktop/login1/user/_1000")).unwrap(),
            1000
        );
    }

    #[test]
    fn a_bare_uid_is_rejected_with_a_clear_message() {
        let err = user_uid(OwnedVariant::from(1000u32)).unwrap_err();
        assert!(err.starts_with("User: "), "{err}");
    }
}
