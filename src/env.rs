//! Environment allowlist, the on-disk teardown record, and environment
//! validation.
//!
//! The record is the only place where environment *values* are stored on
//! disk. It lives in `$XDG_RUNTIME_DIR/gimbal-session/` (a user-only tmpfs)
//! and is written with mode 0600. Logs only ever carry names.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags, open};

use crate::config::{DENYLIST, is_valid_env_name};
use crate::process::ProcessId;

pub fn session_dir() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from("/run/user").join(rustix::process::geteuid().as_raw().to_string())
        });
    runtime.join("gimbal-session")
}

pub fn record_path() -> PathBuf {
    session_dir().join("record")
}

pub fn socket_path() -> PathBuf {
    session_dir().join("finalize.sock")
}

/// The running start's control socket (S6): `switch-card` asks here.
pub fn control_path() -> PathBuf {
    session_dir().join("control.sock")
}

pub fn lock_path() -> PathBuf {
    session_dir().join("teardown.lock")
}

/// Pid of the running `start`, written before the watcher exists so `stop`
/// can signal it even before the teardown record has environment entries.
pub fn start_pid_path() -> PathBuf {
    session_dir().join("start.pid")
}

pub fn write_start_pid(me: &ProcessId) -> io::Result<()> {
    write_atomic(
        &start_pid_path(),
        format!("{}\n", me.serialize()).as_bytes(),
    )
}

pub fn read_start_pid() -> io::Result<Option<ProcessId>> {
    let file = match open_nofollow(&start_pid_path(), false) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut text = String::new();
    file.take(128).read_to_string(&mut text)?;
    Ok(ProcessId::parse(text.trim()))
}

/// Create the session directory with mode 0700, refusing a symlink or a file
/// owned by someone else.
pub fn prepare_session_dir(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "session path is not a directory",
                ));
            }
            if meta.uid() != rustix::process::geteuid().as_raw() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "session directory is owned by another user",
                ));
            }
            let mode = meta.mode() & 0o7777;
            if mode != 0o700 {
                let dir = std::fs::File::open(path)?;
                rustix::fs::fchmod(&dir, Mode::from_bits_truncate(0o700))?;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        Err(err) => return Err(err),
    }
    Ok(())
}

/// Open a file below the session directory without following symlinks.
pub fn open_nofollow(path: &Path, write: bool) -> io::Result<std::fs::File> {
    let mut flags = OFlags::NOFOLLOW | OFlags::CLOEXEC;
    flags |= if write {
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL
    } else {
        OFlags::RDONLY
    };
    let mode = if write {
        Mode::from_bits_truncate(0o600)
    } else {
        Mode::empty()
    };
    let fd = open(path, flags, mode)?;
    Ok(std::fs::File::from(fd))
}

