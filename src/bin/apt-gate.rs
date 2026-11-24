//! The apt backstop hook: `/usr/libexec/gimbal-session/apt-gate`.
//!
//! This is the only S4 code that runs as root outside the canary. It reads
//! apt's version-3 `DPkg::Pre-Install-Pkgs` list on stdin, compares the new
//! version of each watched package with the tested list in
//! `/usr/share/gimbal-session/compat.toml` and the root-written run records,
//! and exits non-zero only when a watched package would move to an untested
//! version. It does no network I/O, never runs the canary, and never writes
//! anything except one journal line.
//!
//! It fails open on purpose (the opposite of `check-update`): a broken hook
//! must never block a security update. `GIMBAL_SESSION_GATE=off` bypasses it.

// This binary only needs part of each shared module. Keep the compiler quiet
// about the rest of the parser and the record reader; both are used by the
// main binary and are deliberately one implementation.
#[allow(dead_code)]
#[path = "../manifest.rs"]
mod manifest;
#[allow(dead_code)]
#[path = "../records.rs"]
mod records;

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, ExitCode};

const MAIN_BIN: &str = "/usr/bin/gimbal-session";
const MANIFEST: &str = "/usr/share/gimbal-session/compat.toml";
const DPKG: &str = "/usr/bin/dpkg";
const LOG_TAG: &str = "gimbal-session-gate";
const MAX_MANIFEST_SIZE: u64 = 1024 * 1024;
const MAX_STDIN_SIZE: u64 = 8 * 1024 * 1024;

struct Change {
    name: String,
    old: Option<String>,
    new: Option<String>,
    arch: Option<String>,
    action: String,
}

fn main() -> ExitCode {
    if !main_binary_installed() {
        return fail_open("gimbal-session is not installed");
    }
    let input = match read_stdin() {
        Ok(input) => input,
        Err(err) => return fail_open(&err),
    };

    let changes = match parse_changes(&input) {
        Ok(Some(changes)) => changes,
        // Version 1 is a bare list of .deb paths. There is no version to
        // compare, so allowing it is the only fail-open answer.
        Ok(None) => return fail_open("apt sent version-1 hook input, which has no versions"),
        Err(err) => return fail_open(&err),
    };

    if std::env::var("GIMBAL_SESSION_GATE").as_deref() == Ok("off") {
        notice(&format!(
            "GIMBAL_SESSION_GATE=off; allowing {} package action(s) without the gate",
            changes.len()
        ));
        return ExitCode::SUCCESS;
    }

    let native = match native_arch() {
        Ok(native) => native,
        Err(err) => return fail_open(&err),
    };
    let manifest = match load_manifest() {
        Ok(manifest) => manifest,
        Err(err) => return fail_open(&err),
    };
    let records = match records::load_records_checked(std::path::Path::new(records::RUNS_DIR), 0) {
        Ok(records) => records,
        Err(err) => return fail_open(&format!("cannot read the run records: {err}")),
    };

    let untested = find_untested(&manifest, &records, &changes, &native);
    if untested.is_empty() {
        return ExitCode::SUCCESS;
    }

    let mut message = String::from("refusing untested watched package(s):");
    for line in &untested {
        message.push_str("\n  ");
        message.push_str(line);
    }
    message.push_str(
        "\nRun `gimbal` (or `gimbal-session check-update --apt`) to test the new version first.",
    );
    refuse(&message);
    ExitCode::from(1)
}

/// Return one human line per watched package moving to an untested version.
/// Reinstalls, removals, non-watched packages and foreign-architecture copies
/// never appear.
fn find_untested(
    manifest: &manifest::Manifest,
    records: &records::Records,
    changes: &[Change],
    native: &str,
) -> Vec<String> {
    let mut untested: Vec<String> = Vec::new();
    for change in changes {
        if change.action == "**REMOVE**" {
            continue;
        }
        let Some(new) = change.new.as_deref() else {
            continue;
        };
        if new == "-" || change.old.as_deref() == Some(new) {
            continue;
        }
        if !is_gated_arch(change.arch.as_deref(), native) {
            continue;
        }
        if !manifest.is_watched(&change.name) || manifest.tested_version(&change.name, new) {
            continue;
        }
        let covered = match change.arch.as_deref() {
            Some(arch) => records
                .passing
                .iter()
                .any(|record| record.covers(&change.name, arch, new)),
            None => records
                .passing
                .iter()
                .any(|record| record.covers_any_arch(&change.name, new)),
        };
        if covered {
            continue;
        }
        let line = format!(
            "{} {} -> {}",
            change.name,
            change.old.as_deref().unwrap_or("-"),
            new
        );
        if !untested.contains(&line) {
            untested.push(line);
        }
    }
    untested
}

/// A watched package is gated only on the native architecture or on `all`.
/// A foreign-architecture copy never touches the login path, so it is not
/// something the canary should test. Version-2 hook input has no architecture
/// field; treat it as the native one.
fn is_gated_arch(arch: Option<&str>, native: &str) -> bool {
    match arch {
        Some(arch) => arch == native || arch == "all",
        None => true,
    }
}

