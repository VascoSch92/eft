//! File tool: reads, edits or writes one UTF-8 text file through the
//! gateway, and claims exactly that file: `file:<path>`.
//!
//! Arguments:
//! - `{"op": "read_file", "path": "/abs", "first_line": 1, "lines": 100}`.
//!   The range is optional. A read shows at most [`READ_BYTES`] of whole
//!   lines; a single line longer than that is cut.
//! - `{"op": "edit_file", "path": "/abs", "old_text": "…", "new_text": "…"}`.
//!   Replaces `old_text`, which must appear exactly once.
//! - `{"op": "write_file", "path": "/abs", "content": "…", "version": 123}`.
//!   `version` is what a read of the whole file gave; leave it out to
//!   create a file.
//!
//! A read shows the file's text as it is, without line numbers, after
//! notes that end with [`END_OF_NOTES`]. Only a read that shows the whole
//! file gives its version, and no error names one, so a model can't
//! replace a file it saw only part of.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/tool" });

use harness::api::gateway::{self, GatewayError};
use harness::api::types::{Retention, Risk};
use serde::Deserialize;

const DESCRIPTION: &str = "Read, edit or write a UTF-8 text file. \
read_file shows up to 16 KB of whole lines, after notes that say which lines and how to read on. \
To change a file, use edit_file. \
write_file creates a file, or replaces one with the version from a read that showed all of it.";

const PARAMETERS: &str = r#"{
  "type": "object",
  "properties": {
    "op": {"enum": ["read_file", "edit_file", "write_file"]},
    "path": {"type": "string", "description": "An absolute path."},
    "first_line": {"type": "integer", "minimum": 1, "description": "read_file: the first line to show, from 1."},
    "lines": {"type": "integer", "minimum": 1, "description": "read_file: how many lines, at most."},
    "old_text": {"type": "string", "description": "edit_file: text that appears exactly once in the file, copied exactly. Add lines around it to make it unique."},
    "new_text": {"type": "string", "description": "edit_file: the text to put in its place."},
    "content": {"type": "string", "description": "write_file: the whole new file."},
    "version": {"type": "integer", "description": "write_file: the version from a read of the whole file. Leave it out to create a file."}
  },
  "required": ["op", "path"]
}"#;

/// The most a read shows: about 4,000 tokens, or 400 lines of code. A
/// 32,000-token context holds several reads, and a 50 KB file takes four.
const READ_BYTES: usize = 16 << 10;

/// Ends a read's notes. Everything after it is the file's text.
const END_OF_NOTES: &str = "-----";

#[derive(Deserialize)]
#[serde(tag = "op")]
enum Op {
    #[serde(rename = "read_file")]
    Read {
        path: String,
        first_line: Option<u64>,
        lines: Option<u64>,
    },
    #[serde(rename = "edit_file")]
    Edit {
        path: String,
        old_text: String,
        new_text: String,
    },
    #[serde(rename = "write_file")]
    Write {
        path: String,
        content: String,
        version: Option<u64>,
    },
}

/// The arguments, or serde's message naming what is wrong with them.
fn parse(args: &str) -> Result<Op, String> {
    serde_json::from_str(args).map_err(|e| format!("arguments don't match the schema: {e}"))
}

/// A gateway error. Each op says more about a stale version.
fn error(e: GatewayError) -> String {
    match e {
        GatewayError::NotGranted(what) => format!("not granted: {what}"),
        GatewayError::StaleVersion(_) => "the file changed".into(),
        GatewayError::SandboxRefused(why) => format!("refused by the sandbox: {why}"),
        GatewayError::Failed(why) => format!("failed: {why}"),
    }
}

/// `data` as text, or why it isn't. fs shows and changes text only, so a
/// file is never mangled into text a model would write back.
fn text<'a>(path: &str, data: &'a [u8]) -> Result<&'a str, String> {
    std::str::from_utf8(data).map_err(|e| {
        let line = data[..e.valid_up_to()]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1;
        format!(
            "{path} is not UTF-8 text: line {line} has a byte that isn't. fs reads and edits only UTF-8 text."
        )
    })
}

/// Whether `text` has a line end, and every one is `\r\n`.
fn crlf(text: &str) -> bool {
    let lf = text.matches('\n').count();
    lf > 0 && lf == text.matches("\r\n").count()
}

