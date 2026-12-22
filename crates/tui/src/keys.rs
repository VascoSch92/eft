//! The bytes a terminal sends, as keys.

/// A key, or a paste. Keys the box has no use for are not made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    /// Text pasted at once, with its line ends as `\n`. Empty for a paste
    /// that [`Decoder::clear`] cut in two: its text is dropped.
    Paste(String),
    /// The end mark of a paste, with no paste open: what came before it
    /// was the rest of a paste that held an end mark of its own.
    PasteEnd,
    Enter,
    Tab,
    /// Ctrl-J or Alt-Enter: starts a new line, and sends nothing.
    Newline,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    /// Home or Ctrl-A.
    Home,
    /// End or Ctrl-E.
    End,
    /// Ctrl-U: deletes from the start of the line to the cursor.
    DeleteToStart,
    /// Ctrl-W: deletes the word before the cursor.
    DeleteWord,
    /// Ctrl-D.
    CtrlD,
    /// Ctrl-O.
    CtrlO,
    PageUp,
    PageDown,
    /// Escape alone. Only [`Decoder::escape`] makes it.
    Escape,
    /// A mouse button or the wheel, where the terminal reports them.
    Mouse(Mouse),
}

/// What the mouse did, and where: the column and the row from the top
/// left, from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mouse {
    pub what: MouseDid,
    pub col: u16,
    pub row: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseDid {
    /// The left button went down.
    Press,
    /// The mouse moved with the left button down.
    Drag,
    /// The left button went up.
    Release,
    WheelUp,
    WheelDown,
}

/// Where a bracketed paste ends; it starts with `ESC [ 200 ~`.
const PASTE_END: &[u8] = b"\x1b[201~";

/// Turns bytes into keys. A key cut in two by a read waits for the rest.
#[derive(Default)]
pub struct Decoder {
    /// Bytes not made into keys yet.
    pending: Vec<u8>,
    /// In a paste: what it holds so far.
    paste: Option<Vec<u8>>,
    /// The key or the paste that [`Decoder::clear`] cut in two is still on
    /// its way, and makes nothing.
    dropping: bool,
}

/// What the start of some bytes is.
enum Parsed {
    /// A key, or `None` for bytes that make no key, and how many bytes.
    Key(Option<Key>, usize),
    /// The start of a paste, and how many bytes.
    PasteStart(usize),
    /// Too few bytes to tell.
    Incomplete,
}

impl Decoder {
    /// The keys in `bytes`, with what was left from before.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.pending.extend_from_slice(bytes);
        let mut keys = Vec::new();
        let mut at = 0;
        loop {
            let rest = &self.pending[at..];
            if let Some(paste) = &mut self.paste {
                if let Some(k) = find(rest, PASTE_END) {
                    if !std::mem::take(&mut self.dropping) {
                        paste.extend_from_slice(&rest[..k]);
                    }
                    keys.push(Key::Paste(pasted(paste)));
                    self.paste = None;
                    at += k + PASTE_END.len();
                    continue;
                }
                // The end mark may be cut in two: its start waits.
                let keep = (1..PASTE_END.len())
                    .rev()
                    .find(|&n| rest.ends_with(&PASTE_END[..n]))
                    .unwrap_or(0);
                if !self.dropping {
                    paste.extend_from_slice(&rest[..rest.len() - keep]);
                }
                at += rest.len() - keep;
                break;
            }
            match parse(rest) {
                Parsed::Key(key, n) => {
                    if !std::mem::take(&mut self.dropping) {
                        keys.extend(key);
                    }
                    at += n;
                }
                Parsed::PasteStart(n) => {
                    self.paste = Some(Vec::new());
                    at += n;
                }
                Parsed::Incomplete => break,
            }
        }
        self.pending.drain(..at);
        keys
    }

    /// Whether what waits is an escape alone, which then waits no more. It
    /// is one if a read ends with it: a terminal sends a key at once.
    pub fn escape(&mut self) -> bool {
        let alone = self.paste.is_none() && self.pending == b"\x1b";
        if alone {
            self.pending.clear();
        }
        alone
    }

    /// Forgets what was not made into keys yet. A key cut in two makes
    /// nothing when its rest comes, and a paste cut in two an empty paste:
    /// the rest of a paste must not pass for what you type.
    pub fn clear(&mut self) {
        if let Some(paste) = &mut self.paste {
            paste.clear();
        }
        self.dropping = self.paste.is_some() || !self.pending.is_empty();
    }
}

