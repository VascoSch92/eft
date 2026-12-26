//! Text as eft shows it: escaped, cut and short.

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::time::Duration;

use event_log::Content;
use tui::draw::escaped;

/// `text` cut after `max` characters, with `...` if it was.
pub(crate) fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((k, _)) => format!("{}...", &text[..k]),
        None => text.to_string(),
    }
}

/// `text` with what could take over the terminal escaped: control
/// characters other than newline and tab, and the characters that change
/// the direction of text.
pub(crate) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match escaped(c) {
            Some(escaped) if !matches!(c, '\n' | '\t') => out.push_str(&escaped),
            _ => out.push(c),
        }
    }
    out
}

/// `text` as [`clean`] has it, on one line: a newline and a tab are escaped
/// too.
pub(crate) fn clean_line(text: &str) -> String {
    clean(text).replace('\n', "\\n").replace('\t', "\\t")
}

/// `path` with `~` for the home directory.
pub(crate) fn home_short(path: &str) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home
        .as_deref()
        .and_then(|h| Path::new(path).strip_prefix(h).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.to_string(),
    }
}

/// How long `d` is, as `25s`, `1m 5s` or `1h 2m`.
pub(crate) fn took(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, s / 60 % 60),
    }
}

/// The text of a blob that was `read`, or what stands in for it.
pub(crate) fn blob(read: Result<Content, impl Display>) -> String {
    match read {
        Ok(Content::Present(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(Content::Redacted { reason }) => format!("[redacted: {reason}]"),
        Ok(Content::Missing) => "[missing]".into(),
        Err(e) => format!("[can't be read: {e}]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn took_says_how_long_in_the_largest_units() {
        let at = |s| took(Duration::from_secs(s));
        assert_eq!(at(0), "0s");
        assert_eq!(at(25), "25s");
        assert_eq!(at(65), "1m 5s");
        assert_eq!(at(3599), "59m 59s");
        assert_eq!(at(3720), "1h 2m");
    }

    #[test]
    fn clean_escapes_what_could_take_over_the_terminal() {
        let text = "a\tb\nc\x1b[2J\r\x07\x7f\u{9b}d\u{202e}e\u{2066}f é";
        assert_eq!(
            clean(text),
            "a\tb\nc\\x1b[2J\\x0d\\x07\\x7f\\x9bd\\u{202e}e\\u{2066}f é"
        );
        assert_eq!(clean_line("a\tb\n\x1b[2J é"), "a\\tb\\n\\x1b[2J é");
    }
}
