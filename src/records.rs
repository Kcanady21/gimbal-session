//! Root-written canary run records.
//!
//! This module is shared by `check-update` (`crate::gate`) and the small
//! root-only apt backstop (`src/bin/apt-gate.rs`). It only reads files; it
//! never writes. A record counts only when every directory and file on the
//! path is owned by the expected uid and is not group- or world-writable, and
//! files are opened `O_NOFOLLOW`.
//!
//! `run-gate` records are deliberately never evidence that a version was
//! tested: that mode proves the apt hook with local test packages, not the
//! contract tests.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{Mode, OFlags};

pub const RUNS_DIR: &str = "/var/lib/gimbal-session/runs";
pub const MAX_RECORD_SIZE: u64 = 8 * 1024 * 1024;

/// One `name<TAB>arch<TAB>version` line from `packages.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageVersion {
    pub name: String,
    pub arch: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordInfo {
    pub id: String,
    pub mode: String,
    pub result: String,
    pub failed: Vec<String>,
    pub packages: Vec<PackageVersion>,
    pub mango: Option<String>,
}

impl RecordInfo {
    pub fn covers(&self, name: &str, arch: &str, version: &str) -> bool {
        self.packages.iter().any(|package| {
            package.name == name && package.arch == arch && package.version == version
        })
    }

    /// The version-2 hook protocol has no architecture field. Use this only
    /// when the input did not carry one. (Used by the apt-gate binary.)
    #[allow(dead_code)]
    pub fn covers_any_arch(&self, name: &str, version: &str) -> bool {
        self.packages
            .iter()
            .any(|package| package.name == name && package.version == version)
    }

    /// A record that may make a version "tested". `run-gate` only proves the
    /// hook; it is never a contract-test pass.
    pub fn is_evidence(&self) -> bool {
        self.result == "passed" && self.mode != "run-gate"
    }
}

#[derive(Debug, Default, Clone)]
pub struct Records {
    pub passing: Vec<RecordInfo>,
}

/// Load every trusted passing record except `run-gate`. A directory-level
/// error is reported and treated as "no records" (check-update's caller has
/// already warned). The apt gate uses `load_records_checked` instead, where a
/// real read error must fail open.
pub fn load_records(runs_dir: &Path, owner: u32) -> Records {
    match load_records_checked(runs_dir, owner) {
        Ok(records) => records,
        Err(err) => {
            if runs_dir.exists() {
                eprintln!("gimbal-session: warning: ignoring run records: {err}");
            }
            Records::default()
        }
    }
}

/// Like `load_records`, but a directory-level read error is returned. A single
/// malformed record is still ignored with a warning, as in S3.
pub fn load_records_checked(runs_dir: &Path, owner: u32) -> Result<Records, String> {
    let mut passing = Vec::new();
    let ids = list_run_ids(runs_dir, owner)?;
    for id in ids {
        let dir = runs_dir.join(&id);
        // Read just the tiny metadata first: a failed record's package list
        // is not evidence and can be several megabytes.
        match load_record_meta(&dir, owner) {
            Ok((result, mode)) if result == "passed" && mode != "run-gate" => {}
            Ok(_) => continue,
            Err(err) => {
                eprintln!("gimbal-session: warning: ignoring run record {id}: {err}");
                continue;
            }
        }
        match load_record(&dir, owner) {
            Ok(record) if record.is_evidence() => passing.push(record),
            Ok(_) => {}
            Err(err) => {
                eprintln!("gimbal-session: warning: ignoring run record {id}: {err}")
            }
        }
    }
    Ok(Records { passing })
}

/// Run ids, oldest first. The directory and its parent must be root-owned and
/// not group- or world-writable, or the whole set is refused.
pub fn list_run_ids(runs_dir: &Path, owner: u32) -> Result<Vec<String>, String> {
    if !runs_dir.exists() {
        // No records yet is not an error: every version is simply untested.
        return Ok(Vec::new());
    }
    if let Some(parent) = runs_dir.parent()
        && parent.exists()
        && !trusted_path(parent, owner)
    {
        return Err(format!("{} is not trusted", parent.display()));
    }
    if !trusted_dir(runs_dir, owner) {
        return Err(format!("{} is not a trusted directory", runs_dir.display()));
    }
    let entries = std::fs::read_dir(runs_dir)
        .map_err(|err| format!("cannot list {}: {err}", runs_dir.display()))?;
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| format!("cannot list {}: {err}", runs_dir.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if trusted_dir(&entry.path(), owner) {
            ids.push(name.to_string());
        } else {
            eprintln!("gimbal-session: warning: ignoring untrusted run record {name}");
        }
    }
    ids.sort();
    Ok(ids)
}

