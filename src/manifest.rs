//! The strict TOML subset used by `data/compat.toml` and greetd's config.
//!
//! There is deliberately no TOML crate. The accepted syntax is:
//!
//! - `#` comments (whole-line or after a value);
//! - `[section]` headers, including dotted names such as `[tested.systemd]`;
//! - `key = "string"`, `key = ["a", "b"]`, and `key = 7`;
//! - plain `\`, `\"`, `\n` and `\t` escapes inside strings.
//!
//! Anything outside that rejects the whole document. The parser never panics:
//! every malformed input is an error with a line number. Integers exist only
//! because greetd's `[terminal] vt` needs one; the manifest validates its own
//! keys as strings and string lists.

use std::collections::BTreeMap;

pub const DEFAULT_MANIFEST: &str = "/usr/share/gimbal-session/compat.toml";

pub const MAX_MANIFEST_SIZE: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Str(String),
    List(Vec<String>),
    Int(i64),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[String]> {
        match self {
            Value::List(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(value) => Some(*value),
            _ => None,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Document {
    sections: BTreeMap<String, BTreeMap<String, Value>>,
}

impl Document {
    pub fn get(&self, section: &str, key: &str) -> Option<&Value> {
        self.sections.get(section).and_then(|keys| keys.get(key))
    }

    pub fn sections(&self) -> impl Iterator<Item = (&String, &BTreeMap<String, Value>)> {
        self.sections.iter()
    }
}

pub fn parse(text: &str) -> Result<Document, String> {
    let mut document = Document::default();
    let mut current: Option<String> = None;

    for (index, raw) in text.lines().enumerate() {
        let line_no = index + 1;
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') {
            let name = parse_section(line, line_no)?;
            if document.sections.contains_key(&name) {
                return Err(format!("line {line_no}: duplicate section [{name}]"));
            }
            document.sections.insert(name.clone(), BTreeMap::new());
            current = Some(name);
            continue;
        }

        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("line {line_no}: expected `key = value`"))?;
        let key = key.trim();
        validate_key(key, line_no)?;
        let section = current
            .as_ref()
            .ok_or_else(|| format!("line {line_no}: key `{key}` is outside a section"))?;
        let value = parse_value(value.trim(), line_no)?;
        let keys = document
            .sections
            .get_mut(section)
            .ok_or_else(|| format!("line {line_no}: section `{section}` disappeared"))?;
        if keys.contains_key(key) {
            return Err(format!(
                "line {line_no}: duplicate key `{key}` in [{section}]"
            ));
        }
        keys.insert(key.to_string(), value);
    }

    Ok(document)
}

fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == '#' {
            return &line[..index];
        }
    }
    line
}

fn parse_section(line: &str, line_no: usize) -> Result<String, String> {
    if !line.ends_with(']') {
        return Err(format!("line {line_no}: section header has no closing `]`"));
    }
    let name = &line[1..line.len() - 1];
    if name.is_empty() {
        return Err(format!("line {line_no}: empty section name"));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '+'))
    {
        return Err(format!("line {line_no}: invalid character in section name"));
    }
    Ok(name.to_string())
}

fn validate_key(key: &str, line_no: usize) -> Result<(), String> {
    if key.is_empty() {
        return Err(format!("line {line_no}: empty key"));
    }
    if !key
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
    {
        return Err(format!("line {line_no}: invalid character in key `{key}`"));
    }
    Ok(())
}

fn parse_value(text: &str, line_no: usize) -> Result<Value, String> {
    if text.is_empty() {
        return Err(format!("line {line_no}: empty value"));
    }
    if text.starts_with('"') {
        let (value, rest) = parse_string(text, line_no)?;
        if !rest.trim().is_empty() {
            return Err(format!("line {line_no}: trailing text after the string"));
        }
        return Ok(Value::Str(value));
    }
    if text.starts_with('[') {
        return parse_list(text, line_no);
    }
    parse_int(text, line_no)
}

