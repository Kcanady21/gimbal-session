//! Configuration loading.
//!
//! There is deliberately no TOML crate. The format is a strict `key = value`
//! line format; a malformed file is ignored as a whole and the built-in
//! defaults are used. A bad config must never block login.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The allowlist from design section 3.1.4, plus Mango's IPC socket.
///
/// `MANGO_INSTANCE_SIGNATURE` (HANDOFF-23): Noctalia runs as a user service
/// (`noctalia.service`, so it restarts after a crash) instead of a child of
/// Mango. Its Mango integration (workspaces, `mmsg`) finds Mango only through
/// this name, which a user service gets from the manager, not from Mango. The
/// teardown record removes it again at logout, and the compositor unit unsets
/// it (`STALE_DISPLAY_VARS`), so a stale value never reaches the next Mango.
pub const DEFAULT_ALLOW: &[&str] = &[
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_ID",
    "XCURSOR_THEME",
    "XCURSOR_SIZE",
    "MANGO_INSTANCE_SIGNATURE",
];

/// Compiled-in denylist from design section 3.1.4. It always wins over
/// `env.allow`.
pub const DENYLIST: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "PYTHONPATH",
    "PERL5LIB",
    "GIO_MODULE_DIR",
    "GTK_MODULES",
    "GTK_PATH",
    "QT_PLUGIN_PATH",
    "NODE_OPTIONS",
    "BASH_ENV",
    "ENV",
    // systemd injects these into services that receive file descriptors.
    // They describe the parent's descriptors, not the session, and must never
    // be imported or passed to a launched application.
    "LISTEN_FDS",
    "LISTEN_PID",
    "LISTEN_FDNAMES",
    "LISTEN_PIDFDID",
];

/// The config shipped with the package. The Nix package points this at its own
/// `$out/share/gimbal-session/config` at build time; the built-in value is the
/// Ubuntu source-build default. Neither is required: the NixOS module writes
/// [`ETC_CONFIG`], which is the path that matters there.
pub const SYSTEM_CONFIG: &str = match option_env!("GIMBAL_SESSION_SYSTEM_CONFIG") {
    Some(path) => path,
    None => "/usr/share/gimbal-session/config",
};
pub const ETC_CONFIG: &str = "/etc/gimbal-session/config";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Extra names added to [`DEFAULT_ALLOW`].
    pub env_allow: Vec<String>,
    pub ready_timeout: Duration,
    pub compositor_path: PathBuf,
    pub fallback_path: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            env_allow: Vec::new(),
            ready_timeout: Duration::from_secs(20),
            // No compiled-in compositor. NixOS has no /usr/bin/mango; the
            // module writes both paths to ETC_CONFIG. validate_binary_paths()
            // turns a missing config into a clear error at `start`.
            compositor_path: PathBuf::new(),
            fallback_path: PathBuf::new(),
        }
    }
}

/// A value that is valid as an environment variable name.
pub fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