fn load_record_meta(dir: &Path, owner: u32) -> Result<(String, String), String> {
    if !trusted_dir(dir, owner) {
        return Err("the directory is not root-owned or is writable".into());
    }
    let result = read_record_text(&dir.join("result"), owner, 4096)?;
    let result = result.trim().to_string();
    if result != "passed" && result != "failed" {
        return Err(format!("result is `{result}`, not passed or failed"));
    }
    let mode = read_record_text(&dir.join("mode"), owner, 4096)?;
    let mode = mode.trim().to_string();
    if !matches!(mode.as_str(), "run" | "run-apt" | "run-mango" | "run-gate") {
        return Err(format!("mode is `{mode}`, not a known canary mode"));
    }
    Ok((result, mode))
}

pub fn load_record(dir: &Path, owner: u32) -> Result<RecordInfo, String> {
    let (result, mode) = load_record_meta(dir, owner)?;
    let id = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("?")
        .to_string();
    let failed = match read_optional(&dir.join("failed-tests.txt"), owner)? {
        Some(text) => {
            let mut lines: Vec<String> = Vec::new();
            for line in text.lines().filter(|line| line.starts_with("FAIL ")) {
                if !lines.iter().any(|seen| seen == line) {
                    lines.push(line.to_string());
                }
            }
            lines
        }
        None => Vec::new(),
    };
    let packages = match read_optional(&dir.join("packages.txt"), owner)? {
        Some(text) => parse_packages(&text)?,
        None => Vec::new(),
    };
    let mango = match read_optional(&dir.join("mango.sha256"), owner)? {
        Some(text) => {
            let value = text.trim().to_string();
            if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("mango.sha256 is not 64 hex digits".into());
            }
            Some(value)
        }
        None => None,
    };
    Ok(RecordInfo {
        id,
        mode,
        result,
        failed,
        packages,
        mango,
    })
}

fn parse_packages(text: &str) -> Result<Vec<PackageVersion>, String> {
    let mut out = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() != 3 || fields.iter().any(|field| field.is_empty()) {
            return Err(format!(
                "packages.txt line {} is not `name<TAB>arch<TAB>version`",
                index + 1
            ));
        }
        out.push(PackageVersion {
            name: fields[0].to_string(),
            arch: fields[1].to_string(),
            version: fields[2].to_string(),
        });
    }
    Ok(out)
}

fn read_optional(path: &Path, owner: u32) -> Result<Option<String>, String> {
    if !path.exists() {
        return Ok(None);
    }
    read_record_text(path, owner, MAX_RECORD_SIZE).map(Some)
}

fn read_record_text(path: &Path, owner: u32, limit: u64) -> Result<String, String> {
    String::from_utf8(read_trusted(path, owner, limit)?)
        .map_err(|_| format!("{} is not UTF-8", path.display()))
}

pub fn read_trusted(path: &Path, owner: u32, limit: u64) -> Result<Vec<u8>, String> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|err| format!("cannot stat {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.uid() != owner {
        return Err(format!("{} is not owned by uid {owner}", path.display()));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!("{} is group- or world-writable", path.display()));
    }
    if meta.len() > limit {
        return Err(format!("{} is larger than {limit} bytes", path.display()));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{} grew past {limit} bytes", path.display()));
    }
    Ok(bytes)
}

pub fn trusted_path(path: &Path, owner: u32) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.uid() == owner && meta.mode() & 0o022 == 0,
        Err(_) => false,
    }
}

pub fn trusted_dir(path: &Path, owner: u32) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() && meta.uid() == owner && meta.mode() & 0o022 == 0,
        Err(_) => false,
    }
}

/// Read a root-owned manifest, refusing one that root could technically read
/// but the intended caller cannot (`chmod 000`). The apt gate's fail-open rule
/// is about a manifest that is missing, unreadable, or not a regular file.
#[allow(dead_code)] // used by the apt-gate binary
pub fn read_manifest_text(path: &Path, limit: u64) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|err| format!("cannot stat {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.mode() & 0o444 == 0 {
        return Err(format!("{} is not readable (mode 000)", path.display()));
    }
    if meta.len() > limit {
        return Err(format!("{} is larger than {limit} bytes", path.display()));
    }
    std::fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))
}