fn parse_string(input: &str, line_no: usize) -> Result<(String, &str), String> {
    let mut chars = input.char_indices();
    match chars.next() {
        Some((_, '"')) => {}
        _ => return Err(format!("line {line_no}: expected a quoted string")),
    }
    let mut out = String::new();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => return Ok((out, &input[index + 1..])),
            '\\' => {
                let (_, escaped) = chars
                    .next()
                    .ok_or_else(|| format!("line {line_no}: string ends in a backslash"))?;
                match escaped {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    other => {
                        return Err(format!(
                            "line {line_no}: unsupported string escape `\\{other}`"
                        ));
                    }
                }
            }
            ch => out.push(ch),
        }
    }
    Err(format!("line {line_no}: unterminated string"))
}

fn parse_list(text: &str, line_no: usize) -> Result<Value, String> {
    let mut rest = text[1..].trim_start();
    let mut items = Vec::new();
    if let Some(after) = rest.strip_prefix(']') {
        if !after.trim().is_empty() {
            return Err(format!("line {line_no}: trailing text after the list"));
        }
        return Ok(Value::List(items));
    }
    loop {
        if !rest.starts_with('"') {
            return Err(format!(
                "line {line_no}: lists may hold only quoted strings"
            ));
        }
        let (item, after) = parse_string(rest, line_no)?;
        items.push(item);
        rest = after.trim_start();
        if let Some(after) = rest.strip_prefix(',') {
            rest = after.trim_start();
            continue;
        }
        if let Some(after) = rest.strip_prefix(']') {
            rest = after;
            break;
        }
        return Err(format!("line {line_no}: expected `,` or `]` in the list"));
    }
    if !rest.trim().is_empty() {
        return Err(format!("line {line_no}: trailing text after the list"));
    }
    Ok(Value::List(items))
}

fn parse_int(text: &str, line_no: usize) -> Result<Value, String> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "line {line_no}: expected a quoted string, a string list or an integer"
        ));
    }
    let value = text
        .parse::<i64>()
        .map_err(|_| format!("line {line_no}: integer out of range"))?;
    Ok(Value::Int(value))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// Component name to package names.
    pub watch: BTreeMap<String, Vec<String>>,
    /// Package name to tested versions.
    pub tested: BTreeMap<String, Vec<String>>,
}

impl Manifest {
    /// `true` when `package` is on the watch list.
    pub fn is_watched(&self, package: &str) -> bool {
        self.watch
            .values()
            .any(|packages| packages.iter().any(|name| name == package))
    }

    /// The watched package names, in component then declaration order.
    #[cfg(test)]
    pub fn watched_packages(&self) -> Vec<&str> {
        let mut out = Vec::new();
        for packages in self.watch.values() {
            for package in packages {
                if !out.contains(&package.as_str()) {
                    out.push(package.as_str());
                }
            }
        }
        out
    }

    pub fn tested_version(&self, package: &str, version: &str) -> bool {
        self.tested
            .get(package)
            .is_some_and(|versions| versions.iter().any(|tested| tested == version))
    }
}

