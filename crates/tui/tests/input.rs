//! What the box takes for an answer, where it matters which bytes one read
//! holds and which still wait unread. Each test runs itself again in a
//! pseudo-terminal, as the child, which takes the terminal, asks for a
//! typed answer and says what you did. The test types into the terminal.

#![cfg(unix)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use tui::{Colors, Event, Print, Style, Tui};

/// Set in the child, to what it does before it reads.
const CHILD: &str = "TUI_INPUT_CHILD";

/// How long a test waits for what it expects before it fails.
const WAIT: Duration = Duration::from_secs(30);

#[test]
fn a_paste_still_unread_when_the_input_is_flushed_is_dropped_whole() {
    // The paste's start waits unread when the box flushes its input, as it
    // does when an ask is shown.
    let start = b"\x1b[200~notes\r";
    let Some(mut t) = Typist::start(
        "a_paste_still_unread_when_the_input_is_flushed_is_dropped_whole",
        &format!("flush {}", start.len()),
    ) else {
        return;
    };
    t.expect("ready");
    t.send(start);
    t.expect("asking");
    // The rest is not typed, though it comes in a read of its own, with
    // no mark: the paste's start was read, and not lost.
    t.send(b"allow\r");
    t.expect("seen");
    // The box says so when the paste ends.
    t.send(b"\x1b[201~");
    t.expect("PasteDropped");
    t.send(b"x\r");
    t.expect("Line(\"x\")");
    assert!(!t.shown().contains("Line(\"allow\")"), "{}", t.shown());
}

#[test]
fn what_one_read_holds_after_a_dropped_paste_is_dropped_too() {
    // A paste that holds an end mark of its own, from a terminal that lets
    // it through: the paste ends there, and its rest follows it as keys.
    // The read cuts the last of them in two.
    let e = "é".as_bytes();
    let burst = [b"\x1b[200~notes\x1b[201~allow\r", &e[..1]].concat();
    let Some(mut t) = Typist::start(
        "what_one_read_holds_after_a_dropped_paste_is_dropped_too",
        &format!("read {}", burst.len()),
    ) else {
        return;
    };
    t.expect("asking");
    t.send(&burst);
    t.expect("PasteDropped");
    // The rest of the cut key came with the paste too. What follows it is
    // typed.
    t.send(&e[1..]);
    t.send(b"x\r");
    t.expect("Line(\"x\")");
    assert!(!t.shown().contains("Line(\"allow\")"), "{}", t.shown());
}

#[test]
fn what_one_read_holds_before_an_end_mark_no_paste_opened_is_dropped_too() {
    // The rest of such a paste, when it comes later than the paste: the
    // end mark the terminal added is all that tells it from typing.
    let burst = b"allow\r\x1b[201~";
    let Some(mut t) = Typist::start(
        "what_one_read_holds_before_an_end_mark_no_paste_opened_is_dropped_too",
        &format!("read {}", burst.len()),
    ) else {
        return;
    };
    t.expect("asking");
    t.send(burst);
    t.expect("PasteDropped");
    t.send(b"x\r");
    t.expect("Line(\"x\")");
    assert!(!t.shown().contains("Line(\"allow\")"), "{}", t.shown());
}

/// In the child: takes the terminal, asks for a typed answer, and prints
/// what you do, each on a line, and `seen` after each read, until it is
/// killed. `how` says what comes first, once so many bytes wait unread:
/// `flush`, which flushes the input before it asks, or `read`, which asks
/// and then reads them at once.
fn child(how: &str) -> std::io::Result<()> {
    let (what, bytes) = how.split_once(' ').unwrap();
    let bytes: libc::c_int = bytes.parse().unwrap();
    let mut tui = Tui::start(Colors::None)?;
    tui.print(Style::Plain, "ready\n");
    tui.draw();
    if what == "flush" {
        unread(bytes);
        tui.flush_input();
    }
    tui.only_typed(true);
    tui.print(Style::Plain, "asking\n");
    tui.draw();
    if what == "read" {
        unread(bytes);
    }
    loop {
        for event in tui.read()? {
            tui.print(Style::Plain, &format!("{event:?}\n"));
            if event == Event::Leave {
                return Ok(());
            }
        }
        tui.print(Style::Plain, "seen\n");
        tui.draw();
    }
}

/// Waits until `bytes` bytes of input wait unread.
fn unread(bytes: libc::c_int) {
    let mut have: libc::c_int = 0;
    while have < bytes {
        std::thread::sleep(Duration::from_millis(1));
        // SAFETY: FIONREAD writes an int.
        unsafe { libc::ioctl(0, libc::FIONREAD as _, &mut have) };
    }
}

/// The test's end of the pseudo-terminal the child runs in.
struct Typist {
    child: Child,
    master: File,
    shown: Vec<u8>,
    /// Where the next `expect` starts to look.
    from: usize,
}

impl Typist {
    /// Runs the test `name` again in a pseudo-terminal, as a child that
    /// does as `how` says. In that child, this is where it does so, and
    /// then there is nothing left to test: `None`.
    fn start(name: &str, how: &str) -> Option<Typist> {
        if let Ok(how) = std::env::var(CHILD) {
            let _ = child(&how);
            return None;
        }
        let (mut master, mut slave) = (0, 0);
        let mut win = libc::winsize {
            ws_row: 24,
            ws_col: 80,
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
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, how)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: setsid and ioctl are async-signal-safe. The terminal
        // becomes the child's.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        drop(cmd);
        Some(Typist {
            child,
            master,
            shown: Vec::new(),
            from: 0,
        })
    }

    /// Everything the child has shown so far.
    fn shown(&self) -> String {
        String::from_utf8_lossy(&self.shown).into_owned()
    }

    /// Waits until `text` is shown after what earlier expects found.
    fn expect(&mut self, text: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let shown = self.shown();
            if let Some(k) = shown.get(self.from..).and_then(|rest| rest.find(text)) {
                self.from += k + text.len();
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let mut master = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(&mut master, 1, left.as_millis() as libc::c_int) };
            let mut buf = [0u8; 4096];
            let n = match ready {
                1.. => self.master.read(&mut buf).unwrap_or(0),
                _ => 0,
            };
            assert!(n > 0, "never shown: {text:?}\n--- shown ---\n{shown}");
            self.shown.extend_from_slice(&buf[..n]);
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }
}

impl Drop for Typist {
    /// The child reads until it is killed. What it wrote is read to the
    /// end: unread, it would keep the terminal from closing for a while.
    fn drop(&mut self) {
        let _ = self.child.kill();
        while matches!(self.master.read(&mut [0; 4096]), Ok(1..)) {}
        let _ = self.child.wait();
    }
}
