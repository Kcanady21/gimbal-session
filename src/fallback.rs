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

pub const MAX_HISTORY: usize = 200;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub count: u32,
    /// `(unix-seconds, success?, reason)`.
    pub history: Vec<(u64, bool, String)>,
}

impl State {
    pub fn should_skip_managed(&self) -> bool {
        self.count >= 2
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

pub fn state_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("gimbal-session/fallback")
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

pub fn record_failure(path: &Path, reason: &str) -> io::Result<()> {
    let mut state = read(path);
    let reason: String = reason
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .take(200)
        .collect();
    state.count = state.count.saturating_add(1);
    state.history.push((now(), false, reason));
    trim(&mut state);
    write(path, &state)
}

pub fn record_success(path: &Path) -> io::Result<()> {
    let mut state = read(path);
    state.count = 0;
    state.history.push((now(), true, String::new()));
    trim(&mut state);
    write(path, &state)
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
        .filter(|(name, _)| name != "GIMBAL_SESSION_SKIP_LOGIND_CHECK")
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
            history: vec![(10, false, "never ready".into()), (20, true, String::new())],
        };
        assert_eq!(parse(&serialize(&state)).unwrap(), state);
    }

    #[test]
    fn skip_after_two() {
        let mut state = State::default();
        assert!(!state.should_skip_managed());
        state.count = 1;
        assert!(!state.should_skip_managed());
        state.count = 2;
        assert!(state.should_skip_managed());
    }

    #[test]
    fn failures_since_success() {
        let state = State {
            count: 2,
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
