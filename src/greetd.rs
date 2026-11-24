//! Contract test 10: the static greetd, session-entry and PAM checks.
//!
//! Everything here is read-only and runs inside the canary after the upgrade,
//! which is what makes it a gate test: a new greetd unit, config, session
//! entry or PAM stack is parsed as installed. No greeter is started and no VT
//! is used.
//!
//! Names and paths are printed; file contents never are.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::manifest::{self, Value};

pub struct Report {
    pub config_path: PathBuf,
    pub config_source: String,
    pub session_entries: Vec<String>,
    pub pam_chain: Vec<String>,
    pub pam_module: PathBuf,
}

pub fn check() -> Result<Report, String> {
    check_at(Path::new("/"), true)
}

pub fn check_at(root: &Path, use_systemctl: bool) -> Result<Report, String> {
    let (config_path, config_source) = greetd_config_path(root, use_systemctl)?;
    check_greetd_config(root, &config_path)?;
    let session_entries = check_session_entries(root)?;
    let (pam_chain, pam_module) = check_pam(root)?;
    Ok(Report {
        config_path,
        config_source,
        session_entries,
        pam_chain,
        pam_module,
    })
}

// ---------------------------------------------------------------------------
// greetd config

fn greetd_config_path(root: &Path, use_systemctl: bool) -> Result<(PathBuf, String), String> {
    if use_systemctl && let Some(config) = systemd_exec_start_config() {
        return Ok((PathBuf::from(config), "greetd.service ExecStart".into()));
    }
    if let Some(config) = unit_file_exec_start_config(root)? {
        return Ok((
            PathBuf::from(config),
            "greetd.service unit file (the unit is masked in the container)".into(),
        ));
    }
    Ok((
        PathBuf::from("/etc/greetd/config.toml"),
        "greetd's default config path".into(),
    ))
}

fn systemd_exec_start_config() -> Option<String> {
    let output = Command::new("/usr/bin/systemctl")
        .args(["show", "greetd.service", "-p", "ExecStart", "--value"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    argv_from_show(&text).and_then(|argv| config_from_argv(&argv))
}

/// The `argv[]=` array in `systemctl show -p ExecStart` output, first command
/// only. systemd escapes spaces and backslashes as `\x20` and `\\`.
fn argv_from_show(text: &str) -> Option<Vec<String>> {
    let start = text.find("argv[]=")? + "argv[]=".len();
    let rest = &text[start..];
    let end = rest.find(" ;").unwrap_or(rest.len());
    let command = rest[..end].trim();
    Some(command.split_whitespace().map(unescape_unit_word).collect())
}

fn unescape_unit_word(word: &str) -> String {
    let mut out = String::new();
    let bytes = word.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' && index + 1 < bytes.len() {
            if index + 3 < bytes.len()
                && bytes[index + 1] == b'x'
                && let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 2]), hex_value(bytes[index + 3]))
            {
                out.push(char::from(high * 16 + low));
                index += 4;
                continue;
            }
            if bytes[index + 1] == b'\\' {
                out.push('\\');
                index += 2;
                continue;
            }
        }
        out.push(char::from(bytes[index]));
        index += 1;
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn config_from_argv(argv: &[String]) -> Option<String> {
    let mut index = 0;
    while index < argv.len() {
        if argv[index] == "--config" {
            return argv.get(index + 1).cloned();
        }
        index += 1;
    }
    None
}

fn unit_file_exec_start_config(root: &Path) -> Result<Option<String>, String> {
    let unit = first_existing(&[
        root.join("etc/systemd/system/greetd.service"),
        root.join("run/systemd/system/greetd.service"),
        root.join("usr/lib/systemd/system/greetd.service"),
        root.join("lib/systemd/system/greetd.service"),
    ]);
    let Some(unit) = unit else {
        return Ok(None);
    };
    let mut values = Vec::new();
    apply_unit_file(&unit, &mut values)?;
    for dir in [
        root.join("usr/lib/systemd/system/greetd.service.d"),
        root.join("lib/systemd/system/greetd.service.d"),
        root.join("run/systemd/system/greetd.service.d"),
        root.join("etc/systemd/system/greetd.service.d"),
    ] {
        for dropin in conf_files(&dir)? {
            apply_unit_file(&dropin, &mut values)?;
        }
    }
    let Some(first) = values.first() else {
        return Ok(None);
    };
    let argv: Vec<String> = first
        .split_whitespace()
        .map(|word| word.trim_matches(['"', '\'']).to_string())
        .collect();
    Ok(config_from_argv(&argv))
}