fn native_arch() -> Result<String, String> {
    let output = Command::new(DPKG)
        .arg("--print-architecture")
        .output()
        .map_err(|err| format!("cannot run {DPKG} --print-architecture: {err}"))?;
    if !output.status.success() {
        return Err(format!("{DPKG} --print-architecture failed"));
    }
    let arch = String::from_utf8(output.stdout)
        .map_err(|_| format!("{DPKG} --print-architecture output is not UTF-8"))?;
    let arch = arch.trim();
    if arch.is_empty() {
        return Err(format!("{DPKG} --print-architecture printed nothing"));
    }
    Ok(arch.to_string())
}

fn main_binary_installed() -> bool {
    std::fs::metadata(MAIN_BIN)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn read_stdin() -> Result<String, String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_STDIN_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read stdin: {err}"))?;
    if bytes.len() as u64 > MAX_STDIN_SIZE {
        return Err(format!("stdin is larger than {MAX_STDIN_SIZE} bytes"));
    }
    String::from_utf8(bytes).map_err(|_| "stdin is not UTF-8".to_string())
}

fn load_manifest() -> Result<manifest::Manifest, String> {
    let text = records::read_manifest_text(std::path::Path::new(MANIFEST), MAX_MANIFEST_SIZE)
        .map_err(|err| format!("the manifest is unavailable: {err}"))?;
    manifest::parse_manifest(&text)
        .map_err(|err| format!("the manifest {MANIFEST} is invalid: {err}"))
}

/// `Ok(None)` means version-1 input. `Ok(Some(_))` is a version-2 or -3 list.
fn parse_changes(input: &str) -> Result<Option<Vec<Change>>, String> {
    let mut lines = input.lines();
    let first = lines.next().unwrap_or("").trim_end();
    let Some(protocol) = first
        .strip_prefix("VERSION ")
        .and_then(|value| value.trim().parse::<u32>().ok())
    else {
        return Ok(None);
    };
    if !(2..=3).contains(&protocol) {
        return Err(format!("unsupported hook protocol version {protocol}"));
    }
    // The version-2/3 configuration section ends with a blank line.
    let mut saw_blank = false;
    for line in lines.by_ref() {
        if line.trim().is_empty() {
            saw_blank = true;
            break;
        }
    }
    if !saw_blank {
        return Err("the hook input has no blank line after the configuration section".into());
    }

    let mut changes = Vec::new();
    for line in lines {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        match parse_action_line(line, protocol) {
            Ok(change) => changes.push(change),
            Err(err) => return Err(err),
        }
    }
    Ok(Some(changes))
}

/// Version 3: `name old oldarch oldmultiarch dir new newarch newmultiarch
/// action`. Version 2 drops the three fields after each version.
fn parse_action_line(line: &str, protocol: u32) -> Result<Change, String> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 4 {
        return Err(format!("cannot parse a package action line: `{line}`"));
    }
    let Some(direction) = fields
        .iter()
        .position(|field| matches!(*field, "<" | ">" | "="))
    else {
        return Err(format!("package action line has no direction: `{line}`"));
    };
    let old_index = if protocol >= 3 {
        direction.checked_sub(3)
    } else {
        direction.checked_sub(1)
    };
    let Some(old_index) = old_index else {
        return Err(format!("package action line has no old version: `{line}`"));
    };
    if old_index == 0 || direction + 1 >= fields.len() {
        return Err(format!(
            "package action line has no version around the direction: `{line}`"
        ));
    }
    let name = fields[0].to_string();
    let old = version(fields[old_index]);
    let new = version(fields[direction + 1]);
    let arch = if protocol >= 3 {
        fields.get(direction + 2).map(|field| (*field).to_string())
    } else {
        None
    };
    let action = fields.last().copied().unwrap_or("").to_string();
    Ok(Change {
        name,
        old,
        new,
        arch,
        action,
    })
}

fn version(field: &str) -> Option<String> {
    if field == "-" {
        None
    } else {
        Some(field.to_string())
    }
}

fn refuse(message: &str) {
    let line = format!("{LOG_TAG}: {message}");
    eprintln!("{line}");
    log(&line);
}

fn notice(message: &str) {
    let line = format!("{LOG_TAG}: {message}");
    eprintln!("{line}");
    log(&line);
}

fn fail_open(reason: &str) -> ExitCode {
    let line = format!("{LOG_TAG}: WARNING: {reason}; allowing apt to continue (fail open)");
    eprintln!("{line}");
    log(&line);
    ExitCode::SUCCESS
}

