//! Logging.
//!
//! S1 logs to stderr rather than speaking the journal's native socket
//! protocol. The session services carry `SyslogIdentifier=gimbal-session`, so
//! systemd tags everything a service writes with that identifier. A `start`
//! run directly by greetd has its stderr captured by greetd. This avoids a
//! second, hand-written protocol in the login path; the trade-off (the
//! identifier is the unit's, not ours, when greetd runs us) is recorded in
//! notes/S1.md.
//!
//! Callers must never pass environment values here, only names.

pub fn info(message: &str) {
    eprintln!("gimbal-session: {message}");
}

pub fn warn(message: &str) {
    eprintln!("gimbal-session: warning: {message}");
}

pub fn error(message: &str) {
    eprintln!("gimbal-session: error: {message}");
}
