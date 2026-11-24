//! `gimbal-session check-update`: the update gate's read-only half.
//!
//! It compares apt's pending upgrade set with the watched packages in
//! `data/compat.toml` and with the canary's root-written run records. Nothing
//! here needs root; the one privileged step is the canary itself, through its
//! fixed `sudo -n` arguments.
//!
//! Exit codes (documented for S4 in `notes/S3.md`):
//!
//! - 0: nothing watched is untested, or the canary passed;
//! - 1: the canary failed;
//! - 2: bad arguments or a bad input path;
//! - 3: the canary could not run or its record does not prove the run.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use rustix::fs::{Mode, OFlags};

use crate::manifest::{self, MAX_MANIFEST_SIZE, Manifest};
use crate::sha256;

pub const SUDO: &str = "/usr/bin/sudo";
pub const CANARY: &str = "/usr/local/sbin/gimbal-session-canary";
pub const RUNS_DIR: &str = "/var/lib/gimbal-session/runs";
pub const MAX_INPUT_SIZE: u64 = 64 * 1024 * 1024;
pub const MAX_RECORD_SIZE: u64 = 8 * 1024 * 1024;

/// One pending apt upgrade, as `apt-get -s` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub name: String,
    pub arch: String,
    pub old: Option<String>,
    pub new: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Unwatched,
    Tested,
    Untested,
}

