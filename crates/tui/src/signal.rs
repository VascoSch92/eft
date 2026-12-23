//! What a signal handler needs: to be set, and a pipe to say that a signal
//! came, since a handler can do little else than write to one.

use std::io;
use std::os::fd::RawFd;

/// Sets `handler` for `signal`. Interrupted reads and writes go on.
/// `handler` may only call what is async-signal-safe.
pub fn install(signal: libc::c_int, handler: extern "C" fn(libc::c_int)) -> io::Result<()> {
    // SAFETY: a zeroed sigaction is valid; the handlers only call
    // async-signal-safe functions.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A pipe whose ends don't block and are closed in the commands run.
pub fn pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe fills two fds; fcntl only sets their flags.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    Ok((fds[0], fds[1]))
}

/// Writes a byte to `fd`, the write end of a [`pipe`]: its read end is
/// readable until [`drain`]. Async-signal-safe, but it may change `errno`.
pub fn ring(fd: RawFd) {
    // SAFETY: writes one byte; the pipe doesn't block, and a full one is
    // already readable.
    unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
}

/// Reads all that `fd`, the read end of a [`pipe`], holds.
pub fn drain(fd: RawFd) {
    let mut buf = [0u8; 64];
    // SAFETY: reads into a valid buffer; the pipe doesn't block.
    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}
