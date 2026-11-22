//! Security check from design section 8: no shell invocation in our code.
//!
//! Scans `src/` for `Command::new("sh")`, the `/bin/sh` literal, and `-c`.
//! The one permitted hit is clearly marked `shell-grep allow` (it only
//! *detects* a shell when validating the finalize peer; it never starts one).

use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src/") {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_shell_in_src() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    assert!(!files.is_empty(), "no Rust sources found");

    let forbidden = [
        "Command::new(\"sh\")",
        "Command::new(\"/bin/sh\")",
        "\"-c\"",
    ];
    let mut hits = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).expect("read source");
        for (line_no, line) in text.lines().enumerate() {
            if line.contains("shell-grep allow") {
                continue;
            }
            for needle in forbidden {
                if line.contains(needle) {
                    hits.push(format!(
                        "{}:{}: {}",
                        file.display(),
                        line_no + 1,
                        line.trim()
                    ));
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "shell invocation found in src/:\n{}",
        hits.join("\n")
    );
}