impl Config {
    /// Validate one configured binary. Kept separate from
    /// [`Self::validate_binary_paths`] so `start` can tell an unusable
    /// compositor apart from an unusable fallback (design §7.2 / R3).
    pub fn validate_binary_path(key: &str, path: &Path) -> Result<(), String> {
        if path.as_os_str().is_empty() {
            return Err(format!(
                "no {key} configured; set it to a store path in {ETC_CONFIG}"
            ));
        }
        let meta = std::fs::metadata(path).map_err(|err| format!(
            "{key} {} does not exist or cannot be read: {err}; set it in {ETC_CONFIG}",
            path.display()
        ))?;
        if !meta.is_file() {
            return Err(format!(
                "{key} {} is not a regular file; set it in {ETC_CONFIG}",
                path.display()
            ));
        }
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "{key} {} is not executable; set it in {ETC_CONFIG}",
                path.display()
            ));
        }
        Ok(())
    }

    /// Fail before touching the user manager when a configured binary is
    /// missing. There is no `/usr/bin/mango` on NixOS, so an unconfigured or
    /// stale path must say what to fix instead of failing later with an
    /// opaque systemd "no such file" error.
    pub fn validate_binary_paths(&self) -> Result<(), String> {
        for (key, path) in [
            ("compositor.path", &self.compositor_path),
            ("fallback.path", &self.fallback_path),
        ] {
            Self::validate_binary_path(key, path)?;
        }
        Ok(())
    }

    /// The effective allowlist: built-in names plus configured extras, minus
    /// the compiled-in denylist, de-duplicated, in declaration order.
    pub fn allowlist(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for name in DEFAULT_ALLOW
            .iter()
            .map(|s| s.to_string())
            .chain(self.env_allow.iter().cloned())
        {
            if DENYLIST.contains(&name.as_str()) {
                continue;
            }
            if !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }

    /// The configured search path, in increasing priority order.
    pub fn search_paths() -> Vec<PathBuf> {
        let mut paths = vec![PathBuf::from(SYSTEM_CONFIG), PathBuf::from(ETC_CONFIG)];
        let user = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
        if let Some(dir) = user {
            paths.push(dir.join("gimbal-session/config"));
        }
        paths
    }

    /// Load all config files. Returns the merged config and warnings.
    ///
    /// Warnings never contain values from the files, only paths and keys, so
    /// they are safe to log.
    pub fn load() -> (Config, Vec<String>) {
        Self::load_from(&Self::search_paths())
    }

    pub fn load_from(paths: &[PathBuf]) -> (Config, Vec<String>) {
        let mut cfg = Config::default();
        let mut warnings = Vec::new();
        for path in paths {
            if let Ok(meta) = std::fs::metadata(path)
                && meta.len() > 1024 * 1024
            {
                warnings.push(format!("ignoring {}: larger than 1 MiB", path.display()));
                continue;
            }
            match std::fs::read_to_string(path) {
                Ok(text) => match parse(&text) {
                    Ok(file) => cfg.apply(file),
                    Err(err) => warnings.push(format!(
                        "ignoring {}: {}; using defaults from here",
                        path.display(),
                        err
                    )),
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => warnings.push(format!(
                    "cannot read {}: {}; using defaults from here",
                    path.display(),
                    err
                )),
            }
        }
        (cfg, warnings)
    }

    fn apply(&mut self, file: FileConfig) {
        self.env_allow.extend(file.env_allow);
        if let Some(v) = file.ready_timeout {
            self.ready_timeout = v;
        }
        if let Some(v) = file.compositor_path {
            self.compositor_path = v;
        }
        if let Some(v) = file.fallback_path {
            self.fallback_path = v;
        }
        // Keep de-duplication stable across files.
        let mut seen = Vec::new();
        self.env_allow.retain(|n| {
            if seen.contains(n) {
                false
            } else {
                seen.push(n.clone());
                true
            }
        });
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FileConfig {
    env_allow: Vec<String>,
    ready_timeout: Option<Duration>,
    compositor_path: Option<PathBuf>,
    fallback_path: Option<PathBuf>,
}

fn parse(text: &str) -> Result<FileConfig, String> {
    let mut out = FileConfig::default();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("line {}: expected `key = value`", idx + 1));
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "env.allow" => {
                if value.is_empty() {
                    continue;
                }
                for name in value.split_whitespace() {
                    if !is_valid_env_name(name) {
                        return Err(format!("line {}: invalid environment name", idx + 1));
                    }
                    out.env_allow.push(name.to_string());
                }
            }
            "ready.timeout" => {
                let secs: u64 = value
                    .parse()
                    .map_err(|_| format!("line {}: ready.timeout is not a number", idx + 1))?;
                if !(1..=600).contains(&secs) {
                    return Err(format!(
                        "line {}: ready.timeout must be between 1 and 600",
                        idx + 1
                    ));
                }
                out.ready_timeout = Some(Duration::from_secs(secs));
            }
            "compositor.path" => out.compositor_path = Some(parse_path(value, idx)?),
            "fallback.path" => out.fallback_path = Some(parse_path(value, idx)?),
            _ => return Err(format!("line {}: unknown key", idx + 1)),
        }
    }
    Ok(out)
}

fn parse_path(value: &str, idx: usize) -> Result<PathBuf, String> {
    let path = Path::new(value);
    if value.is_empty() || !path.is_absolute() {
        return Err(format!("line {}: path must be absolute", idx + 1));
    }
    Ok(path.to_path_buf())
}