/// What a read shows: notes, [`END_OF_NOTES`], then up to [`READ_BYTES`]
/// of whole lines from line `first`, at most `count` of them.
fn show(
    path: &str,
    data: &[u8],
    version: u64,
    first: Option<u64>,
    count: Option<u64>,
) -> Result<String, String> {
    let text = text(path, data)?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let n = lines.len();
    let first = first.unwrap_or(1);
    if first == 0 {
        return Err("first_line counts from 1".into());
    }
    if count == Some(0) {
        return Err("lines must be at least 1".into());
    }
    if first > n.max(1) as u64 {
        return Err(format!(
            "{path} has {n} lines; first_line {first} is past its end"
        ));
    }
    let start = first as usize - 1;
    let want = count.map_or(n - start, |c| c.min((n - start) as u64) as usize);
    let mut body = String::new();
    let mut shown = 0;
    // A line too long to show whole: the bytes shown, and its size.
    let mut cut = None;
    for line in &lines[start..start + want] {
        if body.len() + line.len() > READ_BYTES {
            if shown == 0 {
                let mut end = READ_BYTES;
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                body.push_str(&line[..end]);
                shown = 1;
                cut = Some((end, line.len()));
            }
            break;
        }
        body.push_str(line);
        shown += 1;
    }
    let last = start + shown;
    let whole = start == 0 && last == n && cut.is_none();
    let mut notes = if n == 0 {
        format!("{path}: empty")
    } else {
        format!("{path}: lines {first}-{last} of {n}")
    };
    if whole {
        notes.push_str(&format!(", the whole file, version {version}.\n"));
    } else {
        notes.push('.');
        if last < n {
            notes.push_str(&format!(" To read on, use first_line {}.", last + 1));
        }
        notes.push('\n');
    }
    if let Some((kept, size)) = cut {
        notes.push_str(&format!(
            "Line {first} is cut after {kept} of its {size} bytes; fs can't show the rest of it.\n"
        ));
    }
    if !whole {
        notes.push_str("Not the whole file, so no version: change it with edit_file.\n");
    }
    if last == n && n > 0 && cut.is_none() && !text.ends_with('\n') {
        notes.push_str("The file does not end with a newline.\n");
    }
    if crlf(text) {
        notes.push_str("Lines end with CRLF.\n");
    }
    Ok(format!("{notes}{END_OF_NOTES}\n{body}"))
}

/// `data` with `old` replaced by `new`, and the line where `old` started.
/// Every other byte stays as it is. In a file whose lines all end with
/// `\r\n`, a `\n` in `old` and `new` stands for `\r\n`.
fn edit(path: &str, data: &[u8], old: &str, new: &str) -> Result<(Vec<u8>, usize), String> {
    let text = text(path, data)?;
    if old.is_empty() {
        return Err("old_text is empty: give text that appears once in the file".into());
    }
    let (old, new) = if crlf(text) {
        let to_crlf = |s: &str| s.replace("\r\n", "\n").replace('\n', "\r\n");
        (to_crlf(old), to_crlf(new))
    } else {
        (old.to_string(), new.to_string())
    };
    // Every place it starts, overlapping too: "aa" is twice in "aaa".
    let mut at = Vec::new();
    let mut from = 0;
    while let Some(k) = text[from..].find(&old) {
        at.push(from + k);
        from += k + old.chars().next().map_or(1, char::len_utf8);
    }
    match at[..] {
        [] => Err(format!(
            "old_text is not in {path}. Copy it exactly from a read, with its spaces and line ends."
        )),
        [k] => {
            let out = [&text[..k], &new, &text[k + old.len()..]].concat();
            Ok((out.into_bytes(), text[..k].matches('\n').count() + 1))
        }
        _ => Err(format!(
            "old_text appears {} times in {path}; it must appear once. Add lines around it to make it unique.",
            at.len()
        )),
    }
}

struct ToolFs;

impl Guest for ToolFs {
    fn spec() -> ToolSpec {
        ToolSpec {
            name: "fs".into(),
            description: DESCRIPTION.into(),
            parameters: PARAMETERS.into(),
        }
    }

    fn declare(args: String) -> Claims {
        match parse(&args) {
            Ok(Op::Read { path, .. }) => Claims {
                reads: vec![format!("file:{path}")],
                writes: vec![],
                risk: Risk::ReadOnly,
            },
            Ok(Op::Edit { path, .. } | Op::Write { path, .. }) => Claims {
                reads: vec![],
                writes: vec![format!("file:{path}")],
                risk: Risk::Reversible,
            },
            // Arguments it can't read: claim everything, so the call runs
            // alone and its grant covers nothing (P1).
            Err(_) => Claims {
                reads: vec![],
                writes: vec!["*".into()],
                risk: Risk::Destructive,
            },
        }
    }

