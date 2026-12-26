//! The part that touches the terminal: its mode, its size, the signals
//! that change them, and the writes.

use std::fmt::Write;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::Event;
use crate::ask::{Asking, Did, Question};
use crate::buffer;
use crate::draw::{self, Colors, Grid, Style, View};
use crate::input::{Command, Done, Input};
use crate::keys::{Decoder, Key, Mouse, MouseDid};
use crate::screen::screen;
use crate::select::{self, Selection};
use crate::signal::{drain, install, pipe, ring};
use crate::transcript::{Fold, Layout, Logged, Print, Transcript};

const IN: RawFd = libc::STDIN_FILENO;
const OUT: RawFd = libc::STDOUT_FILENO;

/// Takes the whole screen, a screen of its own, cleared, with lines that
/// don't wrap at the edge; takes the mouse, its buttons, its moves while
/// one is down and its wheel, reported in the SGR form; turns bracketed paste on and hides the
/// terminal's cursor.
const TAKE: &[u8] = b"\x1b[?1049h\x1b[?7l\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?25l\x1b[H\x1b[J";
/// Gives all of that back: the look, the mouse, the screen as it was, with
/// the cursor where it was, the cursor and plain paste.
const GIVE: &[u8] =
    b"\x1b[?2026l\x1b[0m\x1b[?1006l\x1b[?1002l\x1b[?7h\x1b[?1049l\x1b[?25h\x1b[?2004l";

/// The same between two programs that show one screen, one after the other:
/// what is on it stays until the next draws over it.
const TAKE_ON: &[u8] = b"\x1b[?7l\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?25l";
const GIVE_ON: &[u8] = b"\x1b[?2026l\x1b[0m";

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
/// The program that started this one, if it is on the screen that program
/// had, which takes it back after; or 0.
static WITHIN: AtomicI32 = AtomicI32::new(0);
/// The write end of the pipe that says a signal came.
static POKE: AtomicI32 = AtomicI32::new(-1);

/// Gives the terminal back: leaves the whole screen, shows the cursor, turns
/// bracketed paste off and sets the mode it had. Returns whether the box
/// was there; once it is gone, this does nothing, and no frame is drawn
/// again. Async-signal-safe: it only writes, sleeps and calls tcsetattr,
/// so a signal handler may call it.
pub fn restore() -> bool {
    if !hold() {
        return false;
    }
    if within() {
        write_all(GIVE_ON);
        mode_before();
    } else {
        give();
    }
    true
}

/// Whether the program that had the screen is there to take it back.
fn within() -> bool {
    let by = WITHIN.load(SeqCst);
    // SAFETY: getppid takes nothing, and is async-signal-safe.
    by != 0 && by == unsafe { libc::getppid() }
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
    mode_before();
}

/// Sets the mode the terminal had.
fn mode_before() {
    if let Some((saved, _)) = MODES.get() {
        // SAFETY: tcsetattr reads a valid termios.
        unsafe { libc::tcsetattr(IN, libc::TCSANOW, saved) };
    }
}

/// Gives the terminal back, as `restore` does, then prints the
/// conversation on the screen the terminal had, so that it stays in its
/// history. Returns whether the box was there. Not for a signal handler:
/// it waits a little for the conversation, which a thread may hold.
///
/// On the screen of another program there is nothing to print it on.
pub fn restore_and_print() -> bool {
    if within() {
        return restore();
    }
    if !hold() {
        return false;
    }
    give();
    let mut out = String::new();
    {
        let t = conversation();
        for row in t.rows(size().0) {
            out.push_str(&draw::render(&row.cells, t.colors));
            out.push_str("\r\n");
        }
    }
    write_all(out.as_bytes());
    true
}

/// Takes the terminal: keys come one by one, not echoed, pastes are marked,
/// and the whole screen is ours. Whatever ends the program gives it back.
/// Returns what is readable when a signal came. Once in a process.
fn own() -> io::Result<RawFd> {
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
    write_all(if within() { TAKE_ON } else { TAKE });
    Ok(signals)
}

