//! The terminal is given back when the program panics, and when it returns
//! early with an error. Each test runs itself again in a pseudo-terminal,
//! as the child, which takes the terminal and then fails.

#![cfg(unix)]

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

use tui::{Colors, Print, Style, Tui};

/// Set in the child, to how it fails.
const CHILD: &str = "TUI_RESTORE_CHILD";

#[test]
fn a_panic_gives_the_terminal_back() {
    let (code, shown) = run("a_panic_gives_the_terminal_back", "panic");
    assert_eq!(code, 101, "{shown}");
    // The box is gone before the panic is said, so it can be read.
    let given = shown.rfind("\x1b[?25h").expect(&shown);
    let said = shown.find("on purpose").expect(&shown);
    assert!(given < said, "{shown:?}");
}

#[test]
fn an_error_gives_the_terminal_back() {
    let (code, shown) = run("an_error_gives_the_terminal_back", "error");
    assert_eq!(code, 0, "{shown}");
    assert!(shown.contains("hello\r"), "{shown:?}");
    assert!(shown.contains("\x1b[?25h\x1b[?2004l"), "{shown:?}");
}

/// In the child: takes the terminal, prints, and fails as `how` says.
fn child(how: &str) -> Result<(), String> {
    let mut tui = Tui::start(Colors::None).map_err(|e| e.to_string())?;
    tui.print(Style::Plain, "hello\n");
    tui.set_text("half typed");
    if how == "panic" {
        panic!("on purpose");
    }
    Err("on purpose".into())
}

/// Runs the test `name` again in a pseudo-terminal, as a child that fails
/// as `how` says. Checks the terminal's mode is as before, and returns the
/// child's exit code and what it showed.
fn run(name: &str, how: &str) -> (i32, String) {
    if let Ok(how) = std::env::var(CHILD) {
        let _ = child(&how);
        // The parent reads the rest.
        std::process::exit(0);
    }
    let (mut master, mut slave) = (0, 0);
    let mut win = libc::winsize {
        ws_row: 10,
        ws_col: 40,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // A pointer: openpty takes a *mut on macOS and a *const on Linux.
    let win = &mut win as *mut libc::winsize;
    // SAFETY: openpty fills two fds; no name or settings.
    let made = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            win,
        )
    };
    assert_eq!(made, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: both fds were just opened and are owned here.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    let before = mode(&master);
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, how)
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    // SAFETY: setsid and ioctl are async-signal-safe. The terminal becomes
    // the child's.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    drop(cmd);
    let mut shown = Vec::new();
    let mut buf = [0u8; 4096];
    // Until the child is gone, and with it the last copy of the terminal.
    while let Ok(n @ 1..) = master.read(&mut buf) {
        shown.extend_from_slice(&buf[..n]);
    }
    let code = child.wait().unwrap().code().unwrap_or(-1);
    assert_eq!(mode(&master), before, "the terminal's mode");
    (code, String::from_utf8_lossy(&shown).into_owned())
}

/// The mode of the terminal whose master end is `master`.
// Its flags are a u64 on macOS, a u32 on Linux.
#[allow(clippy::unnecessary_cast)]
fn mode(master: &File) -> (Vec<u64>, Vec<u8>) {
    let mut t = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr fills `t` when it returns 0.
    let got = unsafe { libc::tcgetattr(master.as_raw_fd(), t.as_mut_ptr()) };
    assert_eq!(got, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: filled just above.
    let t = unsafe { t.assume_init() };
    let flags = [t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag];
    (flags.iter().map(|&f| f as u64).collect(), t.c_cc.to_vec())
}