    fn invoke(args: String, g: &Grant) -> Result<ToolOutput, String> {
        match parse(&args)? {
            Op::Read {
                path,
                first_line,
                lines,
            } => {
                let (data, version) = gateway::read_file(g, &path).map_err(error)?;
                Ok(ToolOutput {
                    content: show(&path, &data, version, first_line, lines)?,
                    retention: Retention::Refetchable,
                })
            }
            Op::Edit {
                path,
                old_text,
                new_text,
            } => {
                let (data, version) = gateway::read_file(g, &path).map_err(error)?;
                let (out, line) = edit(&path, &data, &old_text, &new_text)?;
                // The version refuses the write if the file changed since the read.
                gateway::write_file(g, &path, &out, Some(version)).map_err(|e| match e {
                    GatewayError::StaleVersion(_) => format!(
                        "{path} changed while it was being edited, so nothing was written. Try again."
                    ),
                    e => error(e),
                })?;
                Ok(ToolOutput {
                    content: format!("Replaced the text at line {line} of {path}."),
                    retention: Retention::Summarizable,
                })
            }
            Op::Write {
                path,
                content,
                version,
            } => {
                // No error names the file's version: a model could copy it.
                let v = gateway::write_file(g, &path, content.as_bytes(), version).map_err(|e| {
                    match (e, version) {
                        (GatewayError::StaleVersion(_), None) => format!(
                            "{path} exists. Change it with edit_file, or replace it with the version from a read that showed all of it."
                        ),
                        (GatewayError::StaleVersion(0), Some(_)) => format!(
                            "{path} is gone since it was read; leave version out to create it."
                        ),
                        (GatewayError::StaleVersion(_), Some(_)) => format!(
                            "{path} changed since that version was read, so nothing was written. Change it with edit_file, or read all of it again."
                        ),
                        (e, _) => error(e),
                    }
                })?;
                Ok(ToolOutput {
                    content: format!("Wrote {} bytes to {path}, version {v}.", content.len()),
                    retention: Retention::Summarizable,
                })
            }
        }
    }
}

