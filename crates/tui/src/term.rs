//! The part that touches the terminal: its mode, its size, the signals
//! that change them, and the writes.

use std::fmt::Write;
use std::io;
use std::os::fd::RawFd;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering::SeqCst};

use crate::Event;
use crate::draw::{self, Colors, Line, Row, Style, View};
use crate::input::{Command, Done, Input};
use crate::keys::Decoder;
use crate::viewer::{Fold, Logged, Then, Viewer};

const IN: RawFd = libc::STDIN_FILENO;
const OUT: RawFd = libc::STDOUT_FILENO;

/// Turns bracketed paste on and hides the terminal's cursor.
const TAKE: &[u8] = b"\x1b[?2004h\x1b[?25l";
/// From the top left of the box, where the cursor is kept: erases the box,
/// and gives back the look, the cursor and plain paste.
const GIVE: &[u8] = b"\x1b[?2026l\r\x1b[J\x1b[0m\x1b[?25h\x1b[?2004l";

/// Takes the whole screen for the viewer, with the mouse: its buttons and
/// its wheel, reported in the SGR form.
const ENTER_VIEW: &[u8] = b"\x1b[?1049h\x1b[?1000h\x1b[?1006h";
/// Gives the mouse and the screen back, and the cursor where it was.
const LEAVE_VIEW: &[u8] = b"\x1b[?1006l\x1b[?1000l\x1b[?1049l";

/// The viewer is open: the terminal shows it, and the mouse is ours.
static VIEWING: AtomicBool = AtomicBool::new(false);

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
    if VIEWING.load(SeqCst) {
        write_all(LEAVE_VIEW);
    }
    write_all(GIVE);
    if let Some((saved, _)) = MODES.get() {
        // SAFETY: tcsetattr reads a valid termios.
        unsafe { libc::tcsetattr(IN, libc::TCSANOW, saved) };
    }
}