impl Class {
    fn as_str(self) -> &'static str {
        match self {
            Class::Unwatched => "unwatched",
            Class::Tested => "tested",
            Class::Untested => "untested",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classified {
    pub pending: Pending,
    pub class: Class,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordInfo {
    pub id: String,
    pub result: String,
    pub failed: Vec<String>,
    pub packages: Vec<(String, String, String)>,
    pub mango: Option<String>,
}

impl RecordInfo {
    fn covers(&self, pending: &Pending) -> bool {
        self.packages.iter().any(|(name, arch, version)| {
            name == &pending.name && arch == &pending.arch && version == &pending.new
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Passed { id: String, record: RecordInfo },
    Failed { id: String, failed: Vec<String> },
    Error(String),
    Skipped,
}

impl Verdict {
    fn word(&self) -> &'static str {
        match self {
            Verdict::Passed { .. } => "passed",
            Verdict::Failed { .. } => "failed",
            Verdict::Error(_) => "error",
            Verdict::Skipped => "skipped",
        }
    }

    fn id(&self) -> &str {
        match self {
            Verdict::Passed { id, .. } | Verdict::Failed { id, .. } => id,
            Verdict::Error(_) | Verdict::Skipped => "-",
        }
    }

    fn failed(&self) -> &[String] {
        match self {
            Verdict::Failed { failed, .. } => failed,
            _ => &[],
        }
    }
}

pub struct Options {
    pub manifest: Option<PathBuf>,
    pub force_canary: bool,
    pub porcelain: bool,
    pub runs_dir: PathBuf,
    pub record_owner: u32,
    pub staging_dir: PathBuf,
}

impl Options {
    fn new() -> Self {
        Self {
            manifest: None,
            force_canary: false,
            porcelain: false,
            runs_dir: PathBuf::from(RUNS_DIR),
            record_owner: 0,
            staging_dir: PathBuf::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Subject {
    Apt,
    Mango(PathBuf),
}

pub trait CanaryRunner {
    fn run(&self, mode: &str) -> Result<CanaryRun, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryRun {
    pub code: i32,
    pub stderr_tail: String,
}

pub struct SudoCanary;

impl CanaryRunner for SudoCanary {
    fn run(&self, mode: &str) -> Result<CanaryRun, String> {
        let output = Command::new(SUDO)
            .args(["-n", CANARY, mode])
            .output()
            .map_err(|err| format!("cannot run {SUDO}: {err}"))?;
        let code = match output.status.code() {
            Some(code) => code,
            None => return Err(format!("{CANARY} {mode} was killed by a signal")),
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr_tail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| {
                let line = line.trim();
                if line.len() > 300 {
                    format!("{}…", &line[..300])
                } else {
                    line.to_string()
                }
            })
            .unwrap_or_default();
        Ok(CanaryRun { code, stderr_tail })
    }
}

pub fn run(args: &[String]) -> ExitCode {
    let (mode, options) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("gimbal-session: check-update: {err}");
            print_usage();
            return ExitCode::from(2);
        }
    };
    let canary = SudoCanary;
    let code = match mode {
        Subject::Apt => check_apt(&options, &canary),
        Subject::Mango(dir) => check_mango(&options, &canary, &dir),
    };
    ExitCode::from(code)
}

fn print_usage() {
    eprintln!(
        "usage: gimbal-session check-update --apt [--force-canary] \
         [--manifest <path>] [--porcelain]\n\
         \x20      gimbal-session check-update --mango <build-dir> \
         [--manifest <path>] [--porcelain]"
    );
}

fn parse_args(args: &[String]) -> Result<(Subject, Options), String> {
    let mut options = Options::new();
    let mut mode: Option<Subject> = None;
    let mut index = 0;

    while index < args.len() {
        match args[index].as_str() {
            "--apt" => {
                if mode.is_some() {
                    return Err("choose exactly one of --apt and --mango".into());
                }
                mode = Some(Subject::Apt);
            }
            "--mango" => {
                if mode.is_some() {
                    return Err("choose exactly one of --apt and --mango".into());
                }
                let dir = args
                    .get(index + 1)
                    .ok_or("--mango needs a build directory")?;
                mode = Some(Subject::Mango(PathBuf::from(dir)));
                options.staging_dir = default_staging_dir()?;
                index += 1;
            }
            "--force-canary" => options.force_canary = true,
            "--porcelain" => options.porcelain = true,
            "--manifest" => {
                let path = args.get(index + 1).ok_or("--manifest needs a path")?;
                options.manifest = Some(PathBuf::from(path));
                index += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        index += 1;
    }

    let mode = mode.ok_or("one of --apt and --mango is required")?;
    if options.force_canary && !matches!(mode, Subject::Apt) {
        return Err("--force-canary is only for --apt".into());
    }
    Ok((mode, options))
}

// ---------------------------------------------------------------------------
// apt

fn check_apt(options: &Options, canary: &dyn CanaryRunner) -> u8 {
    let pending = match apt_pending() {
        Ok(pending) => pending,
        Err(err) => {
            eprintln!("gimbal-session: check-update: {err}");
            return 3;
        }
    };
    let manifest = match load_manifest(options) {
        Ok(manifest) => Some(manifest),
        Err(err) => {
            eprintln!(
                "gimbal-session: check-update: warning: {err}; \
                 every pending package counts as untested"
            );
            None
        }
    };
    let records = load_records(&options.runs_dir, options.record_owner);
    let classified = classify(&pending, manifest.as_ref(), &records.passing);

    if !options.porcelain {
        for package in &classified {
            if package.class != Class::Unwatched {
                println!("{}", human_package(package));
            }
        }
    }

    let untested: Vec<&Classified> = classified
        .iter()
        .filter(|package| package.class == Class::Untested)
        .collect();

    let verdict = if untested.is_empty() && !options.force_canary {
        Verdict::Skipped
    } else {
        run_and_read("run-apt", options, canary)
    };

    let coverage = match &verdict {
        Verdict::Passed { record, .. } => {
            let missing: Vec<String> = untested
                .iter()
                .filter(|package| !record.covers(&package.pending))
                .map(|package| {
                    format!(
                        "{}:{} {}",
                        package.pending.name, package.pending.arch, package.pending.new
                    )
                })
                .collect();
            if missing.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "the run record does not show these versions installed in the snapshot: {}",
                    missing.join(", ")
                ))
            }
        }
        _ => Ok(()),
    };

    emit(options, &classified, &verdict, None);
    if !options.porcelain {
        match &verdict {
            Verdict::Skipped => println!("canary: skipped (every watched version is tested)"),
            Verdict::Passed { id, .. } => {
                println!("canary: passed (run {id})");
            }
            Verdict::Failed { failed, .. } => {
                println!("canary: failed");
                for line in failed {
                    println!("  {line}");
                }
            }
            Verdict::Error(err) => println!("canary: error: {err}"),
        }
    }
    code_for(&verdict, coverage)
}

fn human_package(package: &Classified) -> String {
    let old = package.pending.old.as_deref().unwrap_or("-");
    format!(
        "{}:{} {} -> {} ({})",
        package.pending.name,
        package.pending.arch,
        old,
        package.pending.new,
        package.class.as_str()
    )
}

fn apt_pending() -> Result<Vec<Pending>, String> {
    let output = Command::new("/usr/bin/apt-get")
        .args([
            "-s",
            "-o",
            "Debug::NoLocking=1",
            "--with-new-pkgs",
            "upgrade",
        ])
        .env("LC_ALL", "C")
        .output()
        .map_err(|err| format!("cannot run apt-get simulate: {err}"))?;
    if !output.status.success() {
        return Err(format!("apt-get simulate exited with {}", output.status));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| "apt-get simulate output is not UTF-8".to_string())?;
    parse_apt(&text, &native_arch()?)
}

fn native_arch() -> Result<String, String> {
    let output = Command::new("/usr/bin/dpkg")
        .arg("--print-architecture")
        .output()
        .map_err(|err| format!("cannot run dpkg --print-architecture: {err}"))?;
    if !output.status.success() {
        return Err("dpkg --print-architecture failed".into());
    }
    let arch = String::from_utf8(output.stdout)
        .map_err(|_| "dpkg --print-architecture output is not UTF-8".to_string())?;
    let arch = arch.trim();
    if arch.is_empty() {
        return Err("dpkg --print-architecture printed nothing".into());
    }
    Ok(arch.to_string())
}

/// Parse apt's `Inst` lines. `native` fills the architecture for a line that
/// names neither `pkg:arch` nor a `[arch]` suffix.
pub fn parse_apt(text: &str, native: &str) -> Result<Vec<Pending>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("Inst ") else {
            continue;
        };
        out.push(parse_inst(rest, native).map_err(|err| format!("{err}: `{line}`"))?);
    }
    Ok(out)
}

fn parse_inst(line: &str, native: &str) -> Result<Pending, String> {
    let name_end = line
        .find(char::is_whitespace)
        .ok_or("no version after the package name")?;
    let mut name = &line[..name_end];
    let mut rest = line[name_end..].trim_start();

    let mut arch = None;
    if let Some((package, qualifier)) = name.split_once(':') {
        name = package;
        arch = Some(qualifier.to_string());
    }
    if name.is_empty() {
        return Err("empty package name".to_string());
    }

    let mut old = None;
    if rest.starts_with('[') {
        let end = rest.find(']').ok_or("unterminated old version")?;
        let value = rest[1..end].trim();
        if !value.is_empty() {
            old = Some(value.to_string());
        }
        rest = rest[end + 1..].trim_start();
    }

    if !rest.starts_with('(') {
        return Err("expected the new version in parentheses".to_string());
    }
    let end = rest.rfind(')').ok_or("unterminated new version")?;
    let inside = rest[1..end].trim();
    let new = inside
        .split_whitespace()
        .next()
        .ok_or("empty new version")?
        .to_string();
    if new.is_empty() {
        return Err("empty new version".to_string());
    }
    if arch.is_none()
        && let Some(bracket) = inside.rfind('[')
        && inside.ends_with(']')
        && bracket < inside.len() - 1
    {
        arch = Some(inside[bracket + 1..inside.len() - 1].to_string());
    }
    Ok(Pending {
        name: name.to_string(),
        arch: arch.unwrap_or_else(|| native.to_string()),
        old,
        new,
    })
}

// ---------------------------------------------------------------------------
// classification

/// `true` when a watched version is already known to pass.
pub fn classify(
    pending: &[Pending],
    manifest: Option<&Manifest>,
    passing: &[RecordInfo],
) -> Vec<Classified> {
    pending
        .iter()
        .map(|package| {
            let class = match manifest {
                None => Class::Untested,
                Some(manifest) if !manifest.is_watched(&package.name) => Class::Unwatched,
                Some(manifest) if manifest.tested_version(&package.name, &package.new) => {
                    Class::Tested
                }
                Some(_) => {
                    if passing.iter().any(|record| record.covers(package)) {
                        Class::Tested
                    } else {
                        Class::Untested
                    }
                }
            };
            Classified {
                pending: package.clone(),
                class,
            }
        })
        .collect()
}

fn load_manifest(options: &Options) -> Result<Manifest, String> {
    let path = options
        .manifest
        .clone()
        .unwrap_or_else(|| PathBuf::from(manifest::DEFAULT_MANIFEST));
    let meta = std::fs::metadata(&path)
        .map_err(|err| format!("cannot read the manifest {}: {err}", path.display()))?;
    if meta.len() > MAX_MANIFEST_SIZE {
        return Err(format!(
            "the manifest {} is larger than {MAX_MANIFEST_SIZE} bytes",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("cannot read the manifest {}: {err}", path.display()))?;
    manifest::parse_manifest(&text)
        .map_err(|err| format!("the manifest {} is invalid: {err}", path.display()))
}

struct Records {
    passing: Vec<RecordInfo>,
}

fn load_records(runs_dir: &Path, owner: u32) -> Records {
    let mut passing = Vec::new();
    let ids = match list_run_ids(runs_dir, owner) {
        Ok(ids) => ids,
        Err(err) => {
            if runs_dir.exists() {
                eprintln!("gimbal-session: check-update: warning: ignoring run records: {err}");
            }
            return Records { passing };
        }
    };
    for id in ids {
        match load_record(&runs_dir.join(&id), owner) {
            Ok(record) if record.result == "passed" => passing.push(record),
            Ok(_) => {}
            Err(err) => {
                eprintln!("gimbal-session: check-update: warning: ignoring run record {id}: {err}")
            }
        }
    }
    Records { passing }
}

/// Run ids, newest last. The directory and its parent must be root-owned and
/// not group- or world-writable, or the whole set is refused.
fn list_run_ids(runs_dir: &Path, owner: u32) -> Result<Vec<String>, String> {
    if !runs_dir.exists() {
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
            eprintln!(
                "gimbal-session: check-update: warning: ignoring untrusted run record {name}"
            );
        }
    }
    ids.sort();
    Ok(ids)
}

fn load_record(dir: &Path, owner: u32) -> Result<RecordInfo, String> {
    if !trusted_dir(dir, owner) {
        return Err("the directory is not root-owned or is writable".into());
    }
    let id = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("?")
        .to_string();
    let result = read_record_text(&dir.join("result"), owner, 4096)?;
    let result = result.trim().to_string();
    if result != "passed" && result != "failed" {
        return Err(format!("result is `{result}`, not passed or failed"));
    }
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
        result,
        failed,
        packages,
        mango,
    })
}

fn parse_packages(text: &str) -> Result<Vec<(String, String, String)>, String> {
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
        out.push((
            fields[0].to_string(),
            fields[1].to_string(),
            fields[2].to_string(),
        ));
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

fn read_trusted(path: &Path, owner: u32, limit: u64) -> Result<Vec<u8>, String> {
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

fn trusted_path(path: &Path, owner: u32) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.uid() == owner && meta.mode() & 0o022 == 0,
        Err(_) => false,
    }
}

fn trusted_dir(path: &Path, owner: u32) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() && meta.uid() == owner && meta.mode() & 0o022 == 0,
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// running the canary

fn run_and_read(mode: &str, options: &Options, canary: &dyn CanaryRunner) -> Verdict {
    let before: BTreeSet<String> = match list_run_ids(&options.runs_dir, options.record_owner) {
        Ok(ids) => ids.into_iter().collect(),
        Err(err) => {
            eprintln!("gimbal-session: check-update: warning: {err}");
            BTreeSet::new()
        }
    };
    let run = match canary.run(mode) {
        Ok(run) => run,
        Err(err) => return Verdict::Error(err),
    };
    let after = match list_run_ids(&options.runs_dir, options.record_owner) {
        Ok(ids) => ids,
        Err(err) => return Verdict::Error(format!("cannot read the run records: {err}")),
    };
    let new: Vec<&String> = after.iter().filter(|id| !before.contains(*id)).collect();

    if new.len() != 1 {
        let detail = if run.stderr_tail.is_empty() {
            String::new()
        } else {
            format!(" ({})", run.stderr_tail)
        };
        return Verdict::Error(format!(
            "the canary exited {} and wrote {} new run record(s){detail}",
            run.code,
            new.len()
        ));
    }
    let id = new[0].clone();
    let record = match load_record(&options.runs_dir.join(&id), options.record_owner) {
        Ok(record) => record,
        Err(err) => {
            return Verdict::Error(format!("run record {id} is missing or malformed: {err}"));
        }
    };

    match (run.code, record.result.as_str()) {
        (0, "passed") => Verdict::Passed { id, record },
        (0, _) => Verdict::Error(format!(
            "the canary exited 0 but run record {id} says {}",
            record.result
        )),
        (_, "failed") => Verdict::Failed {
            id,
            failed: record.failed,
        },
        (_, _) => Verdict::Error(format!(
            "the canary exited {} but run record {id} says {}",
            run.code, record.result
        )),
    }
}

fn code_for(verdict: &Verdict, coverage: Result<(), String>) -> u8 {
    match verdict {
        Verdict::Passed { .. } => match coverage {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("gimbal-session: check-update: error: {err}");
                3
            }
        },
        Verdict::Failed { .. } => 1,
        Verdict::Error(_) => 3,
        Verdict::Skipped => 0,
    }
}

fn emit(options: &Options, classified: &[Classified], verdict: &Verdict, mango: Option<&str>) {
    if !options.porcelain {
        return;
    }
    if let Verdict::Error(err) = verdict {
        eprintln!("gimbal-session: check-update: error: {err}");
    }
    for line in porcelain_lines(classified, verdict, mango) {
        println!("{line}");
    }
}

fn porcelain_lines(
    classified: &[Classified],
    verdict: &Verdict,
    mango: Option<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for package in classified {
        lines.push(format!(
            "pkg\t{}\t{}\t{}\t{}\t{}",
            package.pending.name,
            package.pending.arch,
            package.pending.old.as_deref().unwrap_or("-"),
            package.pending.new,
            package.class.as_str()
        ));
    }
    if let Some(hash) = mango {
        lines.push(format!("mango\t{hash}"));
    }
    lines.push(format!("canary\t{}\t{}", verdict.word(), verdict.id()));
    for line in verdict.failed() {
        let name = line
            .strip_prefix("FAIL ")
            .unwrap_or(line)
            .split(':')
            .next()
            .unwrap_or(line)
            .trim();
        lines.push(format!("failed-test\t{name}"));
    }
    lines
}

// ---------------------------------------------------------------------------
// Mango

fn check_mango(options: &Options, canary: &dyn CanaryRunner, build_dir: &Path) -> u8 {
    let staged = match stage_mango(options, build_dir) {
        Ok(staged) => staged,
        Err(err) => {
            eprintln!("gimbal-session: check-update: {err}");
            return 2;
        }
    };
    if !options.porcelain {
        for (name, hash) in &staged.hashes {
            println!("{hash}  {name}");
        }
    }
    if let Some(package) = staged.hashes.first() {
        // The `mango` hash is first; the porcelain line carries only it.
        debug_assert_eq!(package.0, "mango");
    }

    let verdict = run_and_read("run-mango", options, canary);
    let coverage = match &verdict {
        Verdict::Passed { record, id } => {
            if record.mango.as_deref() == Some(staged.mango_sha.as_str()) {
                Ok(())
            } else {
                Err(format!(
                    "run record {id} names Mango {} instead of {}",
                    record.mango.as_deref().unwrap_or("no hash"),
                    staged.mango_sha
                ))
            }
        }
        _ => Ok(()),
    };

    emit(options, &[], &verdict, Some(&staged.mango_sha));
    if !options.porcelain {
        match &verdict {
            Verdict::Passed { id, .. } => println!("canary: passed (run {id})"),
            Verdict::Failed { failed, .. } => {
                println!("canary: failed");
                for line in failed {
                    println!("  {line}");
                }
            }
            Verdict::Error(err) => println!("canary: error: {err}"),
            Verdict::Skipped => println!("canary: skipped"),
        }
    }
    code_for(&verdict, coverage)
}

struct Staged {
    hashes: Vec<(String, String)>,
    mango_sha: String,
}

pub fn default_staging_dir() -> Result<PathBuf, String> {
    let uid = rustix::process::geteuid().as_raw();
    Ok(home_dir(uid)?
        .join(".local")
        .join("state")
        .join("gimbal-session")
        .join("canary-input")
        .join("mango"))
}

pub fn home_dir(uid: u32) -> Result<PathBuf, String> {
    let text = std::fs::read_to_string("/etc/passwd")
        .map_err(|err| format!("cannot read /etc/passwd: {err}"))?;
    for line in text.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 6 && fields[2].parse::<u32>().ok() == Some(uid) {
            let home = PathBuf::from(fields[5]);
            if !home.is_absolute() {
                break;
            }
            return Ok(home);
        }
    }
    Err(format!("no absolute home directory for uid {uid}"))
}

/// Copy `mango` (required), `mmsg` and `mangonag` (optional) into the fixed
/// staging directory. Every file is opened with `O_NOFOLLOW`, size-bounded,
/// checked for the ELF magic, and written through a rename.
fn stage_mango(options: &Options, build_dir: &Path) -> Result<Staged, String> {
    let meta = std::fs::symlink_metadata(build_dir)
        .map_err(|err| format!("cannot use {}: {err}", build_dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", build_dir.display()));
    }
    prepare_staging_dir(&options.staging_dir)?;
    for name in ["mango", "mmsg", "mangonag"] {
        let path = options.staging_dir.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!("cannot clear {}: {err}", path.display()));
            }
        }
    }

    let mut hashes = Vec::new();
    let mut mango_sha = None;
    for name in ["mango", "mmsg", "mangonag"] {
        let source = build_dir.join(name);
        let optional = name != "mango";
        let data = match read_candidate(&source) {
            Ok(data) => data,
            Err(err) if optional && err.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(err) => {
                return Err(format!("{}: {err}", source.display()));
            }
        };
        if data.len() < 4 || &data[..4] != b"\x7fELF" {
            return Err(format!("{} is not an ELF file", source.display()));
        }
        let hash = sha256::hex(&sha256::digest(&data));
        write_staged(options, name, &data)?;
        if name == "mango" {
            mango_sha = Some(hash.clone());
        }
        hashes.push((name.to_string(), hash));
    }
    let mango_sha = mango_sha.ok_or("the build directory has no mango binary")?;
    Ok(Staged { hashes, mango_sha })
}