/// Atomically replace `path` with `contents` (mode 0600).
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut file = open_nofollow(&tmp, true)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Open the teardown lock file (create if needed), without following symlinks.
pub fn open_lock(path: &Path) -> io::Result<std::fs::File> {
    let fd = open(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::from_bits_truncate(0o600),
    )?;
    Ok(std::fs::File::from(fd))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Previous {
    Unset,
    Value(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub unit: String,
    /// The `start` process, with its start time, so a reused pid is not it.
    pub start: ProcessId,
    /// The per-start watcher unit (`gimbal-session-bindpid-<pid>.service`).
    pub watcher: String,
    pub entries: Vec<(String, Previous)>,
}

impl Record {
    /// Build a record for `imported` from the manager environment snapshot.
    pub fn new(
        unit: &str,
        start: ProcessId,
        watcher: &str,
        manager_env: &BTreeMap<String, String>,
        imported: &[(String, String)],
    ) -> Self {
        let entries = imported
            .iter()
            .map(|(name, _)| {
                let prev = match manager_env.get(name) {
                    Some(value) => Previous::Value(value.clone()),
                    None => Previous::Unset,
                };
                (name.clone(), prev)
            })
            .collect();
        Self {
            unit: unit.to_string(),
            start,
            watcher: watcher.to_string(),
            entries,
        }
    }

    pub fn names(&self) -> Vec<&str> {
        self.entries.iter().map(|(n, _)| n.as_str()).collect()
    }

    pub fn serialize(&self) -> String {
        let mut out = String::from("gimbal-session-record 2\n");
        out.push_str(&format!("unit {}\n", self.unit));
        out.push_str(&format!("start {}\n", self.start.serialize()));
        out.push_str(&format!("watcher {}\n", self.watcher));
        for (name, prev) in &self.entries {
            match prev {
                Previous::Unset => out.push_str(&format!("unset {name}\n")),
                Previous::Value(value) if value.is_empty() => {
                    out.push_str(&format!("empty {name}\n"))
                }
                Previous::Value(value) => {
                    out.push_str(&format!("set {name} {}\n", hex_encode(value.as_bytes())))
                }
            }
        }
        out
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut lines = text.lines();
        if lines.next() != Some("gimbal-session-record 2") {
            return Err("bad record header".into());
        }
        let mut unit = None;
        let mut start = None;
        let mut watcher = None;
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for (idx, line) in lines.enumerate() {
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            match parts.next() {
                Some("unit") => {
                    let value = parts
                        .next()
                        .ok_or_else(|| format!("line {}: missing unit", idx + 2))?;
                    if parts.next().is_some() || !value.ends_with(".service") {
                        return Err(format!("line {}: bad unit", idx + 2));
                    }
                    unit = Some(value.to_string());
                }
                Some("start") => {
                    let pid = parts
                        .next()
                        .ok_or_else(|| format!("line {}: missing pid", idx + 2))?;
                    let ticks = parts
                        .next()
                        .ok_or_else(|| format!("line {}: missing start time", idx + 2))?;
                    if parts.next().is_some() {
                        return Err(format!("line {}: trailing data", idx + 2));
                    }
                    let value = ProcessId::parse(&format!("{pid} {ticks}"))
                        .ok_or_else(|| format!("line {}: bad pid or start time", idx + 2))?;
                    start = Some(value);
                }
                Some("watcher") => {
                    let value = parts
                        .next()
                        .ok_or_else(|| format!("line {}: missing watcher", idx + 2))?;
                    if parts.next().is_some()
                        || !value.starts_with("gimbal-session-bindpid-")
                        || !value.ends_with(".service")
                    {
                        return Err(format!("line {}: bad watcher unit", idx + 2));
                    }
                    watcher = Some(value.to_string());
                }
                Some(kind @ ("set" | "unset" | "empty")) => {
                    let name = parts
                        .next()
                        .ok_or_else(|| format!("line {}: missing name", idx + 2))?;
                    if !is_valid_env_name(name)
                        || DENYLIST.contains(&name)
                        || !seen.insert(name.to_string())
                    {
                        return Err(format!("line {}: bad or repeated name", idx + 2));
                    }
                    if kind == "unset" {
                        if parts.next().is_some() {
                            return Err(format!("line {}: trailing data", idx + 2));
                        }
                        entries.push((name.to_string(), Previous::Unset));
                    } else if kind == "empty" {
                        if parts.next().is_some() {
                            return Err(format!("line {}: trailing data", idx + 2));
                        }
                        entries.push((name.to_string(), Previous::Value(String::new())));
                    } else {
                        let hex = parts
                            .next()
                            .ok_or_else(|| format!("line {}: missing value", idx + 2))?;
                        if parts.next().is_some() {
                            return Err(format!("line {}: trailing data", idx + 2));
                        }
                        let bytes =
                            hex_decode(hex).ok_or_else(|| format!("line {}: bad hex", idx + 2))?;
                        let value = String::from_utf8(bytes)
                            .map_err(|_| format!("line {}: value is not UTF-8", idx + 2))?;
                        entries.push((name.to_string(), Previous::Value(value)));
                    }
                }
                Some(_) => return Err(format!("line {}: unknown field", idx + 2)),
                None => {}
            }
        }
        Ok(Self {
            unit: unit.ok_or("record has no unit")?,
            start: start.ok_or("record has no pid")?,
            watcher: watcher.ok_or("record has no watcher")?,
            entries,
        })
    }
}

pub fn read_record(path: &Path) -> io::Result<Option<Record>> {
    let mut file = match open_nofollow(path, false) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if meta.len() > 256 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record too large",
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let record = Record::parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(record))
}

pub fn write_record(path: &Path, record: &Record) -> io::Result<()> {
    write_atomic(path, record.serialize().as_bytes())
}

/// Check a finalize entry again on receipt. The deny list always wins.
pub fn sanitize(name: &str, value: &str) -> bool {
    is_valid_env_name(name)
        && !DENYLIST.contains(&name)
        && !value.contains('\0')
        && value.len() <= 64 * 1024
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Record {
        Record {
            unit: "gimbal-mango.service".into(),
            start: ProcessId {
                pid: 4242,
                start_time: 987654,
            },
            watcher: "gimbal-session-bindpid-4242.service".into(),
            entries: vec![
                (
                    "WAYLAND_DISPLAY".into(),
                    Previous::Value("wayland-1".into()),
                ),
                ("XCURSOR_SIZE".into(), Previous::Unset),
            ],
        }
    }

    #[test]
    fn roundtrip() {
        let text = sample().serialize();
        let parsed = Record::parse(&text).unwrap();
        assert_eq!(parsed, sample());
    }

    #[test]
    fn empty_previous_value_roundtrips() {
        let record = Record {
            unit: "gimbal-mango.service".into(),
            start: ProcessId {
                pid: 1,
                start_time: 2,
            },
            watcher: "gimbal-session-bindpid-1.service".into(),
            entries: vec![("XCURSOR_SIZE".into(), Previous::Value(String::new()))],
        };
        let text = record.serialize();
        assert!(text.contains("\nempty XCURSOR_SIZE\n"), "{text}");
        assert_eq!(Record::parse(&text).unwrap(), record);
    }

    #[test]
    fn values_are_hex_so_newlines_are_safe() {
        let record = Record {
            unit: "gimbal-mango.service".into(),
            start: ProcessId {
                pid: 1,
                start_time: 2,
            },
            watcher: "gimbal-session-bindpid-1.service".into(),
            entries: vec![("DISPLAY".into(), Previous::Value("line1\nline2\t=x".into()))],
        };
        let text = record.serialize();
        assert_eq!(text.lines().count(), 5);
        assert_eq!(Record::parse(&text).unwrap(), record);
    }

    #[test]
    fn rejects_bad_records() {
        assert!(Record::parse("gimbal-session-record 3\n").is_err());
        assert!(Record::parse("gimbal-session-record 1\nunit x\nstart 1 2\n").is_err());
        assert!(
            Record::parse(
                "gimbal-session-record 2\nunit gimbal-mango.service\nstart 1 2\nwatcher gimbal-session-bindpid-1.service\nset LD_PRELOAD 00\n"
            )
            .is_err()
        );
        assert!(
            Record::parse(
                "gimbal-session-record 2\nunit gimbal-mango.service\nstart 1 2\nwatcher gimbal-session-bindpid-1.service\nset FOO zz\n"
            )
            .is_err()
        );
        assert!(
            Record::parse(
                "gimbal-session-record 2\nunit gimbal-mango.service\nstart 1\nwatcher gimbal-session-bindpid-1.service\n"
            )
            .is_err()
        );
        assert!(
            Record::parse(
                "gimbal-session-record 2\nunit gimbal-mango.service\nstart 1 2\nwatcher other.service\n"
            )
            .is_err()
        );
    }

    #[test]
    fn duplicate_names_rejected() {
        let text = "gimbal-session-record 2\nunit gimbal-mango.service\nstart 1 2\nwatcher gimbal-session-bindpid-1.service\nunset FOO\nunset FOO\n";
        assert!(Record::parse(text).is_err());
    }

    #[test]
    fn sanitize_rules() {
        assert!(sanitize("WAYLAND_DISPLAY", "wayland-0"));
        assert!(!sanitize("LD_PRELOAD", "/tmp/x.so"));
        assert!(!sanitize("lower", "x"));
        assert!(!sanitize("FOO", "a\0b"));
        assert!(!sanitize("FOO", &"x".repeat(70 * 1024)));
    }

    #[test]
    fn hex_roundtrip() {
        let value = b"a\nb\0c\xff";
        assert_eq!(hex_decode(&hex_encode(value)).unwrap(), value);
        assert!(hex_decode("abc").is_none());
        assert!(hex_decode("zz").is_none());
    }
}