/// What the start of `bytes` is.
fn parse(bytes: &[u8]) -> Parsed {
    let Some(&first) = bytes.first() else {
        return Parsed::Incomplete;
    };
    let key = |key: Key| Parsed::Key(Some(key), 1);
    match first {
        0x1b => escape(bytes),
        b'\r' => key(Key::Enter),
        // Ctrl-J. Enter is `\r`: the box's mode keeps the two apart.
        b'\n' => key(Key::Newline),
        b'\t' => key(Key::Tab),
        0x7f | 0x08 => key(Key::Backspace),
        0x01 => key(Key::Home),
        0x05 => key(Key::End),
        0x15 => key(Key::DeleteToStart),
        0x17 => key(Key::DeleteWord),
        0x04 => key(Key::CtrlD),
        0x0f => key(Key::CtrlO),
        0x00..=0x1f => Parsed::Key(None, 1),
        0x20..=0x7e => key(Key::Char(char::from(first))),
        _ => utf8(bytes),
    }
}

/// An escape sequence: a few keys, the start of a paste, or nothing.
fn escape(bytes: &[u8]) -> Parsed {
    match bytes.get(1) {
        None => Parsed::Incomplete,
        Some(b'[') => {
            // Parameters, then intermediates, then the final byte.
            let mut k = 2;
            while let Some(&b) = bytes.get(k) {
                match b {
                    0x20..=0x3f => k += 1,
                    0x40..=0x7e => {
                        let params = &bytes[2..k];
                        return csi(params, b, k + 1);
                    }
                    // Broken: drop what came before this byte.
                    _ => return Parsed::Key(None, k),
                }
            }
            Parsed::Incomplete
        }
        Some(b'O') => match bytes.get(2) {
            None => Parsed::Incomplete,
            Some(b) => {
                let key = match b {
                    b'A' => Some(Key::Up),
                    b'B' => Some(Key::Down),
                    b'C' => Some(Key::Right),
                    b'D' => Some(Key::Left),
                    b'H' => Some(Key::Home),
                    b'F' => Some(Key::End),
                    _ => None,
                };
                Parsed::Key(key, 3)
            }
        },
        // Alt-Enter, where Alt sends an escape first.
        Some(b'\r' | b'\n') => Parsed::Key(Some(Key::Newline), 2),
        // Escape alone, or Alt with another key: the escape is dropped.
        Some(_) => Parsed::Key(None, 1),
    }
}

/// A mouse report in the SGR form: `button;column;row`, from 1, then `M`
/// for a press or `m` for a release. Only the left button and the wheel
/// make a key; another button makes none.
fn mouse(params: &[u8], last: u8) -> Option<Key> {
    let text = std::str::from_utf8(params).ok()?;
    let mut parts = text.split(';').map(|p| p.parse::<u16>().ok());
    let (button, col, row) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() {
        return None;
    }
    // Shift, Alt and Ctrl add 4, 8 and 16: they don't change what it is.
    // A move adds 32.
    let what = match (button & !(4 | 8 | 16), last) {
        (0, b'M') => MouseDid::Press,
        (32, b'M') => MouseDid::Drag,
        (0, b'm') => MouseDid::Release,
        (64, b'M') => MouseDid::WheelUp,
        (65, b'M') => MouseDid::WheelDown,
        _ => return None,
    };
    Some(Key::Mouse(Mouse {
        what,
        col: col.checked_sub(1)?,
        row: row.checked_sub(1)?,
    }))
}

/// A control sequence, `n` bytes long.
fn csi(params: &[u8], last: u8, n: usize) -> Parsed {
    if let Some(sgr) = params.strip_prefix(b"<") {
        return Parsed::Key(mouse(sgr, last), n);
    }
    // Modifiers come after a `;`: Ctrl-Right is still Right.
    let first = params.split(|&b| b == b';').next().unwrap_or(&[]);
    let key = match (last, first) {
        (b'A', _) => Some(Key::Up),
        (b'B', _) => Some(Key::Down),
        (b'C', _) => Some(Key::Right),
        (b'D', _) => Some(Key::Left),
        (b'H', _) => Some(Key::Home),
        (b'F', _) => Some(Key::End),
        (b'~', b"1" | b"7") => Some(Key::Home),
        (b'~', b"4" | b"8") => Some(Key::End),
        (b'~', b"3") => Some(Key::Delete),
        (b'~', b"5") => Some(Key::PageUp),
        (b'~', b"6") => Some(Key::PageDown),
        (b'~', b"200") => return Parsed::PasteStart(n),
        (b'~', b"201") => Some(Key::PasteEnd),
        _ => None,
    };
    Parsed::Key(key, n)
}

