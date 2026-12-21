//! The part that touches the terminal: its mode, its size, the signals
//! that change them, and the writes.

use std::fmt::Write;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::Event;
use crate::draw::{self, Colors, Line, Style, View};
use crate::input::{Command, Done, Input};
use crate::keys::{Decoder, Key, Mouse, MouseDid};
use crate::transcript::{Fold, Layout, Logged, Transcript};

const IN: RawFd = libc::STDIN_FILENO;
const OUT: RawFd = libc::STDOUT_FILENO;

/// Takes the whole screen, a screen of its own, cleared, with lines that
/// don't wrap at the edge; takes the mouse, its buttons and its wheel,
/// reported in the SGR form; turns bracketed paste on and hides the
/// terminal's cursor.
const TAKE: &[u8] = b"\x1b[?1049h\x1b[?7l\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?25l\x1b[H\x1b[J";
/// Gives all of that back: the look, the mouse, the screen as it was, with
/// the cursor where it was, the cursor and plain paste.
const GIVE: &[u8] =
    b"\x1b[?2026l\x1b[0m\x1b[?1006l\x1b[?1000l\x1b[?7h\x1b[?1049l\x1b[?25h\x1b[?2004l";

/// How many rows the wheel scrolls.
const WHEEL: isize = 3;

/// The conversation: here, not in the [`Tui`], so that whatever leaves can
/// print it on the screen the terminal had, from any thread.
static CONVERSATION: Mutex<Transcript> = Mutex::new(Transcript::new());

fn conversation() -> MutexGuard<'static, Transcript> {
    CONVERSATION.lock().unwrap_or_else(|e| e.into_inner())
}

/// The terminal's mode before, and the one the box needs.
static MODES: OnceLock<(libc::termios, libc::termios)> = OnceLock::new();
/// Whether the box is on the screen, and the terminal in its mode.
static STATE: AtomicU8 = AtomicU8::new(OFF);
const OFF: u8 = 0;
const ON: u8 = 1;
/// On, and a frame is being written.
const DRAWING: u8 = 2;
/// The write end of the pipe that says a signal came.
static POKE: AtomicI32 = AtomicI32::new(-1);

/// Gives the terminal back: erases the box, shows the cursor, turns
/// bracketed paste off and sets the mode it had. Returns whether the box
/// was there; once it is gone, this does nothing, and no frame is drawn
/// again. Async-signal-safe: it only writes, sleeps and calls tcsetattr,
/// so a signal handler may call it.
pub fn restore() -> bool {
    if !hold() {
        return false;
    }
    give();
    true
}

/// Turns the box off, and returns whether it was on. A frame being
/// written is waited for, a little: the thread writing it may be the one
/// this runs on, in a signal handler.
fn hold() -> bool {
    for _ in 0..100 {
        match STATE.compare_exchange(ON, OFF, SeqCst, SeqCst) {
            Ok(_) => return true,
            Err(OFF) => return false,
            Err(_) => {
                let ms = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 1_000_000,
                };
                // SAFETY: nanosleep reads a valid timespec.
                unsafe { libc::nanosleep(&ms, std::ptr::null_mut()) };
            }
        }
    }
    STATE.swap(OFF, SeqCst) != OFF
}

fn give() {
    write_all(GIVE);
    if let Some((saved, _)) = MODES.get() {
        // SAFETY: tcsetattr reads a valid termios.
        unsafe { libc::tcsetattr(IN, libc::TCSANOW, saved) };
    }
}

/// Gives the terminal back, as [`restore`] does, then prints the
/// conversation on the screen the terminal had, so that it stays in its
/// history. Returns whether the box was there. Not for a signal handler:
/// it waits a little for the conversation, which a thread may hold.
pub fn restore_and_print() -> bool {
    if !hold() {
        return false;
    }
    give();
    let mut held = None;
    for _ in 0..200 {
        match CONVERSATION.try_lock() {
            Ok(t) => {
                held = Some(t);
                break;
            }
            Err(std::sync::TryLockError::Poisoned(e)) => {
                held = Some(e.into_inner());
                break;
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(1))
            }
        }
    }
    if let Some(t) = held {
        let (width, _) = size();
        let mut out = String::new();
        for row in t.rows(width) {
            out.push_str(&draw::render(&row.cells, t.colors));
            out.push_str("\r\n");
        }
        write_all(out.as_bytes());
    }
    true
}