pub fn parse_manifest(text: &str) -> Result<Manifest, String> {
    let document = parse(text)?;
    let mut manifest = Manifest::default();
    let mut saw_watch = false;

    for (section, keys) in document.sections() {
        if section == "watch" {
            saw_watch = true;
            for (component, value) in keys {
                validate_component(component)?;
                let packages = value
                    .as_list()
                    .ok_or_else(|| format!("[watch] {component} must be a list of strings"))?;
                if packages.is_empty() {
                    return Err(format!("[watch] {component} is empty"));
                }
                for package in packages {
                    validate_package(package)?;
                    let entry = manifest.watch.entry(component.clone()).or_default();
                    if !entry.contains(package) {
                        entry.push(package.clone());
                    }
                }
            }
            continue;
        }

        if let Some(package) = section.strip_prefix("tested.") {
            validate_package(package)?;
            let mut versions = None;
            let mut run = None;
            let mut date = None;
            for (key, value) in keys {
                match key.as_str() {
                    "versions" => {
                        let list = value.as_list().ok_or_else(|| {
                            format!("[tested.{package}] versions must be a list of strings")
                        })?;
                        for version in list {
                            validate_version(version)
                                .map_err(|err| format!("[tested.{package}] versions: {err}"))?;
                        }
                        versions = Some(list.to_vec());
                    }
                    "run" => {
                        let text = value
                            .as_str()
                            .ok_or_else(|| format!("[tested.{package}] run must be a string"))?;
                        if text.is_empty() {
                            return Err(format!("[tested.{package}] run is empty"));
                        }
                        run = Some(text.to_string());
                    }
                    "date" => {
                        let text = value
                            .as_str()
                            .ok_or_else(|| format!("[tested.{package}] date must be a string"))?;
                        validate_date(text)?;
                        date = Some(text.to_string());
                    }
                    other => {
                        return Err(format!("[tested.{package}] has unknown key `{other}`"));
                    }
                }
            }
            let versions =
                versions.ok_or_else(|| format!("[tested.{package}] has no versions list"))?;
            run.ok_or_else(|| format!("[tested.{package}] has no run id"))?;
            date.ok_or_else(|| format!("[tested.{package}] has no date"))?;
            let entry = manifest.tested.entry(package.to_string()).or_default();
            for version in versions {
                if !entry.contains(&version) {
                    entry.push(version);
                }
            }
            continue;
        }

        return Err(format!("unknown section [{section}]"));
    }

    if !saw_watch {
        return Err("manifest has no [watch] section".into());
    }
    Ok(manifest)
}

fn validate_component(component: &str) -> Result<(), String> {
    if component.is_empty()
        || !component
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        return Err(format!("invalid component name `{component}`"));
    }
    Ok(())
}

fn validate_package(package: &str) -> Result<(), String> {
    let mut chars = package.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_lowercase() || ch.is_ascii_digit() => {}
        _ => return Err(format!("invalid package name `{package}`")),
    }
    if !chars
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '+' | '-' | '.'))
    {
        return Err(format!("invalid package name `{package}`"));
    }
    Ok(())
}

fn validate_version(version: &str) -> Result<(), String> {
    if version.is_empty() || version.chars().any(char::is_whitespace) {
        return Err(format!("invalid version `{version}`"));
    }
    Ok(())
}