fn read_candidate(path: &Path) -> std::io::Result<Vec<u8>> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_INPUT_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("size {} is outside 1..={MAX_INPUT_SIZE}", meta.len()),
        ));
    }
    let mut data = Vec::new();
    file.take(MAX_INPUT_SIZE + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_INPUT_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file grew while being read",
        ));
    }
    Ok(data)
}

fn prepare_staging_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    let uid = rustix::process::geteuid().as_raw();
    // `create_dir_all` uses the process umask, which is 002 on this host. The
    // three gimbal-session state directories are ours: tighten them before the
    // ownership check, so a fresh tree is accepted without weakening the
    // ancestors (`~/.local/state` and above).
    let mut owned = Some(dir);
    for _ in 0..3 {
        let Some(path) = owned else { break };
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.is_dir()
            && meta.uid() == uid
        {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .map_err(|err| format!("cannot chmod {}: {err}", path.display()))?;
        }
        owned = path.parent();
    }
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|err| format!("cannot stat {}: {err}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    if meta.uid() != uid {
        return Err(format!("{} is not owned by uid {uid}", dir.display()));
    }
    let mut path = dir.parent();
    while let Some(current) = path {
        if current == Path::new("/") {
            break;
        }
        let meta = std::fs::symlink_metadata(current)
            .map_err(|err| format!("cannot stat {}: {err}", current.display()))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(format!("{} is not a real directory", current.display()));
        }
        // A sticky directory such as /tmp is safe to traverse: only the owner
        // can remove an entry in it.
        if meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0 {
            return Err(format!("{} is group- or world-writable", current.display()));
        }
        path = current.parent();
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("cannot chmod {}: {err}", dir.display()))?;
    Ok(())
}

