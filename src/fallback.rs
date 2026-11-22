//! The fallback marker (design section 7).
//!
//! `$XDG_STATE_HOME/gimbal-session/fallback` records consecutive managed-start
//! failures and keeps their history even after the counter resets. A bad
//! marker must never block login, so parse errors are treated as "no
//! failures".

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::env::open_nofollow;
use crate::logging;
use crate::process::FileIdentity;

pub const MAX_HISTORY: usize = 200;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub count: u32,
    /// Identity of `compositor.path` at the last failure. A rebuilt or updated
    /// compositor gets one managed retry even when the count is already 2.
    pub last_identity: Option<FileIdentity>,
    /// `(unix-seconds, success?, reason)`.
    pub history: Vec<(u64, bool, String)>,
}

impl State {
    /// Skip the managed path only when the same compositor has failed twice in
    /// a row. A different binary identity earns one more managed attempt.
    pub fn should_skip_managed(&self, current: Option<&FileIdentity>) -> bool {
        if self.count < 2 {
            return false;
        }
        match (&self.last_identity, current) {
            (Some(last), Some(current)) => last == current,
            // A failure recorded while `compositor.path` was missing has no
            // identity. Give that one managed retry too, exactly like a
            // changed identity: if it fails again, the new identity is stored
            // and the path is skipped from then on.
            (None, Some(_)) => false,
            _ => true,
        }
    }

    /// Failures since the last success, for the notification.
    pub fn failures_since_success(&self) -> usize {
        let mut n = 0;
        for (_, success, _) in self.history.iter().rev() {
            if *success {
                break;
            }
            n += 1;
        }
        n
    }

    pub fn last_failure_reason(&self) -> Option<&str> {
        self.history
            .iter()
            .rev()
            .find(|(_, success, _)| !success)
            .map(|(_, _, reason)| reason.as_str())
    }
}

fn state_base(
    xdg_state_home: Option<PathBuf>,
    home: Option<PathBuf>,
    xdg_runtime_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    xdg_state_home
        .filter(|p| p.is_absolute())
        .or_else(|| {
            home.map(|h| h.join(".local/state"))
                .filter(|p| p.is_absolute())
        })
        .or_else(|| xdg_runtime_dir.filter(|p| p.is_absolute()))
}

pub fn state_path() -> PathBuf {
    let base = state_base(
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
    );
    match base {
        Some(base) => base.join("gimbal-session/fallback"),
        // Never the shared /tmp. The session directory is already user-private
        // and mode 0700.
        None => crate::env::session_dir().join("fallback"),
    }
}

pub fn read(path: &Path) -> State {
    let mut file = match open_nofollow(path, false) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return State::default(),
        Err(err) => {
            logging::warn(&format!("cannot read fallback marker: {err}"));
            return State::default();
        }
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => {
            logging::warn(&format!("cannot read fallback marker: {err}"));
            return State::default();
        }
    };
    if meta.len() > 1024 * 1024 {
        logging::warn("ignoring fallback marker: larger than 1 MiB");
        return State::default();
    }
    let mut text = String::new();
    if let Err(err) = std::io::Read::read_to_string(&mut file, &mut text) {
        logging::warn(&format!("cannot read fallback marker: {err}"));
        return State::default();
    }
    parse(&text).unwrap_or_else(|err| {
        logging::warn(&format!("ignoring fallback marker: {err}"));
        State::default()
    })
}

pub fn parse(text: &str) -> Result<State, String> {
    let mut state = State::default();
    for (idx, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("count ") {
            state.count = rest
                .parse()
                .map_err(|_| format!("line {}: bad count", idx + 1))?;
        } else if let Some(rest) = line.strip_prefix("identity ") {
            state.last_identity = Some(
                FileIdentity::parse(rest)
                    .ok_or_else(|| format!("line {}: bad identity", idx + 1))?,
            );
        } else if let Some(rest) = line.strip_prefix("failure ") {
            let (ts, reason) = rest
                .split_once(' ')
                .ok_or_else(|| format!("line {}: bad failure", idx + 1))?;
            let ts: u64 = ts
                .parse()
                .map_err(|_| format!("line {}: bad timestamp", idx + 1))?;
            state.history.push((ts, false, reason.to_string()));
        } else if let Some(rest) = line.strip_prefix("success ") {
            let ts: u64 = rest
                .parse()
                .map_err(|_| format!("line {}: bad timestamp", idx + 1))?;
            state.history.push((ts, true, String::new()));
        } else {
            return Err(format!("line {}: unknown field", idx + 1));
        }
    }
    Ok(state)
}

pub fn serialize(state: &State) -> String {
    let mut out = format!("count {}\n", state.count);
    if let Some(identity) = &state.last_identity {
        out.push_str(&format!("identity {}\n", identity.serialize()));
    }
    for (ts, success, reason) in &state.history {
        if *success {
            out.push_str(&format!("success {ts}\n"));
        } else {
            out.push_str(&format!("failure {ts} {reason}\n"));
        }
    }
    out
}

