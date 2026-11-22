//! Host integration test for the `exec-fd3` shim (r1 B1).
//!
//! Runs the built binary exactly as the transient Mango unit does: it opens a
//! FIFO for writing and must hand it to the child as fd 3. No D-Bus involved.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::fs::{Mode, OFlags};

#[test]
fn exec_fd3_reaches_the_fifo() {
    let dir = std::env::temp_dir().join(format!("gimbal-fd3-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let fifo = dir.join("ready.fifo");
    let _ = std::fs::remove_file(&fifo);
    rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, Mode::from_bits_truncate(0o600))
        .expect("mkfifo");

    // Hold the read end open so the shim's O_WRONLY open succeeds.
    let _reader = rustix::fs::open(
        &fifo,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .expect("open FIFO read end");

    let exe = env!("CARGO_BIN_EXE_gimbal-session");
    let mut child = Command::new(exe)
        .args([
            "exec-fd3",
            fifo.to_str().expect("fifo path"),
            "/usr/bin/readlink",
            "/proc/self/fd/3",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn exec-fd3");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().expect("wait") {
            Some(_) => break,
            None if Instant::now() >= deadline => panic!("exec-fd3 did not exit"),
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }

    let output = child.wait_with_output().expect("output");
    assert!(
        output.status.success(),
        "exec-fd3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let described = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        described.trim(),
        fifo.to_str().expect("fifo path"),
        "Mango's fd 3 is not the FIFO"
    );

    let _ = std::fs::remove_file(&fifo);
    let _ = std::fs::remove_dir(&dir);
}