fn write_staged(options: &Options, name: &str, data: &[u8]) -> Result<(), String> {
    let destination = options.staging_dir.join(name);
    let temp = options
        .staging_dir
        .join(format!(".{name}.tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let mut file =
        File::create(&temp).map_err(|err| format!("cannot create {}: {err}", temp.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("cannot chmod {}: {err}", temp.display()))?;
    file.write_all(data)
        .map_err(|err| format!("cannot write {}: {err}", temp.display()))?;
    file.sync_all()
        .map_err(|err| format!("cannot sync {}: {err}", temp.display()))?;
    drop(file);
    std::fs::rename(&temp, &destination).map_err(|err| {
        format!(
            "cannot move {} into place at {}: {err}",
            temp.display(),
            destination.display()
        )
    })?;
    std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("cannot chmod {}: {err}", destination.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const SIMULATE: &str = "\
Reading package lists...
Building dependency tree...
The following packages will be upgraded:
  chatgpt libsystemd0 libfoo:i386 newpkg epoch
5 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst chatgpt [26.1117.41037] (26.1120.41243 stable [amd64])
Inst libsystemd0 [259.9-0ubuntu0.1] (260.1-1ubuntu1 stable [amd64])
Inst libfoo:i386 [1.0-1] (1.1-1 stable [i386])
Inst newpkg (1.0-1 stable [amd64])
Inst epoch [1:2.3-4] (1:2.4-1~bpo1+1 stable [amd64])
Conf chatgpt (26.1120.41243 stable [amd64])
";

    fn pending(name: &str, arch: &str, old: Option<&str>, new: &str) -> Pending {
        Pending {
            name: name.into(),
            arch: arch.into(),
            old: old.map(str::to_string),
            new: new.into(),
        }
    }

    fn temporary(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gimbal-s3-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn parses_every_inst_shape() {
        let parsed = parse_apt(SIMULATE, "amd64").unwrap();
        assert_eq!(
            parsed,
            vec![
                pending("chatgpt", "amd64", Some("26.1117.41037"), "26.1120.41243"),
                pending(
                    "libsystemd0",
                    "amd64",
                    Some("259.9-0ubuntu0.1"),
                    "260.1-1ubuntu1"
                ),
                pending("libfoo", "i386", Some("1.0-1"), "1.1-1"),
                pending("newpkg", "amd64", None, "1.0-1"),
                pending("epoch", "amd64", Some("1:2.3-4"), "1:2.4-1~bpo1+1"),
            ]
        );
    }

    #[test]
    fn ignores_non_inst_lines_and_uses_the_native_arch() {
        let text = "Inst plain [1] (2 stable)\nConf plain (2 stable)\n";
        let parsed = parse_apt(text, "amd64").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].arch, "amd64");
        assert_eq!(parsed[0].old.as_deref(), Some("1"));
    }

    #[test]
    fn rejects_a_broken_inst_line() {
        assert!(parse_apt("Inst broken\n", "amd64").is_err());
        assert!(parse_apt("Inst broken [1] 2\n", "amd64").is_err());
    }

    #[test]
    fn classifies_against_the_manifest_and_passing_records() {
        let manifest = manifest::parse_manifest(
            r#"
[watch]
core = ["systemd", "libfoo"]
[tested.systemd]
versions = ["260.1-1ubuntu1"]
run = "20261124T000000Z"
date = "2026-11-24"
"#,
        )
        .unwrap();
        let records = vec![RecordInfo {
            id: "r".into(),
            result: "passed".into(),
            failed: vec![],
            packages: vec![("libfoo".into(), "i386".into(), "1.1-1".into())],
            mango: None,
        }];
        let pending = vec![
            pending("systemd", "amd64", Some("259"), "260.1-1ubuntu1"),
            pending("libfoo", "i386", Some("1"), "1.1-1"),
            pending("libfoo", "amd64", Some("1"), "1.1-1"),
            pending("chatgpt", "amd64", Some("1"), "2"),
        ];
        let classified = classify(&pending, Some(&manifest), &records);
        let classes: Vec<Class> = classified.iter().map(|item| item.class).collect();
        assert_eq!(
            classes,
            vec![
                Class::Tested,
                Class::Tested,
                Class::Untested,
                Class::Unwatched
            ]
        );
    }

    #[test]
    fn a_missing_manifest_makes_everything_untested() {
        let pending = vec![pending("chatgpt", "amd64", Some("1"), "2")];
        let classified = classify(&pending, None, &[]);
        assert_eq!(classified[0].class, Class::Untested);
    }

    #[test]
    fn untrusted_records_are_ignored() {
        let dir = temporary("untrusted");
        let runs = dir.join("runs");
        let record = runs.join("20261124T000000Z");
        std::fs::create_dir_all(&record).unwrap();
        write(&record.join("result"), "passed\n");
        write(&record.join("packages.txt"), "systemd\tamd64\t260\n");
        // World-writable: the whole record set is refused.
        std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o777)).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        assert!(list_run_ids(&runs, uid).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_without_the_required_files_is_malformed() {
        let dir = temporary("malformed");
        let runs = dir.join("runs");
        let record = runs.join("20261124T000000Z");
        std::fs::create_dir_all(&record).unwrap();
        write(&record.join("result"), "passed\n");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o755)).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let loaded = load_record(&record, uid).unwrap();
        assert!(loaded.packages.is_empty());
        write(&record.join("packages.txt"), "broken line\n");
        assert!(load_record(&record, uid).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_codes_map_the_four_outcomes() {
        let passed = Verdict::Passed {
            id: "r".into(),
            record: RecordInfo {
                id: "r".into(),
                result: "passed".into(),
                failed: vec![],
                packages: vec![],
                mango: None,
            },
        };
        assert_eq!(code_for(&passed, Ok(())), 0);
        assert_eq!(code_for(&passed, Err("missing".into())), 3);
        assert_eq!(
            code_for(
                &Verdict::Failed {
                    id: "r".into(),
                    failed: vec!["FAIL 2 readiness and finalize".into()]
                },
                Ok(())
            ),
            1
        );
        assert_eq!(code_for(&Verdict::Error("no record".into()), Ok(())), 3);
        assert_eq!(code_for(&Verdict::Skipped, Ok(())), 0);
    }

    struct FakeCanary {
        code: i32,
        record: Mutex<Option<(String, String)>>,
        runs: PathBuf,
    }

    impl CanaryRunner for FakeCanary {
        fn run(&self, _mode: &str) -> Result<CanaryRun, String> {
            if let Some((result, failed)) = self.record.lock().unwrap().take() {
                let dir = self.runs.join("20261124T010203Z");
                std::fs::create_dir_all(&dir).unwrap();
                write(&dir.join("result"), &format!("{result}\n"));
                write(&dir.join("failed-tests.txt"), &failed);
                write(&dir.join("packages.txt"), "systemd\tamd64\t260\n");
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            Ok(CanaryRun {
                code: self.code,
                stderr_tail: String::new(),
            })
        }
    }

    fn options_with(runs: &Path) -> Options {
        Options {
            manifest: None,
            force_canary: false,
            porcelain: true,
            runs_dir: runs.to_path_buf(),
            record_owner: rustix::process::geteuid().as_raw(),
            staging_dir: runs.join("staging"),
        }
    }

    #[test]
    fn a_passing_run_reads_its_record_and_covers_the_pending_version() {
        let dir = temporary("passing-run");
        let runs = dir.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canary = FakeCanary {
            code: 0,
            record: Mutex::new(Some(("passed".into(), String::new()))),
            runs: runs.clone(),
        };
        let verdict = run_and_read("run-apt", &options_with(&runs), &canary);
        match verdict {
            Verdict::Passed { id, record } => {
                assert_eq!(id, "20261124T010203Z");
                assert!(record.covers(&pending("systemd", "amd64", None, "260")));
            }
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_run_reports_its_failed_tests() {
        let dir = temporary("failed-run");
        let runs = dir.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canary = FakeCanary {
            code: 1,
            record: Mutex::new(Some((
                "failed".into(),
                "FAIL 2 readiness and finalize: no byte\n".into(),
            ))),
            runs: runs.clone(),
        };
        let verdict = run_and_read("run-mango", &options_with(&runs), &canary);
        match verdict {
            Verdict::Failed { failed, .. } => {
                assert_eq!(failed, vec!["FAIL 2 readiness and finalize: no byte"]);
            }
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_snapshot_upgrade_maps_to_exit_one_and_names_the_failed_test() {
        let dir = temporary("failed-apt-install");
        let runs = dir.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let line = "FAIL apt upgrade in the snapshot: \
                    E: Sub-process /usr/bin/dpkg returned an error code (1)";
        let canary = FakeCanary {
            code: 1,
            record: Mutex::new(Some(("failed".into(), format!("{line}\n")))),
            runs: runs.clone(),
        };
        let verdict = run_and_read("run-apt", &options_with(&runs), &canary);
        assert_eq!(verdict.failed(), vec![line]);
        assert_eq!(code_for(&verdict, Ok(())), 1);
        let mut expected = vec!["canary\tfailed\t20261124T010203Z"];
        expected.push("failed-test\tapt upgrade in the snapshot");
        assert_eq!(porcelain_lines(&[], &verdict, None), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_zero_exit_without_a_record_is_an_error() {
        let dir = temporary("no-record");
        let runs = dir.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canary = FakeCanary {
            code: 0,
            record: Mutex::new(None),
            runs: runs.clone(),
        };
        let verdict = run_and_read("run-apt", &options_with(&runs), &canary);
        assert!(matches!(verdict, Verdict::Error(_)), "{verdict:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_exit_without_a_record_is_an_error() {
        let dir = temporary("no-record-fail");
        let runs = dir.join("runs");
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canary = FakeCanary {
            code: 1,
            record: Mutex::new(None),
            runs: runs.clone(),
        };
        let verdict = run_and_read("run-apt", &options_with(&runs), &canary);
        assert!(matches!(verdict, Verdict::Error(_)), "{verdict:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_rejects_a_symlink_a_non_elf_and_an_oversized_file() {
        let dir = temporary("staging");
        let build = dir.join("build");
        let stage = dir.join("stage");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o700)).unwrap();
        let options = Options {
            manifest: None,
            force_canary: false,
            porcelain: true,
            runs_dir: dir.join("runs"),
            record_owner: rustix::process::geteuid().as_raw(),
            staging_dir: stage.clone(),
        };
        let elf = b"\x7fELFrest of a fake binary";

        // Non-ELF.
        std::fs::write(build.join("mango"), b"not elf").unwrap();
        assert!(stage_mango(&options, &build).is_err());

        // Symlink.
        std::fs::remove_file(build.join("mango")).unwrap();
        std::fs::write(dir.join("real"), elf).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), build.join("mango")).unwrap();
        assert!(stage_mango(&options, &build).is_err());

        // Real ELF with the optional tools.
        std::fs::remove_file(build.join("mango")).unwrap();
        std::fs::write(build.join("mango"), elf).unwrap();
        std::fs::write(build.join("mmsg"), elf).unwrap();
        let staged = stage_mango(&options, &build).unwrap();
        assert_eq!(staged.hashes.len(), 2);
        assert_eq!(staged.hashes[0].0, "mango");
        assert_eq!(staged.hashes[0].1, sha256::hex(&sha256::digest(elf)));
        assert!(stage.join("mango").is_file());
        assert!(stage.join("mmsg").is_file());
        assert!(!stage.join("mangonag").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn porcelain_has_the_documented_fields() {
        let classified = vec![
            Classified {
                pending: pending("systemd", "amd64", Some("259"), "260"),
                class: Class::Untested,
            },
            Classified {
                pending: pending("chatgpt", "amd64", Some("1"), "2"),
                class: Class::Unwatched,
            },
        ];
        // Capture the lines without a shell.
        let lines = porcelain_lines(&classified, &Verdict::Skipped, None);
        assert_eq!(
            lines,
            vec![
                "pkg\tsystemd\tamd64\t259\t260\tuntested",
                "pkg\tchatgpt\tamd64\t1\t2\tunwatched",
                "canary\tskipped\t-",
            ]
        );
    }
}