fn validate_date(date: &str) -> Result<(), String> {
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..].iter().all(u8::is_ascii_digit)
    {
        return Err(format!("invalid date `{date}` (expected YYYY-MM-DD)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
# a comment
[watch]
systemd = ["systemd", "libsystemd0"]   # inline comment
pam = ["libpam-modules", "login"]

[tested.systemd]
versions = ["259.9-0ubuntu0.1", "1:2.3-4"]
run = "20261124T120000Z"
date = "2026-11-24"

[tested.libwlroots-0.20]
versions = []
run = "20261124T120000Z"
date = "2026-11-24"
"#;

    #[test]
    fn parses_the_manifest_subset() {
        let manifest = parse_manifest(SAMPLE).unwrap();
        assert!(manifest.is_watched("systemd"));
        assert!(manifest.is_watched("login"));
        assert!(!manifest.is_watched("chatgpt"));
        assert!(manifest.tested_version("systemd", "259.9-0ubuntu0.1"));
        assert!(!manifest.tested_version("systemd", "260"));
        assert!(!manifest.tested_version("libwlroots-0.20", "anything"));
        let mut watched = manifest.watched_packages();
        watched.sort();
        assert_eq!(
            watched,
            vec!["libpam-modules", "libsystemd0", "login", "systemd"]
        );
    }

    #[test]
    fn integers_are_accepted_for_greetd() {
        let doc =
            parse("[terminal]\nvt = 7\n[default_session]\ncommand = \"/bin/true\"\n").unwrap();
        assert_eq!(doc.get("terminal", "vt").and_then(Value::as_int), Some(7));
        assert_eq!(
            doc.get("default_session", "command")
                .and_then(Value::as_str),
            Some("/bin/true")
        );
    }

    #[test]
    fn comments_inside_strings_are_not_comments() {
        let doc = parse("[x]\nk = \"a#b\" # tail\n").unwrap();
        assert_eq!(doc.get("x", "k").and_then(Value::as_str), Some("a#b"));
    }

    #[test]
    fn escapes_are_limited_and_handled() {
        let doc = parse("[x]\nk = \"a\\\"b\\\\c\\nd\"\n").unwrap();
        assert_eq!(
            doc.get("x", "k").and_then(Value::as_str),
            Some("a\"b\\c\nd")
        );
        assert!(parse("[x]\nk = \"a\\qb\"\n").is_err());
    }

    #[test]
    fn malformed_documents_are_rejected() {
        for (name, text) in [
            ("no bracket", "[watch\nsystemd = [\"systemd\"]\n"),
            ("empty section", "[]\n"),
            ("unterminated string", "[x]\nk = \"abc\n"),
            ("bare value", "[x]\nk = abc\n"),
            ("key outside section", "k = \"v\"\n"),
            ("duplicate key", "[x]\nk = \"a\"\nk = \"b\"\n"),
            ("duplicate section", "[x]\nk = \"a\"\n[x]\nj = \"b\"\n"),
            ("trailing junk", "[x]\nk = \"a\" junk\n"),
            ("int in list", "[x]\nk = [1]\n"),
            ("trailing comma", "[x]\nk = [\"a\",]\n"),
            ("bad escape", "[x]\nk = \"\\q\"\n"),
            ("missing equals", "[x]\nk \"a\"\n"),
            ("bad key", "[x]\nk. = \"a\"\n"),
        ] {
            assert!(parse(text).is_err(), "{name} should be rejected");
        }
    }

    #[test]
    fn bad_manifests_are_rejected_as_a_whole() {
        for (name, text) in [
            (
                "no watch",
                "[tested.systemd]\nversions = []\nrun = \"r\"\ndate = \"2026-11-24\"\n",
            ),
            ("unknown section", "[other]\nk = \"v\"\n"),
            (
                "tested without run",
                "[watch]\na = [\"a\"]\n[tested.a]\nversions = []\ndate = \"2026-11-24\"\n",
            ),
            (
                "tested without date",
                "[watch]\na = [\"a\"]\n[tested.a]\nversions = []\nrun = \"r\"\n",
            ),
            (
                "bad date",
                "[watch]\na = [\"a\"]\n[tested.a]\nversions = []\nrun = \"r\"\ndate = \"24-11-2026\"\n",
            ),
            (
                "unknown tested key",
                "[watch]\na = [\"a\"]\n[tested.a]\nversions = []\nrun = \"r\"\ndate = \"2026-11-24\"\nextra = \"x\"\n",
            ),
            ("bad package", "[watch]\na = [\"UPPER\"]\n"),
            ("empty component", "[watch]\na = []\n"),
            ("wrong type", "[watch]\na = \"a\"\n"),
        ] {
            assert!(parse_manifest(text).is_err(), "{name} should be rejected");
        }
    }

    #[test]
    fn the_shipped_manifest_is_valid_and_starts_empty() {
        let manifest = parse_manifest(include_str!("../data/compat.toml")).unwrap();
        for package in [
            "systemd",
            "libsystemd0",
            "systemd-oomd",
            "libpam-systemd",
            "dbus",
            "dbus-user-session",
            "dbus-broker",
            "greetd",
            "noctalia-greeter",
            "libpam-modules",
            "login",
            "libpam-runtime",
            "libwlroots-0.20",
            "libwayland-server0",
            "libwayland-client0",
            "libinput10",
            "libxkbcommon0",
            "libdrm2",
            "libpixman-1-0",
        ] {
            assert!(manifest.is_watched(package), "{package}");
        }
        assert!(
            manifest.tested.is_empty(),
            "the tested list must start empty"
        );
    }

    #[test]
    fn every_prefix_of_a_valid_document_parses_or_errs_without_panicking() {
        for end in 0..=SAMPLE.len() {
            let result = parse(&SAMPLE[..end]);
            if let Err(err) = result {
                assert!(!err.is_empty());
            }
        }
    }
}