/// A character in UTF-8, or nothing for bytes that are not one.
fn utf8(bytes: &[u8]) -> Parsed {
    let len = match bytes[0] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Parsed::Key(None, 1),
    };
    let have = bytes.len().min(len);
    match std::str::from_utf8(&bytes[..have]) {
        Ok(s) => Parsed::Key(s.chars().next().map(Key::Char), len),
        // Cut by the read: wait for the rest.
        Err(e) if e.error_len().is_none() => Parsed::Incomplete,
        Err(_) => Parsed::Key(None, 1),
    }
}

/// The text of a paste: line ends as `\n`, and no control characters but
/// newline and tab.
fn pasted(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}

fn find(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Key> {
        Decoder::default().feed(bytes)
    }

    #[test]
    fn characters_and_control_keys() {
        assert_eq!(
            keys("aé中\r\n\x7f\x08\x01\x05\x15\x17\x04\x07".as_bytes()),
            [
                Key::Char('a'),
                Key::Char('é'),
                Key::Char('中'),
                Key::Enter,
                Key::Newline,
                Key::Backspace,
                Key::Backspace,
                Key::Home,
                Key::End,
                Key::DeleteToStart,
                Key::DeleteWord,
                Key::CtrlD,
            ]
        );
    }

    #[test]
    fn escape_sequences() {
        let all = b"\x1b[A\x1b[B\x1bOA\x1bOB\x1b[1;5A\
            \x1b[C\x1b[D\x1b[H\x1b[F\x1bOH\x1bOF\x1b[1~\x1b[4~\x1b[7~\x1b[8~\x1b[3~\x1b[1;5C";
        assert_eq!(
            keys(all),
            [
                Key::Up,
                Key::Down,
                Key::Up,
                Key::Down,
                Key::Up,
                Key::Right,
                Key::Left,
                Key::Home,
                Key::End,
                Key::Home,
                Key::End,
                Key::Home,
                Key::End,
                Key::Home,
                Key::End,
                Key::Delete,
                Key::Right,
            ]
        );
        // F5 and Alt-x make nothing; the x is still typed.
        assert_eq!(keys(b"\x1b[15~\x1bx"), [Key::Char('x')]);
    }

    #[test]
    fn ctrl_j_and_alt_enter_are_a_new_line_and_enter_is_not() {
        assert_eq!(
            keys(b"\n\x1b\r\x1b\n\r"),
            [Key::Newline, Key::Newline, Key::Newline, Key::Enter]
        );
        // Alt-Enter cut in two is still one key.
        let mut d = Decoder::default();
        assert_eq!(d.feed(b"a\x1b"), [Key::Char('a')]);
        assert_eq!(d.feed(b"\rb"), [Key::Newline, Key::Char('b')]);
    }

    #[test]
    fn the_mouse_and_page_keys() {
        let at = |what, col, row| Key::Mouse(Mouse { what, col, row });
        assert_eq!(
            keys(b"\x1b[<0;5;3M\x1b[<32;7;3M\x1b[<0;7;3m\x1b[<64;1;1M\x1b[<65;80;24M\x1b[<16;2;2M"),
            [
                at(MouseDid::Press, 4, 2),
                at(MouseDid::Drag, 6, 2),
                at(MouseDid::Release, 6, 2),
                at(MouseDid::WheelUp, 0, 0),
                at(MouseDid::WheelDown, 79, 23),
                at(MouseDid::Press, 1, 1),
            ]
        );
        // The right button, its drag, and broken reports make nothing.
        assert_eq!(
            keys(b"\x1b[<2;5;3M\x1b[<34;5;3M\x1b[<2;5;3m\x1b[<0;0;3M\x1b[<0;1;3;4Mq"),
            [Key::Char('q')]
        );
        assert_eq!(keys(b"\x1b[5~\x1b[6~"), [Key::PageUp, Key::PageDown]);
        // A report cut in two waits for its rest.
        let mut d = Decoder::default();
        assert_eq!(d.feed(b"\x1b[<0;1"), []);
        assert_eq!(d.feed(b";2M"), [at(MouseDid::Press, 0, 1)]);
    }

    #[test]
    fn an_escape_alone_is_told_from_the_start_of_a_key() {
        let mut d = Decoder::default();
        assert_eq!((d.feed(b"\x1b"), d.escape()), (vec![], true));
        assert_eq!((d.feed(b"[a"), d.escape()).0.len(), 2);
        assert_eq!((d.feed(b"\x1b["), d.escape()), (vec![], false));
        assert_eq!(d.feed(b"A"), [Key::Up]);
    }

    #[test]
    fn ctrl_o_is_a_key() {
        assert_eq!(
            keys(b"a\x0fb"),
            [Key::Char('a'), Key::CtrlO, Key::Char('b')]
        );
    }

    #[test]
    fn tab_is_a_key() {
        assert_eq!(keys(b"/\t\r"), [Key::Char('/'), Key::Tab, Key::Enter]);
    }

    #[test]
    fn a_key_cut_in_two_waits_for_the_rest() {
        let mut d = Decoder::default();
        let e = "é".as_bytes();
        assert_eq!(d.feed(&[b'a', e[0]]), [Key::Char('a')]);
        assert_eq!(d.feed(&[e[1]]), [Key::Char('é')]);
        assert_eq!(d.feed(b"\x1b"), []);
        assert_eq!(d.feed(b"["), []);
        assert_eq!(d.feed(b"3"), []);
        assert_eq!(d.feed(b"~"), [Key::Delete]);
        // Bytes that are not UTF-8 make nothing, and don't stop what follows.
        assert_eq!(d.feed(&[0xff, 0xc3, b'b']), [Key::Char('b')]);
    }

    #[test]
    fn a_paste_is_one_key_with_its_newlines() {
        assert_eq!(
            keys(b"x\x1b[200~one\rtwo\r\nthree\x1b[2J\x07\tend\x1b[201~\r"),
            [
                Key::Char('x'),
                Key::Paste("one\ntwo\nthree[2J\tend".into()),
                Key::Enter,
            ]
        );
    }

    #[test]
    fn a_paste_cut_anywhere_is_still_one_paste() {
        let all = "\x1b[200~a\rb\x1b[201~".as_bytes();
        for cut in 0..=all.len() {
            let mut d = Decoder::default();
            let mut got = d.feed(&all[..cut]);
            got.extend(d.feed(&all[cut..]));
            assert_eq!(got, [Key::Paste("a\nb".into())], "cut at {cut}");
        }
    }

    #[test]
    fn clear_drops_the_rest_of_a_paste_on_its_way() {
        // Wherever the paste is cut, its start mark and its end mark too,
        // its rest is not typed: it ends as an empty paste, and only what
        // follows it is typed.
        let all = b"\x1b[200~allow\rallow\r\x1b[201~";
        let dropped = [Key::Paste(String::new())];
        for cut in 1..all.len() {
            let mut d = Decoder::default();
            assert_eq!(d.feed(&all[..cut]), [], "cut at {cut}");
            d.clear();
            assert_eq!(d.feed(&all[cut..]), dropped, "cut at {cut}");
            assert_eq!(
                d.feed(b"no\r"),
                [Key::Char('n'), Key::Char('o'), Key::Enter]
            );
        }
        // In pieces, with a clear between each: still none of its text.
        let mut d = Decoder::default();
        let mut keys = Vec::new();
        for piece in all.chunks(3) {
            keys.extend(d.feed(piece));
            d.clear();
        }
        assert_eq!(keys, dropped);
        assert_eq!(d.feed(b"x"), [Key::Char('x')]);
    }

    #[test]
    fn an_end_mark_with_no_paste_open_is_a_key() {
        // A paste that holds an end mark ends there, and its rest comes as
        // keys, before the end mark the terminal added.
        assert_eq!(
            keys(b"\x1b[200~notes\x1b[201~no\r\x1b[201~"),
            [
                Key::Paste("notes".into()),
                Key::Char('n'),
                Key::Char('o'),
                Key::Enter,
                Key::PasteEnd,
            ]
        );
    }

    #[test]
    fn clear_drops_a_key_cut_in_two_and_nothing_else() {
        let mut d = Decoder::default();
        let e = "é".as_bytes();
        for (start, rest) in [(&e[..1], &e[1..]), (b"\x1b[", b"3~"), (b"\x1b", b"\r")] {
            assert_eq!(d.feed(start), []);
            d.clear();
            assert_eq!(d.feed(rest), []);
            assert_eq!(d.feed(b"a\r"), [Key::Char('a'), Key::Enter]);
        }
        // With nothing cut, the next key is made.
        d.clear();
        assert_eq!(d.feed(b"\x1b[200~p\x1b[201~"), [Key::Paste("p".into())]);
    }
}