export!(ToolFs);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_arguments_get_serdes_message() {
        for (args, problem) in [
            (
                r#"{"op":"delete","path":"/w/a"}"#,
                "unknown variant `delete`",
            ),
            (r#"{"op":"read_file"}"#, "missing field `path`"),
            (
                r#"{"op":"write_file","path":"/w/a","content":"x","version":"7"}"#,
                "invalid type: string \"7\", expected u64",
            ),
            (
                r#"{"op":"edit_file","path":"/w/a","old_str":"x","new_str":"y"}"#,
                "missing field `old_text`",
            ),
            ("not json", "expected ident"),
        ] {
            let e = parse(args).err().expect(args);
            assert!(e.starts_with("arguments don't match the schema: "), "{e}");
            assert!(e.contains(problem), "{args}: {e}");
        }
        assert!(matches!(
            parse(r#"{"op":"read_file","path":"/w/a"}"#),
            Ok(Op::Read { path, first_line: None, lines: None }) if path == "/w/a"
        ));
    }

    /// The notes of a read, and the text after them.
    fn split(shown: &str) -> (&str, &str) {
        shown.split_once("\n-----\n").expect(shown)
    }

    const PARTIAL: &str = "Not the whole file, so no version: change it with edit_file.";

    #[test]
    fn a_small_file_is_read_whole_with_its_version() {
        let shown = show("/w/a", b"one\ntwo\n", 7, None, None).unwrap();
        assert_eq!(
            shown,
            "/w/a: lines 1-2 of 2, the whole file, version 7.\n-----\none\ntwo\n"
        );
        // A range that covers all of it reads the whole file too.
        assert_eq!(show("/w/a", b"one\ntwo\n", 7, Some(1), Some(9)), Ok(shown));
        assert_eq!(
            show("/w/a", b"", 7, None, None).unwrap(),
            "/w/a: empty, the whole file, version 7.\n-----\n"
        );
    }

    #[test]
    fn a_range_shows_its_lines_and_how_to_read_on() {
        let data = b"1\n2\n3\n4\n";
        assert_eq!(
            show("/w/a", data, 7, Some(2), Some(2)).unwrap(),
            format!(
                "/w/a: lines 2-3 of 4. To read on, use first_line 4.\n{PARTIAL}\n-----\n2\n3\n"
            )
        );
        let shown = show("/w/a", data, 7, Some(4), None).unwrap();
        assert_eq!(
            split(&shown),
            (&*format!("/w/a: lines 4-4 of 4.\n{PARTIAL}"), "4\n")
        );
        for (first, lines, e) in [
            (
                Some(5),
                None,
                "/w/a has 4 lines; first_line 5 is past its end",
            ),
            (Some(0), None, "first_line counts from 1"),
            (None, Some(0), "lines must be at least 1"),
        ] {
            assert_eq!(show("/w/a", data, 7, first, lines), Err(e.into()));
        }
        assert_eq!(
            show("/w/a", b"", 7, Some(2), None),
            Err("/w/a has 0 lines; first_line 2 is past its end".into())
        );
    }

    #[test]
    fn a_read_stops_at_the_limit_after_a_whole_line() {
        let line = format!("{}\n", "x".repeat(99));
        let shown = show("/w/a", line.repeat(200).as_bytes(), 7, None, None).unwrap();
        let (notes, text) = split(&shown);
        let fit = READ_BYTES / 100;
        assert_eq!(text, line.repeat(fit));
        assert_eq!(
            notes,
            format!(
                "/w/a: lines 1-{fit} of 200. To read on, use first_line {}.\n{PARTIAL}",
                fit + 1
            )
        );
    }

    #[test]
    fn a_line_too_long_is_cut_and_said_so() {
        let data = format!("{}é\nnext\n", "x".repeat(READ_BYTES - 1));
        let shown = show("/w/a", data.as_bytes(), 7, None, None).unwrap();
        let (notes, text) = split(&shown);
        // Cut before the character that doesn't fit whole.
        assert_eq!(text, "x".repeat(READ_BYTES - 1));
        assert_eq!(
            notes,
            format!(
                "/w/a: lines 1-1 of 2. To read on, use first_line 2.\n\
                 Line 1 is cut after {} of its {} bytes; fs can't show the rest of it.\n{PARTIAL}",
                READ_BYTES - 1,
                READ_BYTES + 2
            )
        );
    }

    #[test]
    fn a_read_says_what_a_copy_needs_to_match() {
        let shown = show("/w/a", b"a\r\nb", 7, None, None).unwrap();
        assert_eq!(
            split(&shown),
            (
                "/w/a: lines 1-2 of 2, the whole file, version 7.\n\
                 The file does not end with a newline.\n\
                 Lines end with CRLF.",
                "a\r\nb"
            )
        );
        let shown = show("/w/a", b"a\nb\r\n", 7, None, None).unwrap();
        assert_eq!(
            split(&shown).0,
            "/w/a: lines 1-2 of 2, the whole file, version 7."
        );
    }

    #[test]
    fn text_that_is_not_utf8_is_neither_shown_nor_edited() {
        let data = b"ok\nnot \xff ok\n";
        let e = "/w/a is not UTF-8 text: line 2 has a byte that isn't. fs reads and edits only UTF-8 text.";
        assert_eq!(show("/w/a", data, 7, None, None), Err(e.into()));
        assert_eq!(edit("/w/a", data, "ok", "OK"), Err(e.into()));
    }

    #[test]
    fn an_edit_changes_only_the_text_it_replaces() {
        let data = b"a\nb\nc";
        assert_eq!(
            edit("/w/a", data, "b\n", "B\nB2\n"),
            Ok((b"a\nB\nB2\nc".to_vec(), 2))
        );
        assert_eq!(edit("/w/a", data, "c", ""), Ok((b"a\nb\n".to_vec(), 3)));
    }

    #[test]
    fn an_edit_needs_text_that_appears_once() {
        let data = b"x = 1\ny = 1\n";
        assert_eq!(
            edit("/w/a", data, "z", "w"),
            Err(
                "old_text is not in /w/a. Copy it exactly from a read, with its spaces and line ends."
                    .into()
            )
        );
        assert_eq!(
            edit("/w/a", data, " = 1", " = 2"),
            Err("old_text appears 2 times in /w/a; it must appear once. Add lines around it to make it unique.".into())
        );
        // Places that overlap count.
        assert!(
            edit("/w/a", b"aaa", "aa", "b")
                .unwrap_err()
                .contains(" 2 times ")
        );
        assert!(
            edit("/w/a", data, "", "w")
                .unwrap_err()
                .starts_with("old_text is empty")
        );
    }

    #[test]
    fn an_edit_keeps_crlf_line_ends() {
        let data = b"a\r\nb\r\nc\r\n";
        assert_eq!(
            edit("/w/a", data, "a\nb\n", "a\nx\ny\n"),
            Ok((b"a\r\nx\r\ny\r\nc\r\n".to_vec(), 1))
        );
        // Copied exactly, it matches too.
        assert_eq!(
            edit("/w/a", data, "b\r\n", "B\r\n"),
            Ok((b"a\r\nB\r\nc\r\n".to_vec(), 2))
        );
        // A file with both kinds of line end is matched as it is.
        assert!(edit("/w/a", b"a\r\nb\n", "a\nb", "x").is_err());
    }
}