fn first_existing(paths: &[PathBuf]) -> Option<PathBuf> {
    paths.iter().find(|path| path.is_file()).cloned()
}

fn conf_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("cannot list {}: {err}", dir.display())),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| format!("cannot list {}: {err}", dir.display()))?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "conf") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn apply_unit_file(path: &Path, values: &mut Vec<String>) -> Result<(), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "ExecStart" {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            values.clear();
        } else {
            values.push(value.to_string());
        }
    }
    Ok(())
}

fn check_greetd_config(root: &Path, path: &Path) -> Result<(), String> {
    let real = rooted(root, path);
    let meta = std::fs::metadata(&real)
        .map_err(|err| format!("cannot read greetd config {}: {err}", path.display()))?;
    if meta.len() > manifest::MAX_MANIFEST_SIZE {
        return Err(format!(
            "greetd config {} is larger than {} bytes",
            path.display(),
            manifest::MAX_MANIFEST_SIZE
        ));
    }
    let text = std::fs::read_to_string(&real)
        .map_err(|err| format!("cannot read greetd config {}: {err}", path.display()))?;
    let document = manifest::parse(&text)
        .map_err(|err| format!("greetd config {} is invalid: {err}", path.display()))?;

    let vt = document
        .get("terminal", "vt")
        .and_then(Value::as_int)
        .ok_or("greetd config has no integer [terminal] vt")?;
    if !(1..=63).contains(&vt) {
        return Err(format!("greetd [terminal] vt is {vt}, outside 1..=63"));
    }
    let command = document
        .get("default_session", "command")
        .and_then(Value::as_str)
        .ok_or("greetd config has no [default_session] command")?;
    let user = document
        .get("default_session", "user")
        .and_then(Value::as_str)
        .ok_or("greetd config has no [default_session] user")?;

    let first = command
        .split_whitespace()
        .next()
        .ok_or("[default_session] command is empty")?;
    if resolve_executable(root, first).is_none() {
        return Err(format!(
            "[default_session] command `{first}` is not an existing executable"
        ));
    }
    if !user_exists(root, user) {
        return Err(format!(
            "[default_session] user `{user}` is not in /etc/passwd"
        ));
    }
    Ok(())
}

fn user_exists(root: &Path, user: &str) -> bool {
    if user.is_empty() || user.contains(':') {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(rooted(root, Path::new("/etc/passwd"))) else {
        return false;
    };
    text.lines()
        .filter_map(|line| line.split(':').next())
        .any(|name| name == user)
}

/// `root.join(path.without the leading /)`, and `path` unchanged for `/`.
fn rooted(root: &Path, path: &Path) -> PathBuf {
    if root == Path::new("/") {
        return path.to_path_buf();
    }
    root.join(path.strip_prefix("/").unwrap_or(path))
}

pub fn resolve_executable(root: &Path, name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let candidate = rooted(root, Path::new(name));
        return is_executable(&candidate).then_some(candidate);
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = rooted(root, &dir.join(name));
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// session entries

fn check_session_entries(root: &Path) -> Result<Vec<String>, String> {
    let gimbal = desktop_exec(
        root,
        Path::new("/usr/share/wayland-sessions/gimbal.desktop"),
    )?;
    let args = split_exec(&gimbal)?;
    if args != ["/usr/bin/gimbal-session", "start"] {
        return Err(format!(
            "gimbal.desktop Exec is {args:?}, expected [\"/usr/bin/gimbal-session\", \"start\"]"
        ));
    }
    if resolve_executable(root, &args[0]).is_none() {
        return Err(format!(
            "gimbal.desktop names {} but it is not executable",
            args[0]
        ));
    }

    let mango_path = Path::new("/usr/share/wayland-sessions/mango.desktop");
    let mango = desktop_exec(root, mango_path)?;
    let mango_args = split_exec(&mango)?;
    let first = mango_args
        .first()
        .ok_or("mango.desktop has an empty Exec")?;
    let resolved = resolve_executable(root, first).ok_or_else(|| {
        format!("mango.desktop Exec `{first}` does not resolve to an executable on PATH")
    })?;
    if resolved.file_name().and_then(|name| name.to_str()) != Some("mango") {
        return Err(format!(
            "mango.desktop resolves to {}, not mango",
            resolved.display()
        ));
    }

    Ok(vec![
        format!("gimbal.desktop: Exec={gimbal}"),
        format!("mango.desktop: Exec={mango} -> {}", resolved.display()),
    ])
}

fn desktop_exec(root: &Path, path: &Path) -> Result<String, String> {
    let real = rooted(root, path);
    let text = std::fs::read_to_string(&real)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    desktop_entry_value(&text, "Exec")
        .ok_or_else(|| format!("{} has no [Desktop Entry] Exec key", path.display()))
}

pub fn desktop_entry_value(text: &str, wanted: &str) -> Option<String> {
    let mut in_desktop_entry = false;
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == wanted
        {
            found = Some(value.trim().to_string());
        }
    }
    found
}

/// Desktop-entry `Exec` quoting. Field codes are rejected, as are empty
/// arguments and an unterminated quote.
pub fn split_exec(value: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut chars = value.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            '"' => {
                in_arg = true;
                loop {
                    match chars.next() {
                        None => return Err("unterminated double quote in Exec".into()),
                        Some('"') => break,
                        Some('\\') => {
                            let escaped = chars
                                .next()
                                .ok_or("Exec ends in a backslash inside a quote")?;
                            match escaped {
                                '"' | '`' | '$' | '\\' => current.push(escaped),
                                other => {
                                    return Err(format!("unsupported escape `\\{other}` in Exec"));
                                }
                            }
                        }
                        Some('%') => push_percent(&mut chars, &mut current)?,
                        Some(other) => current.push(other),
                    }
                }
            }
            '\\' => {
                let escaped = chars.next().ok_or("Exec ends in a backslash")?;
                current.push(escaped);
                in_arg = true;
            }
            '%' => push_percent(&mut chars, &mut current)?,
            other => {
                current.push(other);
                in_arg = true;
            }
        }
    }
    if in_arg {
        args.push(current);
    }
    if args.is_empty() {
        return Err("Exec is empty".into());
    }
    if args.iter().any(|arg| arg.is_empty()) {
        return Err("Exec has an empty argument".into());
    }
    Ok(args)
}