/// The box, on stdin and stdout, which are a terminal: the whole screen,
/// with the conversation above the box, from the top down.
pub struct Tui {
    colors: Colors,
    input: Input,
    keys: Decoder,
    prompt: String,
    prompt_style: Style,
    status: String,
    /// What was printed after the last newline.
    tail: Line,
    /// The conversation's rows, as last laid out.
    layout: Layout,
    /// The first of its rows shown, when scrolled back; none when the end
    /// is shown, as it grows.
    top: Option<usize>,
    /// What the last drawing showed: the first of the conversation's rows,
    /// how many of them, and each row of the screen.
    shown: (usize, usize),
    drawn: Vec<String>,
    width: usize,
    height: usize,
    /// Readable when a signal came: a resize, or a return from Ctrl-Z.
    signals: RawFd,
}

impl Tui {
    /// Takes the terminal: keys come one by one, not echoed, pastes are
    /// marked, and the box is drawn. Ctrl-C, Ctrl-Z and Ctrl-\ still send
    /// their signals. Once in a process.
    pub fn start(colors: Colors) -> io::Result<Tui> {
        let saved = mode()?;
        let mut raw = saved;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN);
        // Ctrl-C must not drop a half-written frame.
        raw.c_lflag |= libc::NOFLSH;
        raw.c_iflag &= !(libc::ICRNL | libc::INLCR | libc::IGNCR);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if MODES.set((saved, raw)).is_err() {
            return Err(io::Error::other("the terminal was taken before"));
        }
        let (signals, poke) = pipe()?;
        POKE.store(poke, SeqCst);
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            install(signal, on_exit)?;
        }
        install(libc::SIGWINCH, on_resize)?;
        install(libc::SIGTSTP, on_stop)?;
        install(libc::SIGCONT, on_continue)?;
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
        STATE.store(ON, SeqCst);
        // SAFETY: tcsetattr reads a valid termios.
        if unsafe { libc::tcsetattr(IN, libc::TCSANOW, &raw) } != 0 {
            let e = io::Error::last_os_error();
            restore();
            return Err(e);
        }
        write_all(TAKE);
        *conversation() = Transcript::with(colors);
        let (width, height) = size();
        let mut tui = Tui {
            colors,
            input: Input::default(),
            keys: Decoder::default(),
            prompt: "❯ ".into(),
            prompt_style: Style::Plain,
            status: String::new(),
            tail: Line::default(),
            layout: Layout::default(),
            top: None,
            shown: (0, 0),
            drawn: Vec::new(),
            width,
            height,
            signals,
        };
        tui.draw();
        Ok(tui)
    }

    /// Prints `text` above the box, a column in. A line not ended yet
    /// waits for the rest. One too long for the screen is broken between
    /// words, and its other rows start under its first word.
    pub fn print(&mut self, style: Style, text: &str) {
        {
            let mut t = conversation();
            let mut parts = text.split('\n').peekable();
            while let Some(part) = parts.next() {
                self.tail.push(style, part, self.width);
                t.text(style, part);
                if parts.peek().is_some() {
                    self.tail.end(self.width);
                    t.end(Logged::End);
                }
            }
        }
        self.draw();
    }

    /// Says that the line not ended yet is fold `k`'s, a line that opens
    /// on what [`Tui::set_fold`] gives: it is shown in its place.
    pub fn fold_line(&mut self, k: usize) {
        conversation().fold_line(k);
        self.draw();
    }

    /// Sets what fold `k` shows: its line, and the rows it opens on.
    pub fn set_fold(&mut self, k: usize, fold: Fold) {
        conversation().set_fold(k, fold);
        self.draw();
    }

    /// Whether fold `k` is open.
    pub fn is_open(&self, k: usize) -> bool {
        conversation().is_open(k)
    }

    /// Puts `text`, which has no newline, in place of the line not ended
    /// yet: a line that changes, as a count.
    pub fn replace_line(&mut self, style: Style, text: &str) {
        self.tail = Line::default();
        conversation().drop_line();
        self.print(style, text);
    }

    /// Prints `text`, which has no newline, as the start of a line: the
    /// other rows of the line start under what comes after it.
    pub fn lead(&mut self, style: Style, text: &str) {
        self.print(style, text);
        self.tail.lead();
        conversation().lead();
    }

    /// Prints `text` on a line of its own, in the title's colours.
    pub fn title(&mut self, text: &str) {
        for (style, c) in draw::gradient(text) {
            self.tail.push(style, &c, self.width);
        }
        self.tail.end(self.width);
        conversation().end(Logged::Title(text.to_string()));
        self.draw();
    }

    /// Prints `rows`, a name and what it means each, in a frame with a
    /// title. A line not ended yet ends first.
    pub fn table(&mut self, title: &str, rows: &[(&str, &str)]) {
        self.tail = Line::default();
        let owned = rows.iter().map(|(a, b)| (a.to_string(), b.to_string()));
        conversation().end(Logged::Table(title.to_string(), owned.collect()));
        self.draw();
    }

    /// Whether nothing waits above the box for the rest of its line.
    pub fn at_line_start(&self) -> bool {
        self.tail.is_empty()
    }

    /// What the box starts with, `❯ ` at first.
    pub fn set_prompt(&mut self, prompt: &str, style: Style) {
        self.prompt = prompt.into();
        self.prompt_style = style;
        self.draw();
    }

    /// Sets the status line. Nothing is drawn if it already says so.
    pub fn set_status(&mut self, status: &str) {
        if self.status != status {
            self.status = status.into();
            self.draw();
        }
    }

    /// Offers `commands` in a menu under the status line, while what you
    /// type starts one.
    pub fn set_commands(&mut self, commands: &'static [Command]) {
        self.input.set_commands(commands);
        self.draw();
    }

    /// Puts `text` in the box, with the cursor at its end.
    pub fn set_text(&mut self, text: &str) {
        self.input.set(text);
        self.draw();
    }

    /// Whether only what is typed goes in the box: a paste is dropped, and
    /// said as [`Event::PasteDropped`], and Up and Down bring nothing back.
    /// So is what one read holds after a paste, or before an end mark that
    /// no paste opened. What the box holds waits meanwhile, and comes back
    /// as it was.
    pub fn only_typed(&mut self, on: bool) {
        self.input.only_typed(on);
        self.draw();
    }

    /// Drops what was typed and not read yet, and a key or paste half
    /// read, with its rest when that comes. What is in the box stays.
    pub fn flush_input(&mut self) {
        // Read, not flushed: a flush could drop a paste's start mark or its
        // end mark, and the rest of the paste would pass for typing, or
        // typing for the rest of the paste.
        let interrupted = || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
        let mut buf = [0u8; 4096];
        loop {
            let mut stdin = libc::pollfd {
                fd: IN,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd; it returns at once.
            let ready = unsafe { libc::poll(&mut stdin, 1, 0) };
            if ready < 0 && interrupted() {
                continue;
            }
            if ready <= 0 {
                break;
            }
            // SAFETY: reads into a valid buffer.
            let n = unsafe { libc::read(IN, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 && interrupted() {
                continue;
            }
            if n <= 0 {
                break;
            }
            // The keys these make are dropped.
            self.keys.feed(&buf[..n as usize]);
        }
        self.keys.clear();
    }

    /// Reads what stdin has, once it is readable, and returns what you did.
    pub fn read(&mut self) -> io::Result<Vec<Event>> {
        let mut buf = [0u8; 4096];
        // SAFETY: reads into a valid buffer.
        let n = unsafe { libc::read(IN, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return match e.kind() {
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => Ok(Vec::new()),
                _ => Err(e),
            };
        }
        if n == 0 {
            return Ok(vec![Event::Leave]);
        }
        let keys = self.keys.feed(&buf[..n as usize]);
        let pasted = self.input.pasted(&keys);
        let mut events = Vec::new();
        for key in keys.into_iter().skip(pasted) {
            // The mouse and the page keys move the conversation.
            let page = self.shown.1.max(1) as isize;
            match key {
                Key::Mouse(m) => self.mouse(m),
                Key::PageUp => self.scroll(-page),
                Key::PageDown => self.scroll(page),
                _ => {}
            }
            match self.input.key(key) {
                Some(Done::Line(line)) => {
                    // What you send is shown, at the end.
                    self.top = None;
                    events.push(Event::Line(line));
                }
                Some(Done::Leave) => events.push(Event::Leave),
                Some(Done::CtrlO) => self.open_last(),
                Some(Done::PasteDropped) => {
                    events.push(Event::PasteDropped);
                    // What came with the paste is not typed either: the
                    // rest of this read, and what waits unread. A paste
                    // may hold an end mark of its own.
                    self.flush_input();
                    break;
                }
                None => {}
            }
        }
        self.draw();
        Ok(events)
    }

    /// Readable when a signal came that [`Tui::signaled`] handles.
    pub fn signal_fd(&self) -> RawFd {
        self.signals
    }

    /// After a resize or a return from Ctrl-Z: draws all of it again.
    pub fn signaled(&mut self) -> Vec<Event> {
        let mut buf = [0u8; 64];
        // SAFETY: reads into a valid buffer; the pipe doesn't block.
        while unsafe { libc::read(self.signals, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        let size = size();
        let resized = size != (self.width, self.height);
        (self.width, self.height) = size;
        self.drawn.clear();
        self.draw();
        if resized {
            vec![Event::Resize]
        } else {
            Vec::new()
        }
    }

    /// A click opens or closes the fold whose line it is on, which stays
    /// where it is on the screen; the wheel scrolls.
    fn mouse(&mut self, m: Mouse) {
        match m.what {
            MouseDid::WheelUp => self.scroll(-WHEEL),
            MouseDid::WheelDown => self.scroll(WHEEL),
            MouseDid::Click => {
                let (top, shown) = self.shown;
                let row = usize::from(m.row);
                if row >= shown {
                    return;
                }
                let at = top + row;
                let Some(k) = self
                    .layout
                    .rows
                    .get(at)
                    .filter(|r| r.head)
                    .and_then(|r| r.fold)
                else {
                    return;
                };
                conversation().toggle(k);
                self.top = Some(top);
            }
        }
    }

    /// Ctrl-O: opens the last fold, or closes it, and shows its line.
    fn open_last(&mut self) {
        let Some(k) = conversation().last_fold() else {
            return;
        };
        conversation().toggle(k);
        self.lay_out();
        // Its line at the top, or the end if that is all there is below.
        self.top = self
            .layout
            .rows
            .iter()
            .position(|r| r.head && r.fold == Some(k));
    }

    /// Scrolls the conversation `by` rows, down when more than 0.
    fn scroll(&mut self, by: isize) {
        let (top, shown) = self.shown;
        let most = self.layout.rows.len().saturating_sub(shown);
        let at = self.top.unwrap_or(top).min(most);
        self.top = Some(at.saturating_add_signed(by).min(most));
    }

    /// Lays out what of the conversation changed.
    fn lay_out(&mut self) {
        conversation().lay_out(&mut self.layout, self.width);
    }

    /// Draws the screen: the conversation from the top, then an empty row,
    /// the box, the status line, and the menu while there is one. When the
    /// conversation is too long for the room above the box, the box is at
    /// the bottom, and the end of the conversation is shown, or where it
    /// was scrolled to. Only the rows that changed are written.
    fn draw(&mut self) {
        self.lay_out();
        let tail = Line::default();
        let view = View {
            tail: &tail,
            prompt: &self.prompt,
            prompt_style: self.prompt_style,
            input: &self.input,
            status: &self.status,
        };
        let live = draw::frame(&view, self.width, self.height);
        let room = self.height.saturating_sub(live.len());
        let most = self.layout.rows.len().saturating_sub(room);
        // Scrolled back to the end: it follows the end again.
        let top = match self.top {
            Some(t) if t < most => t,
            _ => {
                self.top = None;
                most
            }
        };
        let shown = (self.layout.rows.len() - top).min(room);
        self.shown = (top, shown);
        let conversation = self.layout.rows[top..top + shown].iter().map(|r| &r.cells);
        let screen: Vec<String> = conversation
            .chain(live.iter())
            .map(|row| draw::render(row, self.colors))
            .chain(std::iter::repeat(String::new()))
            .take(self.height)
            .collect();
        // Drawn at once where the terminal can, so it never shows half.
        let mut out = String::from("\x1b[?2026h");
        for (y, row) in screen.iter().enumerate() {
            if self.drawn.get(y) != Some(row) {
                let _ = write!(out, "\x1b[{};1H{row}\x1b[K", y + 1);
            }
        }
        out.push_str("\x1b[?2026l");
        self.drawn = screen;
        guarded(out.as_bytes());
    }
}

/// Writes `bytes`, but not once the terminal is given back, nor while it
/// is: a signal handler waits for the write to end.
fn guarded(bytes: &[u8]) {
    if STATE.compare_exchange(ON, DRAWING, SeqCst, SeqCst).is_ok() {
        write_all(bytes);
        let _ = STATE.compare_exchange(DRAWING, ON, SeqCst, SeqCst);
    }
}

impl Drop for Tui {
    /// Gives the terminal back, with the conversation on its screen.
    fn drop(&mut self) {
        restore_and_print();
    }
}

/// The terminal's mode.
fn mode() -> io::Result<libc::termios> {
    let mut term = std::mem::MaybeUninit::uninit();
    // SAFETY: tcgetattr fills `term` when it returns 0.
    if unsafe { libc::tcgetattr(IN, term.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: filled just above.
    Ok(unsafe { term.assume_init() })
}

/// The window's width and height; 80 by 24 when the terminal doesn't say.
fn size() -> (usize, usize) {
    // SAFETY: a zeroed winsize is valid, and ioctl fills it.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes a winsize.
    unsafe { libc::ioctl(OUT, libc::TIOCGWINSZ, &mut ws) };
    let or = |n: u16, default: usize| if n == 0 { default } else { usize::from(n) };
    (or(ws.ws_col, 80), or(ws.ws_row, 24))
}

/// Writes all of `bytes` to stdout, without a lock: async-signal-safe. A
/// failed write is not worth stopping for.
fn write_all(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: writes from a valid buffer.
        let n = unsafe { libc::write(OUT, bytes.as_ptr().cast(), bytes.len()) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n <= 0 {
            return;
        }
        bytes = &bytes[n as usize..];
    }
}

/// Says a signal came, to whoever reads the pipe.
fn poke() {
    let fd = POKE.load(SeqCst);
    // SAFETY: writes one byte; the pipe doesn't block, and a full one is
    // already readable.
    unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
}

/// SIGTERM, SIGHUP, SIGQUIT: gives the terminal back, then dies of the
/// signal, as without the box.
extern "C" fn on_exit(signal: libc::c_int) {
    restore();
    // SAFETY: signal and raise are async-signal-safe.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

extern "C" fn on_resize(_: libc::c_int) {
    let errno = Errno::save();
    poke();
    errno.restore();
}

/// Ctrl-Z: gives the terminal back, then stops. `fg` goes on here, and
/// takes it again.
extern "C" fn on_stop(signal: libc::c_int) {
    let errno = Errno::save();
    let on = hold();
    if on {
        give();
    }
    // SAFETY: signal, sigprocmask, raise and sigaction are
    // async-signal-safe; the set is valid.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        // Stops here, until continued. Not at all if no shell can
        // continue it, as in an orphaned process group.
        libc::raise(signal);
    }
    let _ = install(signal, on_stop);
    if on {
        STATE.store(ON, SeqCst);
        take();
    }
    errno.restore();
}

/// Back from a stop, as after SIGSTOP: takes the terminal again.
extern "C" fn on_continue(_: libc::c_int) {
    let errno = Errno::save();
    take();
    errno.restore();
}

/// Takes the terminal again, if the box is on, and has the box drawn.
fn take() {
    if STATE.load(SeqCst) != OFF
        && let Some((_, raw)) = MODES.get()
    {
        // SAFETY: tcsetattr reads a valid termios.
        unsafe { libc::tcsetattr(IN, libc::TCSANOW, raw) };
        write_all(TAKE);
        poke();
    }
}

/// Sets `handler` for `signal`. Interrupted reads and writes go on.
fn install(signal: libc::c_int, handler: extern "C" fn(libc::c_int)) -> io::Result<()> {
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
fn pipe() -> io::Result<(RawFd, RawFd)> {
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

/// The `errno` a signal handler found, given back as it returns, so the
/// code it interrupted reads its own.
struct Errno(libc::c_int);

impl Errno {
    fn save() -> Errno {
        // SAFETY: the location of this thread's errno.
        Errno(unsafe { *errno() })
    }

    fn restore(self) {
        // SAFETY: as above.
        unsafe { *errno() = self.0 };
    }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
unsafe fn errno() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__error() }
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
unsafe fn errno() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__errno_location() }
}