/// The terminal, once taken: what was typed on it, and what it shows.
struct Terminal {
    colors: Colors,
    keys: Decoder,
    /// Each row of the screen, as the bytes that drew it.
    drawn: Vec<String>,
    /// Readable when a signal came: a resize, or a return from Ctrl-Z.
    signals: RawFd,
}

impl Terminal {
    fn take(colors: Colors) -> io::Result<Terminal> {
        Ok(Terminal {
            colors,
            keys: Decoder::default(),
            drawn: Vec::new(),
            signals: own()?,
        })
    }

    /// Reads what stdin has, and returns the keys it makes, or `None` at
    /// the end of input.
    fn read(&mut self) -> io::Result<Option<Vec<Key>>> {
        let mut buf = [0u8; 4096];
        // SAFETY: reads into a valid buffer.
        let n = unsafe { libc::read(IN, buf.as_mut_ptr().cast(), buf.len()) };
        match n {
            0 => Ok(None),
            n if n > 0 => Ok(Some(self.keys.feed(&buf[..n as usize]))),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// After a signal: all of the screen is drawn again.
    fn signaled(&mut self) {
        drain(self.signals);
        self.drawn.clear();
    }

    /// Draws `screen`, each row as the bytes that draw it. Only those that
    /// changed are written.
    fn paint(&mut self, screen: Vec<String>) {
        let mut out = String::new();
        for (y, row) in screen.iter().enumerate() {
            if self.drawn.get(y) != Some(row) {
                // Erased first: after a row as wide as the screen the cursor
                // is still on its last column, which would be erased.
                let _ = write!(out, "\x1b[{};1H\x1b[K{row}", y + 1);
            }
        }
        self.drawn = screen;
        if !out.is_empty() {
            // Drawn at once where the terminal can, so it never shows half.
            guarded(format!("\x1b[?2026h{out}\x1b[?2026l").as_bytes());
        }
    }
}

/// The box, on stdin and stdout, which are a terminal: the whole screen,
/// with the conversation above the box, from the top down. What is printed
/// or set is seen once it is drawn: see [`Tui::draw`].
pub struct Tui {
    term: Terminal,
    input: Input,
    /// What goes on, just above the box, or nothing.
    doing: String,
    status: String,
    /// What is asked in place of the box, and on which row of the screen its
    /// first choice was last drawn.
    asking: Option<(Asking, usize)>,
    /// The choice the mouse went down on, while it is down.
    pressed_choice: Option<usize>,
    /// When the last key was pressed.
    last_key: Option<Instant>,
    /// The conversation's rows, as last laid out.
    layout: Layout,
    /// The first of its rows shown, when scrolled back; none when the end
    /// is shown, as it grows.
    top: Option<usize>,
    /// What the last drawing showed: the first of the conversation's rows,
    /// how many of them, and each row of the screen.
    shown: (usize, usize),
    /// Where on the conversation the mouse went down, while it is down.
    pressed: Option<(usize, usize)>,
    /// What the mouse selected, shown until the mouse goes down again, a
    /// key is pressed or the screen changes size.
    selection: Option<Selection>,
    /// Something may look other than as last drawn.
    changed: bool,
    width: usize,
    height: usize,
    /// The process group it was in before [`Tui::give_back`].
    group: libc::pid_t,
}

impl Tui {
    /// Takes the terminal: keys come one by one, not echoed, pastes are
    /// marked, and the box is drawn. Ctrl-C, Ctrl-Z and Ctrl-\ still send
    /// their signals. Once in a process.
    pub fn start(colors: Colors) -> io::Result<Tui> {
        Tui::take(colors)
    }

    /// The same on the screen of the program that started this one, which
    /// is in [`Panel::aside`]: it is drawn over, and stays until that
    /// program draws again.
    pub fn start_within(colors: Colors) -> io::Result<Tui> {
        // SAFETY: getppid takes nothing.
        WITHIN.store(unsafe { libc::getppid() }, SeqCst);
        Tui::take(colors)
    }

    fn take(colors: Colors) -> io::Result<Tui> {
        let term = Terminal::take(colors)?;
        *conversation() = Transcript::with(colors);
        let (width, height) = size();
        let mut tui = Tui {
            term,
            input: Input::default(),
            doing: String::new(),
            status: String::new(),
            asking: None,
            pressed_choice: None,
            last_key: None,
            layout: Layout::default(),
            top: None,
            shown: (0, 0),
            pressed: None,
            selection: None,
            changed: true,
            width,
            height,
            group: 0,
        };
        tui.draw();
        Ok(tui)
    }

    /// Sets what fold `k` shows: its line, and the rows it opens on.
    pub fn set_fold(&mut self, k: usize, fold: Fold) {
        conversation().set_fold(k, fold);
        self.changed = true;
    }

    /// Prints `text` on a line of its own, in the title's colours.
    pub fn title(&mut self, text: &str) {
        conversation().end(Logged::Title(text.to_string()));
        self.changed = true;
    }

    /// Sets what is said just above the box; an empty one takes no row.
    pub fn set_doing(&mut self, doing: &str) {
        if self.doing != doing {
            self.doing = doing.into();
            self.changed = true;
        }
    }

    /// Sets the status line.
    pub fn set_status(&mut self, status: &str) {
        if self.status != status {
            self.status = status.into();
            self.changed = true;
        }
    }

    /// Offers `commands` in a menu under the status line, while what you
    /// type starts one.
    pub fn set_commands(&mut self, commands: &'static [Command]) {
        self.input.set_commands(commands);
        self.changed = true;
    }

    /// Empties the conversation above the box, its folds too, and
    /// shows its end again.
    pub fn clear(&mut self) {
        *conversation() = Transcript::with(self.term.colors);
        self.layout = Layout::default();
        self.top = None;
        self.pressed = None;
        self.selection = None;
        self.changed = true;
    }

    /// Puts `text` in the box, with the cursor at its end.
    pub fn set_text(&mut self, text: &str) {
        self.input.set(text);
        self.changed = true;
    }

    /// Whether only what is typed goes in the box: a paste is dropped, and
    /// said as [`Event::PasteDropped`], and Up and Down bring nothing back.
    /// So is what one read holds after a paste, or before an end mark that
    /// no paste opened. What the box holds waits meanwhile, and comes back
    /// as it was.
    pub fn only_typed(&mut self, on: bool) {
        self.input.only_typed(on);
        self.changed = true;
    }

    /// Asks `question` in place of the box, until [`Event::Chose`] says the
    /// answer or [`Tui::unask`] takes it back. What is in the box waits, and
    /// nothing typed before answers.
    pub fn ask(&mut self, question: Question) {
        self.flush_input();
        // With something in the box, you may be typing it.
        let typing = self.last_key.filter(|_| !self.input.text().is_empty());
        self.only_typed(true);
        self.asking = Some((Asking::new(question, typing), 0));
        self.pressed_choice = None;
    }

    /// The box is there again, as it was, if something was asked.
    pub fn unask(&mut self) {
        if self.asking.take().is_some() {
            self.only_typed(false);
        }
    }

    /// Sets the note in the border of what is asked.
    pub fn set_note(&mut self, note: &str) {
        if let Some((asking, _)) = &mut self.asking {
            self.changed |= asking.set_note(note);
        }
    }

    /// Drops what was typed and not read yet, and a key or paste half
    /// read, with its rest when that comes. What is in the box stays.
    pub fn flush_input(&mut self) {
        if STATE.load(SeqCst) == OFF {
            // What is typed is for the program that has the terminal.
            return;
        }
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
            self.term.keys.feed(&buf[..n as usize]);
        }
        self.term.keys.clear();
    }

    /// Reads what stdin has, once it is readable, and returns what you did.
    pub fn read(&mut self) -> io::Result<Vec<Event>> {
        let mut keys = match self.term.read() {
            Ok(Some(keys)) => keys,
            Ok(None) => return Ok(vec![Event::Leave]),
            Err(e) => {
                return match e.kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => Ok(Vec::new()),
                    _ => Err(e),
                };
            }
        };
        let pasted = self.input.pasted(&keys);
        let mut events = Vec::new();
        if self.asking.is_some() {
            if self.term.keys.escape() {
                keys.push(Key::Escape);
            }
            self.answer(&keys[pasted..], &mut events);
            self.changed = true;
            self.draw();
            return Ok(events);
        }
        if keys.iter().any(|key| !matches!(key, Key::Mouse(_))) {
            self.last_key = Some(Instant::now());
        }
        for key in keys.into_iter().skip(pasted) {
            // The mouse and the page keys move the conversation.
            let page = self.shown.1.max(1) as isize;
            match key {
                Key::Mouse(m) => {
                    self.mouse(m);
                    continue;
                }
                Key::PageUp => {
                    self.scroll(-page);
                    continue;
                }
                Key::PageDown => {
                    self.scroll(page);
                    continue;
                }
                _ => (self.pressed, self.selection) = (None, None),
            }
            match self.input.key(key) {
                Some(Done::Line(line)) => {
                    // What you send is shown, at the end.
                    self.top = None;
                    events.push(Event::Line(line));
                }
                Some(Done::Leave) => events.push(Event::Leave),
                Some(Done::Back) => events.push(Event::Back),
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
        self.changed = true;
        self.draw();
        Ok(events)
    }

    /// Takes the `keys` of one read while something is asked. Once they
    /// answer it, the rest of them is dropped.
    fn answer(&mut self, keys: &[Key], events: &mut Vec<Event>) {
        let mut rest = Vec::new();
        for key in keys {
            let Some((asking, _)) = &mut self.asking else {
                return;
            };
            match key {
                Key::Paste(_) | Key::PasteEnd => {
                    events.push(Event::PasteDropped);
                    // What came with the paste is not typed either.
                    self.flush_input();
                    return;
                }
                Key::CtrlD => events.push(Event::Leave),
                Key::CtrlO => {
                    if !asking.toggle() {
                        self.open_last();
                    }
                }
                Key::PageUp | Key::PageDown => {
                    let by = if *key == Key::PageUp { -1 } else { 1 };
                    if !asking.scroll(by, true) {
                        self.scroll(by * self.shown.1.max(1) as isize);
                    }
                }
                Key::Mouse(m) => {
                    if let Some(k) = self.mouse_at_ask(*m) {
                        events.push(self.answered(k));
                    }
                }
                key => rest.push(key.clone()),
            }
        }
        if let Some((asking, _)) = &mut self.asking {
            match asking.keys(&rest, Instant::now()) {
                Did::Chose(k) => events.push(self.answered(k)),
                Did::Back => events.push(Event::Back),
                Did::Nothing => {}
            }
        }
    }

    /// Choice `k` is the answer. What comes of it is shown, at the end.
    fn answered(&mut self, k: usize) -> Event {
        self.unask();
        self.top = None;
        Event::Chose(k)
    }

    /// The mouse while something is asked: a click on a choice is the
    /// answer, the wheel scrolls what is asked about once that is open, and
    /// the rest is as without it.
    fn mouse_at_ask(&mut self, m: Mouse) -> Option<usize> {
        let (asking, first) = self.asking.as_mut()?;
        let row = usize::from(m.row).checked_sub(*first);
        let on = row.and_then(|k| asking.choice(k));
        match m.what {
            MouseDid::WheelUp if asking.scroll(-WHEEL, false) => return None,
            MouseDid::WheelDown if asking.scroll(WHEEL, false) => return None,
            MouseDid::Press => self.pressed_choice = on,
            MouseDid::Release => {
                let pressed = self.pressed_choice.take();
                if pressed.is_some() {
                    return on.filter(|_| on == pressed);
                }
            }
            _ => {}
        }
        self.mouse(m);
        None
    }

    /// Readable when a signal came that [`Tui::signaled`] handles.
    pub fn signal_fd(&self) -> RawFd {
        self.term.signals
    }

    /// After a resize or a return from Ctrl-Z: draws all of it again.
    pub fn signaled(&mut self) {
        self.term.signaled();
        let size = size();
        if size != (self.width, self.height) {
            (self.pressed, self.selection) = (None, None);
        }
        (self.width, self.height) = size;
        self.changed = true;
        self.draw();
    }

    /// Gives the terminal back to the program that started this one, as its
    /// end would, until [`Tui::take_again`]. Nothing is drawn or read
    /// meanwhile, and what you print or ask is seen after. Ctrl-C and Ctrl-Z
    /// don't reach this program then: it is in a process group of its own.
    pub fn give_back(&mut self) {
        restore();
        // SAFETY: neither takes a pointer.
        unsafe {
            self.group = libc::getpgrp();
            libc::setpgid(0, 0);
        }
    }

    /// Takes the terminal again, after [`Tui::give_back`], once the other
    /// program is in [`Panel::aside`]. Nothing typed before answers what is
    /// asked.
    pub fn take_again(&mut self) {
        // First: in the background it may not set the terminal's mode.
        // SAFETY: setpgid takes no pointer. The other program is in the group.
        unsafe { libc::setpgid(0, self.group) };
        take_on();
        if self.asking.is_some() {
            self.flush_input();
        }
        self.signaled();
    }

    /// A drag selects what it goes over, and its text is put on the
    /// clipboard when the button goes up. A click opens or closes the fold
    /// whose line it is on, which stays where it is on the screen. The
    /// wheel scrolls.
    fn mouse(&mut self, m: Mouse) {
        let (top, shown) = self.shown;
        // Where on the conversation it is: on its last row shown if below.
        let at = |row: u16| {
            let last = shown.checked_sub(1)?;
            Some((top + usize::from(row).min(last), usize::from(m.col)))
        };
        match m.what {
            MouseDid::WheelUp => self.scroll(-WHEEL),
            MouseDid::WheelDown => self.scroll(WHEEL),
            MouseDid::Press => {
                self.selection = None;
                self.pressed = (usize::from(m.row) < shown).then(|| at(m.row)).flatten();
            }
            MouseDid::Drag => {
                if let (Some(from), Some(to)) = (self.pressed, at(m.row)) {
                    let margin = draw::margin(self.width);
                    self.selection = Some(Selection { from, to, margin });
                }
            }
            MouseDid::Release => {
                let Some(from) = self.pressed.take() else {
                    return;
                };
                match self.selection.filter(Selection::moved) {
                    Some(s) => {
                        let text = s.text(self.layout.rows.iter().map(|r| &r.cells));
                        guarded(select::clipboard(&text).as_bytes());
                    }
                    None => self.click(from.0),
                }
            }
        }
    }

    /// A click on row `at` of the conversation: on a fold's line, it opens
    /// or closes it.
    fn click(&mut self, at: usize) {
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
        self.top = Some(self.shown.0);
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
        let changed = conversation().lay_out(&mut self.layout, self.width);
        // What was selected may be other text now: it is selected no more.
        let reaches = |s: &Selection| s.from.0.max(s.to.0) >= changed;
        if self.selection.as_ref().is_some_and(reaches)
            || self.pressed.is_some_and(|p| p.0 >= changed)
        {
            (self.pressed, self.selection) = (None, None);
        }
    }

    /// Draws the screen, if something changed since: the conversation from
    /// the top, then an empty row, what goes on, the box, the status line,
    /// and the menu while there is one, as [`screen`] lays them out. Only the rows that
    /// changed are written. What is printed or set is not seen until then,
    /// or until [`Tui::read`] or [`Tui::signaled`], which draw: so draw
    /// before you wait for anything.
    pub fn draw(&mut self) {
        if STATE.load(SeqCst) == OFF || !std::mem::take(&mut self.changed) {
            return;
        }
        self.lay_out();
        let (live, first) = match &mut self.asking {
            Some((asking, _)) => asking.draw(self.width, self.height),
            None => {
                let view = View {
                    prompt: "❯ ",
                    prompt_style: Style::Plain,
                    input: &self.input,
                    doing: &self.doing,
                    status: &self.status,
                };
                (draw::frame(&view, self.width, self.height), 0)
            }
        };
        let shown = screen(
            &self.layout.rows,
            self.top,
            self.selection.as_ref(),
            live,
            self.height,
        );
        (self.top, self.shown) = (shown.top, shown.shown);
        if let Some((_, at)) = &mut self.asking {
            *at = shown.shown.1 + first;
        }
        let rows = shown.rows.iter();
        let rows = rows
            .map(|row| draw::render(row, self.term.colors))
            .collect();
        self.term.paint(rows);
    }
}

impl Print for Tui {
    fn print(&mut self, style: Style, text: &str) {
        conversation().print(style, text);
        self.changed = true;
    }

    fn lead(&mut self, style: Style, text: &str) {
        Print::lead(&mut *conversation(), style, text);
        self.changed = true;
    }

    fn rule(&mut self, style: Style) {
        Print::rule(&mut *conversation(), style);
        self.changed = true;
    }

    fn grid(&mut self, grid: Grid) {
        conversation().grid(grid);
        self.changed = true;
    }

    fn table(&mut self, title: &str, rows: &[(&str, &str)]) {
        conversation().table(title, rows);
        self.changed = true;
    }

    fn fold_line(&mut self, k: usize, fold: Fold) {
        Print::fold_line(&mut *conversation(), k, fold);
        self.changed = true;
    }

    fn at_line_start(&self) -> bool {
        Print::at_line_start(&*conversation())
    }
}

/// The whole screen, for a program that draws all of it and has no box.
/// When it ends, the terminal is as it was, with nothing printed on it.
pub struct Panel {
    term: Terminal,
}

impl Panel {
    /// Takes the terminal, as [`Tui::start`] does. Ctrl-C ends the
    /// program. Once in a process.
    pub fn start(colors: Colors) -> io::Result<Panel> {
        let panel = Panel {
            term: Terminal::take(colors)?,
        };
        install(libc::SIGINT, on_exit)?;
        Ok(panel)
    }

    /// Draws the whole screen: what `render` puts in the buffer.
    pub fn draw(&mut self, render: impl FnOnce(&mut Buffer)) {
        let (width, height) = size();
        let side = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
        let mut buffer = Buffer::empty(Rect::new(0, 0, side(width), side(height)));
        render(&mut buffer);
        self.term.paint(buffer::render(&buffer, self.term.colors));
    }

    /// Leaves the screen as it is while `run` runs a program that draws on
    /// it with [`Tui::start_within`], and has it again after. A Ctrl-C
    /// meanwhile is for that program: it does not end this one.
    pub fn aside<T>(&mut self, run: impl FnOnce() -> T) -> io::Result<T> {
        // Handled, and not ignored: the program would ignore them too.
        for signal in [libc::SIGINT, libc::SIGQUIT] {
            install(signal, on_nothing)?;
        }
        hold();
        let done = run();
        for signal in [libc::SIGINT, libc::SIGQUIT] {
            install(signal, on_exit)?;
        }
        take_on();
        self.term.drawn.clear();
        Ok(done)
    }

    /// Tells the terminal to put `text` on the clipboard.
    pub fn copy(&self, text: &str) {
        guarded(select::clipboard(text).as_bytes());
    }

    /// Waits for you, and returns the keys you pressed: none when the
    /// screen has to be drawn again, at its new size, or after `ms`
    /// milliseconds, if that is said. The end of input is Ctrl-D.
    pub fn wait(&mut self, ms: Option<i32>) -> io::Result<Vec<Key>> {
        let poll = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [poll(IN), poll(self.term.signals)];
        // SAFETY: valid pollfds, as many as it is told.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, ms.unwrap_or(-1)) };
        if ready < 0 {
            let e = io::Error::last_os_error();
            return match e.kind() {
                io::ErrorKind::Interrupted => Ok(Vec::new()),
                _ => Err(e),
            };
        }
        if ready == 0 {
            return Ok(Vec::new());
        }
        if fds[1].revents != 0 {
            self.term.signaled();
            return Ok(Vec::new());
        }
        let Some(mut keys) = self.term.read()? else {
            return Ok(vec![Key::CtrlD]);
        };
        if self.term.keys.escape() {
            keys.push(Key::Escape);
        }
        Ok(keys)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        restore();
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
    ring(POKE.load(SeqCst));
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

extern "C" fn on_nothing(_: libc::c_int) {}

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

/// Takes the terminal from the other program that shows the same screen.
fn take_on() {
    STATE.store(ON, SeqCst);
    if let Some((_, raw)) = MODES.get() {
        // SAFETY: tcsetattr reads a valid termios.
        unsafe { libc::tcsetattr(IN, libc::TCSANOW, raw) };
    }
    write_all(TAKE_ON);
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