fn push_percent(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    current: &mut String,
) -> Result<(), String> {
    match chars.next() {
        Some('%') => {
            current.push('%');
            Ok(())
        }
        Some(code) if code.is_ascii_alphabetic() => {
            Err(format!("Exec field code `%{code}` is not allowed"))
        }
        Some(other) => Err(format!("invalid `%{other}` in Exec")),
        None => Err("Exec ends in `%`".into()),
    }
}

// ---------------------------------------------------------------------------
// PAM

fn check_pam(root: &Path) -> Result<(Vec<String>, PathBuf), String> {
    let mut stack = Vec::new();
    let found =
        pam_walk(root, "greetd", &mut stack)?.ok_or("no PAM session line loads pam_systemd.so")?;
    Ok(found)
}

fn pam_walk(
    root: &Path,
    name: &str,
    stack: &mut Vec<String>,
) -> Result<Option<(Vec<String>, PathBuf)>, String> {
    if stack.len() >= 8 {
        return Err(format!(
            "PAM include chain is deeper than 8 at {name}: {}",
            stack.join(" -> ")
        ));
    }
    if stack.iter().any(|entry| entry == name) {
        return Err(format!(
            "PAM include loop: {} -> {name}",
            stack.join(" -> ")
        ));
    }
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(format!("PAM include `{name}` is not a plain name"));
    }

    let path = root.join("etc/pam.d").join(name);
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("cannot read /etc/pam.d/{name}: {err}"))?;
    stack.push(name.to_string());

    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let Some(first) = fields.first() else {
            continue;
        };
        if *first == "@include" {
            let target = fields.get(1).ok_or_else(|| {
                format!("/etc/pam.d/{name}:{}: @include without a file", index + 1)
            })?;
            if fields.len() != 2 {
                return Err(format!(
                    "/etc/pam.d/{name}:{}: @include takes one name",
                    index + 1
                ));
            }
            if let Some(found) = pam_walk(root, target, stack)? {
                return Ok(Some(found));
            }
            continue;
        }
        // A leading `-` on the type means "skip if the module is missing".
        let kind = first.strip_prefix('-').unwrap_or(first);
        if kind == "session" && matches!(fields.get(1), Some(&"include") | Some(&"substack")) {
            let keyword = fields[1];
            let target = fields.get(2).ok_or_else(|| {
                format!("/etc/pam.d/{name}:{}: {keyword} without a file", index + 1)
            })?;
            if fields.len() != 3 {
                return Err(format!(
                    "/etc/pam.d/{name}:{}: {keyword} takes one name",
                    index + 1
                ));
            }
            if let Some(found) = pam_walk(root, target, stack)? {
                return Ok(Some(found));
            }
            continue;
        }
        if kind != "session" {
            continue;
        }
        if let Some(module) = fields
            .iter()
            .find(|field| field.ends_with("pam_systemd.so"))
        {
            let path = pam_module_path(root, module).ok_or_else(|| {
                format!(
                    "/etc/pam.d/{name}:{}: pam_systemd.so is not installed",
                    index + 1
                )
            })?;
            return Ok(Some((stack.clone(), path)));
        }
    }

    stack.pop();
    Ok(None)
}