/// The box, on stdin and stdout, which are a terminal.
pub struct Tui {
    colors: Colors,
    input: Input,
    keys: Decoder,
    prompt: String,
    prompt_style: Style,
    status: String,
    /// What was printed after the last newline.
    tail: Line,
    /// What was printed above the box, for the viewer, and where in it
    /// the line not ended yet starts.
    log: Vec<Logged>,
    log_line: usize,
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
        let (width, height) = size();
        let mut tui = Tui {
            colors,
            input: Input::default(),
            keys: Decoder::default(),
            prompt: "❯ ".into(),
            prompt_style: Style::Plain,
            status: String::new(),
            tail: Line::default(),
            log: Vec::new(),
            log_line: 0,
            width,
            height,
            signals,
        };
        tui.draw("");
        Ok(tui)
    }

    /// Prints `text` above the box, for good, a column in. A line not
    /// ended yet waits just above the box for the rest. One too long for
    /// the screen is broken between words, and its other rows start under
    /// its first word; of those, the full ones go up.
    pub fn print(&mut self, style: Style, text: &str) {
        let mut done = Vec::new();
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            done.extend(self.tail.push(style, part, self.width));
            self.log_text(style, part);
            if parts.peek().is_some() {
                done.extend(self.tail.end(self.width));
                self.log_end(Logged::End);
            }
        }
        self.draw(&self.rendered(&done));
    }

    /// Logs `text`, with what came just before if it looks the same.
    fn log_text(&mut self, style: Style, text: &str) {
        if text.is_empty() {
            return;
        }
        let in_line = self.log.len() > self.log_line;
        match self.log.last_mut() {
            Some(Logged::Text(last, t)) if *last == style && in_line => t.push_str(text),
            _ => self.log.push(Logged::Text(style, text.to_string())),
        }
    }

    /// Logs what ends a line.
    fn log_end(&mut self, logged: Logged) {
        self.log.push(logged);
        self.log_line = self.log.len();
    }

    /// Says that the line not ended yet is fold `k`'s: the viewer shows
    /// the fold in its place.
    pub fn fold_line(&mut self, k: usize) {
        self.log.truncate(self.log_line);
        self.log.push(Logged::Fold(k));
    }

    /// Puts `text`, which has no newline, in place of the line not ended
    /// yet: a line that changes, as a count. What of that line went up
    /// already stays.
    pub fn replace_line(&mut self, style: Style, text: &str) {
        self.tail = Line::default();
        self.log.truncate(self.log_line);
        self.print(style, text);
    }

    /// Prints `text`, which has no newline, as the start of a line: the
    /// other rows of the line start under what comes after it.
    pub fn lead(&mut self, style: Style, text: &str) {
        self.print(style, text);
        self.tail.lead();
        self.log.push(Logged::Lead);
    }

    /// Prints `text` on a line of its own, in the title's colours.
    pub fn title(&mut self, text: &str) {
        let mut done = Vec::new();
        for (style, c) in draw::gradient(text) {
            done.extend(self.tail.push(style, &c, self.width));
        }
        done.extend(self.tail.end(self.width));
        self.log_end(Logged::Title(text.to_string()));
        self.draw(&self.rendered(&done));
    }

    /// Prints `rows`, a name and what it means each, in a frame with a
    /// title. A line not ended yet ends first.
    pub fn table(&mut self, title: &str, rows: &[(&str, &str)]) {
        let mut done = Vec::new();
        if !self.tail.is_empty() {
            done.extend(self.tail.end(self.width));
        }
        done.extend(draw::table(title, rows, self.width));
        let owned = rows.iter().map(|(a, b)| (a.to_string(), b.to_string()));
        self.log_end(Logged::Table(title.to_string(), owned.collect()));
        self.draw(&self.rendered(&done));
    }

    /// Whether nothing waits above the box for the rest of its line.
    pub fn at_line_start(&self) -> bool {
        self.tail.is_empty()
    }

    /// `rows` as the bytes that print them for good.
    fn rendered(&self, rows: &[Row]) -> String {
        rows.iter()
            .map(|row| format!("{}\r\n", draw::render(row, self.colors)))
            .collect()
    }

    /// What the box starts with, `❯ ` at first.
    pub fn set_prompt(&mut self, prompt: &str, style: Style) {
        self.prompt = prompt.into();
        self.prompt_style = style;
        self.draw("");
    }

    /// Sets the status line. Nothing is drawn if it already says so.
    pub fn set_status(&mut self, status: &str) {
        if self.status != status {
            self.status = status.into();
            self.draw("");
        }
    }

    /// Offers `commands` in a menu under the status line, while what you
    /// type starts one.
    pub fn set_commands(&mut self, commands: &'static [Command]) {
        self.input.set_commands(commands);
        self.draw("");
    }

    /// Puts `text` in the box, with the cursor at its end.
    pub fn set_text(&mut self, text: &str) {
        self.input.set(text);
        self.draw("");
    }

    /// Whether only what is typed goes in the box: a paste is dropped, and
    /// said as [`Event::PasteDropped`], and Up and Down bring nothing back.
    /// So is what one read holds after a paste, or before an end mark that
    /// no paste opened. What the box holds waits meanwhile, and comes back
    /// as it was.
    pub fn only_typed(&mut self, on: bool) {
        self.input.only_typed(on);
        self.draw("");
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
            match self.input.key(key) {
                Some(Done::Line(line)) => events.push(Event::Line(line)),
                Some(Done::Leave) => events.push(Event::Leave),
                Some(Done::CtrlO) => events.push(Event::CtrlO),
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
        self.draw("");
        Ok(events)
    }

    /// Readable when a signal came that [`Tui::signaled`] handles.
    pub fn signal_fd(&self) -> RawFd {
        self.signals
    }

    /// After a resize or a return from Ctrl-Z: draws the box again.
    pub fn signaled(&mut self) -> Vec<Event> {
        let mut buf = [0u8; 64];
        // SAFETY: reads into a valid buffer; the pipe doesn't block.
        while unsafe { libc::read(self.signals, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        let size = size();
        let resized = size != (self.width, self.height);
        (self.width, self.height) = size;
        self.draw("");
        if resized {
            vec![Event::Resize]
        } else {
            Vec::new()
        }
    }

    /// Writes `done`, what is printed for good, then the box under it,
    /// and puts the cursor back at the box's top left.
    fn draw(&mut self, done: &str) {
        let view = View {
            tail: &self.tail,
            prompt: &self.prompt,
            prompt_style: self.prompt_style,
            input: &self.input,
            status: &self.status,
        };
        let rows = draw::frame(&view, self.width, self.height);
        // Drawn at once where the terminal can, so it never shows half.
        let mut out = String::from("\x1b[?2026h\r\x1b[J");
        out.push_str(done);
        for (k, row) in rows.iter().enumerate() {
            if k > 0 {
                out.push_str("\r\n");
            }
            out.push_str(&draw::render(row, self.colors));
        }
        out.push('\r');
        if rows.len() > 1 {
            let _ = write!(out, "\x1b[{}A", rows.len() - 1);
        }
        out.push_str("\x1b[?2026l");
        guarded(out.as_bytes());
    }

    /// Shows what was printed above the box in the full-screen viewer,
    /// with `folds` where [`Tui::fold_line`] said, until you close it, then
    /// draws the box again as it was. The mouse is ours only meanwhile.
    pub fn view(&mut self, title: &str, folds: Vec<Fold>) -> io::Result<()> {
        let mut viewer = Viewer::new(title, self.log.clone(), folds);
        VIEWING.store(true, SeqCst);
        guarded(ENTER_VIEW);
        let result = self.run_viewer(&mut viewer);
        VIEWING.store(false, SeqCst);
        guarded(LEAVE_VIEW);
        self.draw("");
        result
    }

    fn run_viewer(&mut self, viewer: &mut Viewer) -> io::Result<()> {
        let backend = Whole(ratatui::backend::CrosstermBackend::new(Frames::default()));
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.clear()?;
        let mut buf = [0u8; 4096];
        loop {
            terminal.draw(|f| viewer.render(f, self.colors))?;
            let mut fds = [IN, self.signals].map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            // SAFETY: two valid pollfds.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if fds[1].revents != 0 {
                // A resize, or a return from Ctrl-Z: all of it again.
                // SAFETY: reads into a valid buffer; the pipe doesn't block.
                while unsafe { libc::read(self.signals, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
                (self.width, self.height) = size();
                terminal.clear()?;
            }
            if fds[0].revents == 0 {
                continue;
            }
            // SAFETY: reads into a valid buffer.
            let n = unsafe { libc::read(IN, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                    _ => return Err(e),
                }
            }
            let bytes = &buf[..n as usize];
            // Escape alone, as one read holds it, is the key itself: no
            // sequence starts with it.
            if n == 0 || bytes == b"\x1b" {
                return Ok(());
            }
            for key in self.keys.feed(bytes) {
                if viewer.key(&key) == Then::Close {
                    return Ok(());
                }
            }
        }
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

/// The viewer's backend: crossterm's, which only writes, but for the
/// cursor's position. Crossterm would ask the terminal for it and read the
/// answer from stdin, around our own reads; on the whole screen it is the
/// top left, which ratatui only needs to put it back after a clear.
struct Whole(ratatui::backend::CrosstermBackend<Frames>);

impl ratatui::backend::Backend for Whole {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.0.draw(content)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.0.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.0.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
        Ok(ratatui::layout::Position::ORIGIN)
    }

    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        position: P,
    ) -> io::Result<()> {
        self.0.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.0.clear()
    }

    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> io::Result<()> {
        self.0.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<ratatui::layout::Size> {
        self.0.size()
    }

    fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
        self.0.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        ratatui::backend::Backend::flush(&mut self.0)
    }
}

/// Where ratatui writes a frame: it is kept, and written at once, guarded,
/// when ratatui flushes.
#[derive(Default)]
struct Frames(Vec<u8>);

impl io::Write for Frames {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        guarded(&self.0);
        self.0.clear();
        Ok(())
    }
}

impl Drop for Tui {
    /// Leaves a line not ended yet above, and gives the terminal back.
    fn drop(&mut self) {
        if !self.tail.is_empty() {
            let done = self.tail.end(self.width);
            self.draw(&self.rendered(&done));
        }
        restore();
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
        if VIEWING.load(SeqCst) {
            write_all(ENTER_VIEW);
        }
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