/// Journal logging with `logger`, called with an argv (never a shell). If
/// `logger` is missing or fails, the stderr line above is the record.
fn log(line: &str) {
    let _ = Command::new("/usr/bin/logger")
        .args(["-t", LOG_TAG, "--", line])
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    const V3: &str = "\
VERSION 3
APT::Architecture=amd64

systemd 259.9-0ubuntu0.1 amd64 same < 260.1-1ubuntu1 amd64 same /var/cache/apt/archives/systemd_260.1_amd64.deb
systemd 259.9-0ubuntu0.1 amd64 same < 260.1-1ubuntu1 amd64 same **CONFIGURE**
chatgpt 26.1117.41037 amd64 same < 26.1120.41243 amd64 same /var/cache/apt/archives/chatgpt_26.1120_amd64.deb
oldpkg 1 amd64 same > - - none **REMOVE**
";

    #[test]
    fn parses_version_three_lines() {
        let changes = parse_changes(V3).unwrap().unwrap();
        assert_eq!(changes.len(), 4);
        assert_eq!(changes[0].name, "systemd");
        assert_eq!(changes[0].old.as_deref(), Some("259.9-0ubuntu0.1"));
        assert_eq!(changes[0].new.as_deref(), Some("260.1-1ubuntu1"));
        assert_eq!(changes[0].arch.as_deref(), Some("amd64"));
        assert_eq!(changes[3].action, "**REMOVE**");
    }

    #[test]
    fn version_one_input_is_not_parsed() {
        assert!(
            parse_changes("/var/cache/apt/archives/foo.deb\n")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_line_without_a_direction_is_an_error() {
        assert!(parse_action_line("systemd 259 amd64 same 260 amd64 same file.deb", 3).is_err());
    }

    fn test_manifest() -> manifest::Manifest {
        manifest::parse_manifest(
            r#"
[watch]
core = ["systemd", "libfoo"]
[tested.systemd]
versions = ["260.1-1ubuntu1"]
run = "20261124T000000Z"
date = "2026-11-24"
"#,
        )
        .unwrap()
    }

    fn change(name: &str, old: &str, new: &str, arch: &str) -> Change {
        Change {
            name: name.into(),
            old: version(old),
            new: version(new),
            arch: Some(arch.into()),
            action: "/var/cache/apt/archives/x.deb".into(),
        }
    }

    fn passing(packages: &[(&str, &str, &str)]) -> records::Records {
        records::Records {
            passing: vec![records::RecordInfo {
                id: "r".into(),
                mode: "run-apt".into(),
                result: "passed".into(),
                failed: vec![],
                packages: packages
                    .iter()
                    .map(|(name, arch, version)| records::PackageVersion {
                        name: (*name).into(),
                        arch: (*arch).into(),
                        version: (*version).into(),
                    })
                    .collect(),
                mango: None,
            }],
        }
    }

    #[test]
    fn an_untested_watched_version_is_refused() {
        let found = find_untested(
            &test_manifest(),
            &records::Records::default(),
            &[change("systemd", "259", "261", "amd64")],
            "amd64",
        );
        assert_eq!(found, vec!["systemd 259 -> 261"]);
    }

    #[test]
    fn tested_manifest_and_passing_record_versions_are_allowed() {
        let manifest = test_manifest();
        let records = passing(&[("libfoo", "amd64", "2")]);
        let found = find_untested(
            &manifest,
            &records,
            &[
                change("systemd", "259", "260.1-1ubuntu1", "amd64"),
                change("libfoo", "1", "2", "amd64"),
            ],
            "amd64",
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn nonwatched_reinstalls_and_removals_are_allowed() {
        let mut removal = change("systemd", "259", "-", "amd64");
        removal.action = "**REMOVE**".into();
        let found = find_untested(
            &test_manifest(),
            &records::Records::default(),
            &[
                change("chatgpt", "1", "2", "amd64"),
                change("systemd", "259", "259", "amd64"),
                removal,
            ],
            "amd64",
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_passing_record_for_another_architecture_does_not_cover_this_one() {
        let found = find_untested(
            &test_manifest(),
            &passing(&[("libfoo", "i386", "2")]),
            &[change("libfoo", "1", "2", "amd64")],
            "amd64",
        );
        assert_eq!(found, vec!["libfoo 1 -> 2"]);
    }

    #[test]
    fn a_foreign_arch_watched_version_is_not_gated() {
        let found = find_untested(
            &test_manifest(),
            &records::Records::default(),
            &[change("libfoo", "1", "2", "i386")],
            "amd64",
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn version_two_input_without_an_arch_is_treated_as_native() {
        let mut version_two = change("systemd", "259", "261", "amd64");
        version_two.arch = None;
        let found = find_untested(
            &test_manifest(),
            &records::Records::default(),
            &[version_two],
            "amd64",
        );
        assert_eq!(found, vec!["systemd 259 -> 261"]);
    }

    #[test]
    fn native_and_all_first_installs_are_still_refused() {
        let found = find_untested(
            &test_manifest(),
            &records::Records::default(),
            &[
                change("libfoo", "-", "2", "amd64"),
                change("systemd", "-", "3", "all"),
            ],
            "amd64",
        );
        assert_eq!(found, vec!["libfoo - -> 2", "systemd - -> 3"]);
    }
}