fn pam_module_path(root: &Path, module: &str) -> Option<PathBuf> {
    if module.contains('/') {
        let path = rooted(root, Path::new(module));
        return path.is_file().then_some(path);
    }
    for dir in [
        "usr/lib/x86_64-linux-gnu/security",
        "lib/x86_64-linux-gnu/security",
        "usr/lib/security",
        "lib/security",
        "lib64/security",
    ] {
        let path = root.join(dir).join(module);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temporary(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gimbal-s3-greetd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path.strip_prefix('/').unwrap_or(path));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
    }

    fn executable(root: &Path, path: &str) {
        let path = root.join(path.strip_prefix('/').unwrap_or(path));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn exec_splitting_follows_the_desktop_rules() {
        assert_eq!(split_exec("mango").unwrap(), vec!["mango"]);
        assert_eq!(
            split_exec("/usr/bin/gimbal-session start").unwrap(),
            vec!["/usr/bin/gimbal-session", "start"]
        );
        assert_eq!(
            split_exec("prog \"a b\" c").unwrap(),
            vec!["prog", "a b", "c"]
        );
        assert_eq!(
            split_exec("prog \"a \\\"b\\\"\" c").unwrap(),
            vec!["prog", "a \"b\"", "c"]
        );
        assert_eq!(split_exec("prog a\\ b").unwrap(), vec!["prog", "a b"]);
        assert_eq!(split_exec("prog %%f").unwrap(), vec!["prog", "%f"]);
    }

    #[test]
    fn exec_field_codes_are_rejected() {
        for value in ["prog %f", "prog %U", "\"prog\" %i", "prog %"] {
            assert!(split_exec(value).is_err(), "{value}");
        }
    }

    #[test]
    fn exec_rejects_empty_arguments_and_unterminated_quotes() {
        assert!(split_exec("").is_err());
        assert!(split_exec("prog \"\"").is_err());
        assert!(split_exec("prog \"unterminated").is_err());
    }

    #[test]
    fn desktop_entry_value_reads_only_the_desktop_entry_section() {
        let text = "[Other]\nExec=wrong\n[Desktop Entry]\nName=Mango\nExec=mango\n";
        assert_eq!(desktop_entry_value(text, "Exec").as_deref(), Some("mango"));
    }

    #[test]
    fn the_shipped_session_entry_has_the_expected_exec() {
        let text = include_str!("../data/wayland-sessions/gimbal.desktop");
        let exec = desktop_entry_value(text, "Exec").unwrap();
        assert_eq!(
            split_exec(&exec).unwrap(),
            vec!["/usr/bin/gimbal-session", "start"]
        );
        assert_eq!(desktop_entry_value(text, "Name").as_deref(), Some("Gimbal"));
    }

    #[test]
    fn a_complete_greetd_config_passes() {
        let root = temporary("config-ok");
        write(
            &root,
            "/etc/greetd/noctalia-greeter.toml",
            "[terminal]\nvt = 7\n[default_session]\ncommand = \"/usr/bin/greeter\"\nuser = \"_greetd\"\n",
        );
        write(
            &root,
            "/etc/passwd",
            "root:x:0:0:root:/root:/bin/bash\n_greetd:x:1:1::/:/usr/sbin/nologin\n",
        );
        executable(&root, "/usr/bin/greeter");
        check_greetd_config(&root, Path::new("/etc/greetd/noctalia-greeter.toml")).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bad_greetd_configs_are_caught() {
        let root = temporary("config-bad");
        write(&root, "/etc/passwd", "root:x:0:0:root:/root:/bin/bash\n");
        executable(&root, "/usr/bin/greeter");
        for (name, text) in [
            (
                "no vt",
                "[default_session]\ncommand = \"/usr/bin/greeter\"\nuser = \"root\"\n",
            ),
            (
                "no command",
                "[terminal]\nvt = 7\n[default_session]\nuser = \"root\"\n",
            ),
            (
                "no user",
                "[terminal]\nvt = 7\n[default_session]\ncommand = \"/usr/bin/greeter\"\n",
            ),
            (
                "missing executable",
                "[terminal]\nvt = 7\n[default_session]\ncommand = \"/usr/bin/absent\"\nuser = \"root\"\n",
            ),
            (
                "missing user",
                "[terminal]\nvt = 7\n[default_session]\ncommand = \"/usr/bin/greeter\"\nuser = \"nobody\"\n",
            ),
            (
                "bad vt",
                "[terminal]\nvt = 0\n[default_session]\ncommand = \"/usr/bin/greeter\"\nuser = \"root\"\n",
            ),
        ] {
            write(&root, "/etc/greetd/test.toml", text);
            assert!(
                check_greetd_config(&root, Path::new("/etc/greetd/test.toml")).is_err(),
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn pam_root(name: &str) -> PathBuf {
        let root = temporary(name);
        write(&root, "/etc/pam.d/greetd", "@include login\n");
        write(&root, "/etc/pam.d/login", "@include common-session\n");
        write(
            &root,
            "/etc/pam.d/common-session",
            "session optional pam_systemd.so\n",
        );
        write(
            &root,
            "/usr/lib/x86_64-linux-gnu/security/pam_systemd.so",
            "",
        );
        root
    }

    #[test]
    fn the_pam_chain_is_followed_and_reported() {
        let root = pam_root("pam-ok");
        let (chain, module) = check_pam(&root).unwrap();
        assert_eq!(chain, vec!["greetd", "login", "common-session"]);
        assert!(module.ends_with("pam_systemd.so"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn linux_pam_include_and_substack_are_followed() {
        let root = temporary("pam-linux-include");
        write(&root, "/etc/pam.d/greetd", "session include login\n");
        write(
            &root,
            "/etc/pam.d/login",
            "session substack common-session\n",
        );
        write(
            &root,
            "/etc/pam.d/common-session",
            "session optional pam_systemd.so\n",
        );
        write(
            &root,
            "/usr/lib/x86_64-linux-gnu/security/pam_systemd.so",
            "",
        );
        let (chain, module) = check_pam(&root).unwrap();
        assert_eq!(chain, vec!["greetd", "login", "common-session"]);
        assert!(module.ends_with("pam_systemd.so"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_leading_dash_on_the_session_type_is_accepted() {
        let root = temporary("pam-dash");
        write(
            &root,
            "/etc/pam.d/greetd",
            "-session optional pam_systemd.so\n",
        );
        write(
            &root,
            "/usr/lib/x86_64-linux-gnu/security/pam_systemd.so",
            "",
        );
        let (chain, module) = check_pam(&root).unwrap();
        assert_eq!(chain, vec!["greetd"]);
        assert!(module.ends_with("pam_systemd.so"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pam_loop_is_an_error() {
        let root = temporary("pam-loop");
        write(&root, "/etc/pam.d/greetd", "@include login\n");
        write(&root, "/etc/pam.d/login", "@include greetd\n");
        let err = check_pam(&root).unwrap_err();
        assert!(err.contains("loop"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pam_chain_deeper_than_eight_is_an_error() {
        let root = temporary("pam-depth");
        for index in 0..10 {
            write(
                &root,
                &format!("/etc/pam.d/level{index}"),
                &format!("@include level{}\n", index + 1),
            );
        }
        assert!(check_pam(&root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_include_outside_etc_pam_d_is_rejected() {
        let root = temporary("pam-outside");
        write(&root, "/etc/pam.d/greetd", "@include ../passwd\n");
        assert!(check_pam(&root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_stack_without_pam_systemd_is_an_error() {
        let root = temporary("pam-missing");
        write(&root, "/etc/pam.d/greetd", "session optional pam_unix.so\n");
        assert!(check_pam(&root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn show_output_yields_the_config_argument() {
        let text =
            "{ path=greetd ; argv[]=greetd --config /etc/greetd/x.toml ; ignore_errors=no ; }";
        let argv = argv_from_show(text).unwrap();
        assert_eq!(argv, vec!["greetd", "--config", "/etc/greetd/x.toml"]);
        assert_eq!(
            config_from_argv(&argv).as_deref(),
            Some("/etc/greetd/x.toml")
        );
    }

    #[test]
    fn unit_file_dropin_supplies_the_config_when_systemd_is_masked() {
        let root = temporary("unit-file");
        write(
            &root,
            "/usr/lib/systemd/system/greetd.service",
            "[Service]\nExecStart=greetd\n",
        );
        write(
            &root,
            "/usr/lib/systemd/system/greetd.service.d/noctalia.conf",
            "[Service]\nExecStart=\nExecStart=greetd --config /etc/greetd/x.toml\n",
        );
        assert_eq!(
            unit_file_exec_start_config(&root).unwrap().as_deref(),
            Some("/etc/greetd/x.toml")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