fn write(path: &Path, state: &State) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        builder.mode(0o700);
        builder.create(dir)?;
    }
    crate::env::write_atomic(path, serialize(state).as_bytes())
}

pub fn record_failure(
    path: &Path,
    reason: &str,
    identity: Option<FileIdentity>,
) -> io::Result<()> {
    let mut state = read(path);
    state.count = state.count.saturating_add(1);
    state.last_identity = identity;
    state.history.push((now(), false, clean_reason(reason)));
    trim(&mut state);
    write(path, &state)
}

pub fn record_success(path: &Path) -> io::Result<()> {
    let mut state = read(path);
    state.count = 0;
    state.last_identity = None;
    state.history.push((now(), true, String::new()));
    trim(&mut state);
    write(path, &state)
}

/// Cut a failure reason down to its first clause and drop anything after a
/// `=`. systemd echoes an invalid `NAME=value` back in its error text, and a
/// value must never end up in the marker or a notification.
pub fn clean_reason(reason: &str) -> String {
    let first = reason.lines().next().unwrap_or("");
    let first = first.split(';').next().unwrap_or(first);
    let first = match first.find('=') {
        Some(index) => &first[..index],
        None => first,
    };
    first.trim().chars().take(200).collect()
}

fn trim(state: &mut State) {
    if state.history.len() > MAX_HISTORY {
        let excess = state.history.len() - MAX_HISTORY;
        state.history.drain(0..excess);
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Replace this process with plain Mango, with the login environment but
/// without anything gimbal-session added.
pub fn exec_fallback(path: &Path) -> ! {
    let env: BTreeMap<String, String> = std::env::vars()
        .filter(|(name, _)| name != "MANGO_NO_SESSION")
        .filter(|(name, _)| name != crate::SELFTEST_ENV)
        .collect();
    let err = Command::new(path).env_clear().envs(env).exec();
    logging::error(&format!("cannot exec fallback {}: {err}", path.display()));
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let state = State {
            count: 2,
            last_identity: Some(FileIdentity {
                dev: 1,
                ino: 2,
                size: 3,
                mtime: 4,
            }),
            history: vec![(10, false, "never ready".into()), (20, true, String::new())],
        };
        assert_eq!(parse(&serialize(&state)).unwrap(), state);
    }

    #[test]
    fn skip_after_two() {
        let mut state = State::default();
        let identity = FileIdentity {
            dev: 1,
            ino: 2,
            size: 3,
            mtime: 4,
        };
        assert!(!state.should_skip_managed(Some(&identity)));
        state.count = 1;
        assert!(!state.should_skip_managed(Some(&identity)));
        state.count = 2;
        state.last_identity = Some(identity);
        assert!(state.should_skip_managed(Some(&identity)));
        // An unknown current identity cannot prove the compositor changed.
        assert!(state.should_skip_managed(None));
        // A failure stored without an identity still gets one managed retry.
        state.last_identity = None;
        assert!(!state.should_skip_managed(Some(&identity)));
        let changed = FileIdentity {
            dev: 1,
            ino: 9,
            size: 3,
            mtime: 4,
        };
        assert!(!state.should_skip_managed(Some(&changed)));
    }

    #[test]
    fn state_base_ignores_relative_paths() {
        assert_eq!(
            state_base(
                Some("/x".into()),
                Some("/h".into()),
                Some("/r".into())
            ),
            Some("/x".into())
        );
        assert_eq!(
            state_base(Some("rel".into()), Some("/h".into()), Some("/r".into())),
            Some("/h/.local/state".into())
        );
        assert_eq!(
            state_base(None, Some("rel".into()), Some("/r".into())),
            Some("/r".into())
        );
        assert_eq!(state_base(None, None, Some("rel".into())), None);
    }

    #[test]
    fn reason_is_cut_to_one_clause() {
        assert_eq!(clean_reason("never ready"), "never ready");
        assert_eq!(
            clean_reason("StartUnit failed: Invalid environment=SECRET"),
            "StartUnit failed: Invalid environment"
        );
        assert_eq!(clean_reason("first; second"), "first");
        assert_eq!(clean_reason("line one\nline two"), "line one");
    }

    #[test]
    fn failures_since_success() {
        let state = State {
            count: 2,
            last_identity: None,
            history: vec![
                (1, false, "a".into()),
                (2, true, String::new()),
                (3, false, "b".into()),
                (4, false, "c".into()),
            ],
        };
        assert_eq!(state.failures_since_success(), 2);
        assert_eq!(state.last_failure_reason(), Some("c"));
    }

    #[test]
    fn bad_marker_is_default() {
        assert!(parse("nonsense\n").is_err());
        assert!(parse("count x\n").is_err());
    }
}