/// Build a map of the current process environment for the given names.
pub fn collect_allowed(allow: &[String]) -> Vec<(String, String)> {
    let env: HashMap<String, String> = std::env::vars().collect();
    allow
        .iter()
        .filter(|name| !DENYLIST.contains(&name.as_str()))
        .filter_map(|name| env.get(name).map(|v| (name.clone(), v.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gimbal-session-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    /// HANDOFF-23: Noctalia, a user service, finds Mango only through the
    /// manager's environment.
    #[test]
    fn mango_ipc_socket_reaches_the_manager() {
        assert!(
            Config::default()
                .allowlist()
                .contains(&"MANGO_INSTANCE_SIGNATURE".to_string())
        );
    }

    #[test]
    fn defaults() {
        let cfg = Config::default();
        assert_eq!(cfg.ready_timeout, Duration::from_secs(20));
        assert_eq!(cfg.allowlist(), DEFAULT_ALLOW);
        // No Debian /usr/bin/mango default on the NixOS branch.
        assert!(cfg.compositor_path.as_os_str().is_empty());
        assert!(cfg.fallback_path.as_os_str().is_empty());
        assert!(cfg.validate_binary_paths().is_err());
    }

    #[test]
    fn binary_paths_must_exist_and_be_executable() {
        let dir = std::env::temp_dir().join(format!("gimbal-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("runnable");
        std::fs::write(&exe, b"#!/bin/true\n").unwrap();
        let mut perms = std::fs::metadata(&exe).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&exe, perms).unwrap();
        let plain = dir.join("plain");
        std::fs::write(&plain, b"x").unwrap();

        let mut cfg = Config {
            compositor_path: exe.clone(),
            fallback_path: exe.clone(),
            ..Default::default()
        };
        assert!(cfg.validate_binary_paths().is_ok(), "both executables");

        cfg.fallback_path = plain.clone();
        assert!(cfg.validate_binary_paths().is_err(), "not executable");

        cfg.fallback_path = dir.join("absent");
        assert!(cfg.validate_binary_paths().is_err(), "does not exist");

        cfg.fallback_path = exe.clone();
        cfg.compositor_path = PathBuf::new();
        assert!(cfg.validate_binary_paths().is_err(), "unset");

        std::fs::remove_file(&exe).unwrap();
        std::fs::remove_file(&plain).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn parse_adds_names_and_overrides() {
        let a = tmp(
            "a",
            "# comment\nenv.allow = FOO BAR\nready.timeout = 5\ncompositor.path = /bin/true\n",
        );
        let (cfg, warns) = Config::load_from(std::slice::from_ref(&a));
        assert!(warns.is_empty(), "{warns:?}");
        assert_eq!(cfg.ready_timeout, Duration::from_secs(5));
        assert_eq!(cfg.compositor_path, PathBuf::from("/bin/true"));
        assert!(cfg.allowlist().contains(&"FOO".to_string()));
        std::fs::remove_file(a).unwrap();
    }

    #[test]
    fn later_file_wins() {
        let a = tmp("later-a", "ready.timeout = 5\n");
        let b = tmp("later-b", "ready.timeout = 9\n");
        let (cfg, _) = Config::load_from(&[a.clone(), b.clone()]);
        assert_eq!(cfg.ready_timeout, Duration::from_secs(9));
        std::fs::remove_file(a).unwrap();
        std::fs::remove_file(b).unwrap();
    }

    #[test]
    fn bad_file_is_ignored_entirely() {
        let a = tmp("bad", "ready.timeout = 5\nnonsense = 1\n");
        let (cfg, warns) = Config::load_from(std::slice::from_ref(&a));
        assert_eq!(cfg.ready_timeout, Duration::from_secs(20));
        assert_eq!(warns.len(), 1);
        std::fs::remove_file(a).unwrap();
    }

    #[test]
    fn denylist_cannot_be_overridden() {
        let a = tmp("deny", "env.allow = LD_PRELOAD FOO\n");
        let (cfg, warns) = Config::load_from(std::slice::from_ref(&a));
        assert!(warns.is_empty());
        let allow = cfg.allowlist();
        assert!(!allow.contains(&"LD_PRELOAD".to_string()));
        assert!(allow.contains(&"FOO".to_string()));
        std::fs::remove_file(a).unwrap();
    }

    #[test]
    fn invalid_names_rejected() {
        assert!(is_valid_env_name("FOO_BAR2"));
        assert!(is_valid_env_name("_X"));
        assert!(!is_valid_env_name("foo"));
        assert!(!is_valid_env_name("2FOO"));
        assert!(!is_valid_env_name("FOO-BAR"));
        assert!(!is_valid_env_name(""));
    }

    #[test]
    fn relative_path_rejected() {
        let a = tmp("relpath", "compositor.path = mango\n");
        let (cfg, warns) = Config::load_from(std::slice::from_ref(&a));
        assert!(cfg.compositor_path.as_os_str().is_empty());
        assert_eq!(warns.len(), 1);
        std::fs::remove_file(a).unwrap();
    }
}
