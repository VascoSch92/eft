//! The bytes a terminal sends, as keys.

/// A key, or a paste. Keys the box has no use for are not made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    /// Text pasted at once, with its line ends as `\n`.
    Paste(String),
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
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
                    paste.extend_from_slice(&rest[..k]);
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
                paste.extend_from_slice(&rest[..rest.len() - keep]);
                at += rest.len() - keep;
                break;
            }
            match parse(rest) {
                Parsed::Key(key, n) => {
                    keys.extend(key);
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

    /// Forgets what was not made into keys yet, a paste included.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.paste = None;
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
        b'\r' | b'\n' => key(Key::Enter),
        0x7f | 0x08 => key(Key::Backspace),
        0x01 => key(Key::Home),
        0x05 => key(Key::End),
        0x15 => key(Key::DeleteToStart),
        0x17 => key(Key::DeleteWord),
        0x04 => key(Key::CtrlD),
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
                    b'C' => Some(Key::Right),
                    b'D' => Some(Key::Left),
                    b'H' => Some(Key::Home),
                    b'F' => Some(Key::End),
                    _ => None,
                };
                Parsed::Key(key, 3)
            }
        },
        // Escape alone, or Alt with a key: the escape is dropped.
        Some(_) => Parsed::Key(None, 1),
    }
}

/// A control sequence, `n` bytes long.
fn csi(params: &[u8], last: u8, n: usize) -> Parsed {
    // Modifiers come after a `;`: Ctrl-Right is still Right.
    let first = params.split(|&b| b == b';').next().unwrap_or(&[]);
    let key = match (last, first) {
        (b'C', _) => Some(Key::Right),
        (b'D', _) => Some(Key::Left),
        (b'H', _) => Some(Key::Home),
        (b'F', _) => Some(Key::End),
        (b'~', b"1" | b"7") => Some(Key::Home),
        (b'~', b"4" | b"8") => Some(Key::End),
        (b'~', b"3") => Some(Key::Delete),
        (b'~', b"200") => return Parsed::PasteStart(n),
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
                Key::Enter,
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
        let all =
            b"\x1b[C\x1b[D\x1b[H\x1b[F\x1bOH\x1bOF\x1b[1~\x1b[4~\x1b[7~\x1b[8~\x1b[3~\x1b[1;5C";
        assert_eq!(
            keys(all),
            [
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
        // Up, Down, F5 and Alt-x make nothing; the x is still typed.
        assert_eq!(keys(b"\x1b[A\x1b[B\x1b[15~\x1bx"), [Key::Char('x')]);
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
    fn clear_forgets_a_paste_on_its_way() {
        let mut d = Decoder::default();
        assert_eq!(d.feed(b"\x1b[200~allow\r"), []);
        d.clear();
        assert_eq!(d.feed(b"no\x1b[201~"), [Key::Char('n'), Key::Char('o')]);
    }
}
