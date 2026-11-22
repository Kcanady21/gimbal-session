//! The only `unsafe` in this crate: moving a file descriptor to fd 3 before
//! `execve`.
//!
//! Mango's readiness pipe must be fd 3 (`-r <fd>` refuses anything below 3).
//! A transient service cannot carry an extra descriptor without the
//! `ExtraFileDescriptors` property (see notes/S1.md), so the internal
//! `exec-fd3` shim opens the FIFO and has to place it at exactly 3 before
//! replacing itself with Mango. `std` has no safe API for that.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use rustix::io::{FdFlags, fcntl_setfd};

/// Move `fd` to descriptor 3 and leave it open across `execve`.
///
/// `std` guarantees that fds 0, 1 and 2 are open, and the kernel always hands
/// out the lowest free descriptor, so `open` returns exactly 3 or something
/// above it (which means 3 is already in use).
pub fn move_to_fd3(fd: OwnedFd) -> io::Result<()> {
    let raw = fd.as_raw_fd();
    if raw == 3 {
        // `open` used O_CLOEXEC, and `dup2(3, 3)` would be a no-op that leaves
        // FD_CLOEXEC set. Clear it and keep this descriptor open for the exec.
        fcntl_setfd(&fd, FdFlags::empty())?;
        std::mem::forget(fd);
        return Ok(());
    }
    if raw < 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "descriptor below 3 cannot be moved to 3",
        ));
    }

    // SAFETY: a descriptor above 3 means fd 3 was already open, so `dup2` may
    // safely close and replace it. `from_raw_fd` takes ownership of fd 3 only
    // to satisfy `dup2`'s out-parameter; the wrapper is forgotten immediately
    // so the descriptor stays open for the exec. `raw != 3`, so the source and
    // destination do not alias.
    let mut destination = unsafe { OwnedFd::from_raw_fd(3) };
    let result = rustix::io::dup2(&fd, &mut destination);
    std::mem::forget(destination);
    result?;
    // The duplicate at 3 has no FD_CLOEXEC. Closing the original is safe.
    drop(fd);
    Ok(())
}
