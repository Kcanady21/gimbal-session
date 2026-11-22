//! Process identity: a pid *and* its start time.
//!
//! A pid alone is not an identity. Under linger the runtime directory outlives
//! logout, and a stale pid in `start.pid` or the teardown record can be reused
//! by an unrelated process. That made `start` refuse every login and let
//! `stop` signal the wrong process. Field 22 of `/proc/<pid>/stat` (starttime,
//! in clock ticks since boot) changes when a pid is reused, so a pair is safe
//! to compare.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// A pid together with its kernel start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessId {
    pub pid: i32,
    pub start_time: u64,
}

impl ProcessId {
    /// Capture `pid` now. `None` when the process is already gone.
    pub fn capture(pid: i32) -> Option<Self> {
        let start_time = start_time(pid)?;
        Some(Self { pid, start_time })
    }

    /// Capture this process.
    pub fn current() -> Option<Self> {
        Self::capture(std::process::id() as i32)
    }

    /// True only if the pid still has the recorded start time. A reused pid
    /// fails that test. The executable is deliberately *not* compared: when
    /// the installed binary is replaced while `start` runs, the kernel's
    /// `/proc/<pid>/exe` link gains a ` (deleted)` suffix, which would make a
    /// live session look dead.
    pub fn is_alive(&self) -> bool {
        start_time(self.pid) == Some(self.start_time)
    }

    pub fn serialize(&self) -> String {
        format!("{} {}", self.pid, self.start_time)
    }

    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split_whitespace();
        let pid: i32 = parts.next()?.parse().ok()?;
        let start_time: u64 = parts.next()?.parse().ok()?;
        if pid <= 0 || parts.next().is_some() {
            return None;
        }
        Some(Self { pid, start_time })
    }
}

/// Field 22 of `/proc/<pid>/stat`: starttime in clock ticks since boot.
pub fn start_time(pid: i32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_start_time(&text)
}

/// Parse field 22 from the text of `/proc/<pid>/stat`. The comm field may
/// contain spaces and parentheses, so start after the *last* `)`.
pub fn parse_start_time(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // The first field after `)` is field 3 (state); field 22 is index 19.
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// True if a `/proc/<pid>/exe` link (`link`) points at `expected`.
///
/// When an executable is replaced or removed while it runs, the kernel
/// appends ` (deleted)` to `/proc/<pid>/exe`, and `current_exe()` in the
/// running process returns that suffixed path. Strip the suffix from both
/// sides before comparing, so a replaced binary is still recognised.
pub fn exe_link_matches(link: &Path, expected: &Path) -> bool {
    let link = strip_deleted(link);
    let expected = strip_deleted(expected);
    match (link.canonicalize(), expected.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => link == expected,
    }
}

fn strip_deleted(path: &Path) -> std::path::PathBuf {
    match path.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(stripped) => std::path::PathBuf::from(stripped),
        None => path.to_path_buf(),
    }
}

/// File identity used by the fallback marker: device, inode, size and mtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime: i64,
}

impl FileIdentity {
    pub fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime: meta.mtime(),
        })
    }

    pub fn serialize(&self) -> String {
        format!("{} {} {} {}", self.dev, self.ino, self.size, self.mtime)
    }

    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split_whitespace();
        let dev = parts.next()?.parse().ok()?;
        let ino = parts.next()?.parse().ok()?;
        let size = parts.next()?.parse().ok()?;
        let mtime = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            dev,
            ino,
            size,
            mtime,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_start_time_after_a_tricky_comm() {
        let stat = "4242 (weird ) name) S 1 4242 4242 0 -1 4194560 100 0 0 0 \
                    1 2 0 0 20 0 1 0 987654 999 4096";
        assert_eq!(parse_start_time(stat), Some(987654));
    }

    #[test]
    fn rejects_a_short_stat_line() {
        assert_eq!(parse_start_time("1 (x) S 0"), None);
        assert_eq!(parse_start_time("no parentheses"), None);
    }

    #[test]
    fn process_id_roundtrip() {
        let id = ProcessId {
            pid: 4242,
            start_time: 987654,
        };
        assert_eq!(ProcessId::parse(&id.serialize()), Some(id));
        assert_eq!(ProcessId::parse("4242"), None);
        assert_eq!(ProcessId::parse("4242 1 2"), None);
        assert_eq!(ProcessId::parse("0 1"), None);
        assert_eq!(ProcessId::parse("-1 1"), None);
    }

    #[test]
    fn own_process_is_alive() {
        let me = ProcessId::current().expect("own /proc entry");
        assert!(me.is_alive());
    }

    #[test]
    fn a_wrong_start_time_is_not_alive() {
        let mut me = ProcessId::current().expect("own /proc entry");
        me.start_time = me.start_time.wrapping_add(1);
        assert!(!me.is_alive());
    }

    #[test]
    fn a_deleted_exe_link_still_matches() {
        let expected = Path::new("/usr/bin/gimbal-session");
        assert!(exe_link_matches(
            Path::new("/usr/bin/gimbal-session (deleted)"),
            expected
        ));
        assert!(exe_link_matches(
            Path::new("/usr/bin/gimbal-session"),
            Path::new("/usr/bin/gimbal-session (deleted)")
        ));
        assert!(!exe_link_matches(
            Path::new("/usr/bin/something-else (deleted)"),
            expected
        ));
    }

    #[test]
    fn file_identity_roundtrip() {
        let id = FileIdentity {
            dev: 1,
            ino: 2,
            size: 3,
            mtime: 4,
        };
        assert_eq!(FileIdentity::parse(&id.serialize()), Some(id));
        assert_eq!(FileIdentity::parse("1 2 3"), None);
        assert_eq!(FileIdentity::parse("1 2 3 4 5"), None);
    }
}
