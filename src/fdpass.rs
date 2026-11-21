//! The only `unsafe` in this crate: moving a file descriptor to a chosen
//! number before `execve`.
//!
//! Mango's readiness pipe must be fd 3 (`-r <fd>` refuses anything below 3).
//! A transient service cannot carry an extra descriptor (`ExtraFileDescriptors`
//! does not exist in systemd 259, see notes/S1.md), so the internal
//! `exec-fd3` shim opens the FIFO and has to place it at exactly 3 before
//! replacing itself with Mango. `std` has no safe API for that.

use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd};

/// `dup2(fd, target)`, keeping `fd` open. `target` must be a small,
/// caller-owned descriptor number; the caller must not have another owner for
/// it (we only ever use 3, which the process does not otherwise use).
pub fn dup2_onto(fd: BorrowedFd<'_>, target: i32) -> std::io::Result<()> {
    // SAFETY: `target` is fd 3, which this process intentionally reserves and
    // does not hand to any other owner. `from_raw_fd` takes ownership, which is
    // immediately forgotten so the descriptor stays open for the exec.
    let mut destination = unsafe { OwnedFd::from_raw_fd(target) };
    let result = rustix::io::dup2(fd, &mut destination);
    std::mem::forget(destination);
    result.map_err(std::io::Error::from)
}

/// Close stdin (fd 0) without reading it. `finalize` must release Mango's
/// status pipe immediately; std has no safe "close fd 0" call.
pub fn close_stdin() {
    // SAFETY: fd 0 is a valid descriptor in this process and this is the only
    // owner the program gives it; dropping the `OwnedFd` issues exactly one
    // close.
    let stdin = unsafe { OwnedFd::from_raw_fd(0) };
    drop(stdin);
}
