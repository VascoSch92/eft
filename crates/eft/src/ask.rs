//! What an ask says of its call: as a question in the box, and as lines.

use std::path::{Component, Path};

use serde_json::Value;
use tui::{Question, Spans, Style};
use types::{Allow, Claims, Risk};

use crate::call::{Call, summary};
use crate::text::{clean, cut, home_short};

/// What an ask shows of a file's new content, at most.
const SHOWN_LINES: usize = 40;
const SHOWN_CHARS: usize = 4000;
/// The same in the box, which scrolls.
const BOX_LINES: usize = 1000;
const BOX_CHARS: usize = 100_000;

/// How much of a command its name shows, at most.
const NAMED_CHARS: usize = 60;

/// How many unchanged lines are shown around an edit.
const AROUND: usize = 3;

const ADDED: Style = Style::Rgb(152, 195, 121);
const REMOVED: Style = Style::Error;

/// What the box asks about `call`, of a conversation in `workspace`:
/// yes, yes to this and more from now on as `more` says, or no.
pub(crate) fn question(call: &Call, workspace: &str, more: Allow) -> Question {
    let v: Value = serde_json::from_str(&call.args).unwrap_or(Value::Null);
    let s = |key: &str| v[key].as_str().map(clean);
    // A line end in a path adds no line that looks like the question's.
    let one_line = |text: String| text.replace('\n', "\\n");
    let path = v["path"]
        .as_str()
        .map(|path| one_line(clean(&short(path, workspace))));
    let plain = |text: &str| lines(text, "", Style::Plain);
    let mut place = workspace;
    let (title, mut about) = match (call.tool.as_str(), v["op"].as_str(), path) {
        ("shell", ..) if v["command"].is_string() && v["cwd"].is_string() => {
            place = v["cwd"].as_str().unwrap_or_default();
            let command = s("command").unwrap_or_default();
            ("Run this command?".into(), plain(&command))
        }
        ("fs", Some("write_file"), Some(path)) => {
            let content = s("content").unwrap_or_default();
            let (what, mut about) = match v["version"].is_null() {
                true => ("Create", lines(&content, "+ ", ADDED)),
                false => {
                    let mut about = vec![said("All of it becomes:")];
                    about.extend(plain(&content));
                    ("Replace", about)
                }
            };
            if content.is_empty() {
                about = vec![said("An empty file.")];
            }
            (format!("{what} {path}?"), about)
        }
        ("fs", Some("edit_file"), Some(path)) => {
            let text = |key: &str| s(key).unwrap_or_default();
            let about = diff(&text("old_text"), &text("new_text"));
            (format!("Edit {path}?"), about)
        }
        ("fs", Some("read_file"), Some(path)) => (format!("Read {path}?"), Vec::new()),
        ("fs", Some("list_dir"), Some(path)) => (format!("List {path}?"), Vec::new()),
        ("fs", Some("search_text"), Some(path)) => {
            let text = one_line(s("text").unwrap_or_default());
            (format!("Search {path} for this text?"), plain(&text))
        }
        // The whole URL: what it carries goes to that host. The host is the
        // one claimed, which the gateway holds the call to.
        ("fetch", ..) if v["url"].is_string() && host(call).is_some() => {
            let host = one_line(clean(host(call).unwrap_or_default()));
            let url = one_line(s("url").unwrap_or_default());
            (format!("Fetch this from {host}?"), plain(&url))
        }
        _ => {
            let args = match &v {
                Value::Null => call.args.clone(),
                v => serde_json::to_string_pretty(v).unwrap_or_default(),
            };
            let mut about = plain(&clean(&args));
            // Nothing else tells what a tool that eft doesn't know does.
            if let Some(c) = &call.claims {
                about.push(said(&one_line(claims(c))));
            }
            let tool = one_line(clean(&call.tool));
            (format!("Run {tool} with these arguments?"), about)
        }
    };
    if call.claims.is_none() {
        let text = "It does not say what it touches: it may be anything.";
        about.push(vec![(Style::Error, text.into())]);
    }
    let all = match more {
        Allow::Edits => "Yes, and don't ask again for files in this workspace",
        _ => "Yes, and run everything without asking",
    };
    Question {
        title,
        about,
        place: one_line(clean(&home_short(place))),
        choices: vec![
            (Some('y'), "Yes".into()),
            (None, all.into()),
            (Some('n'), "No".into()),
        ],
    }
}

/// The one host that `call` claims to read, if it claims nothing else.
fn host(call: &Call) -> Option<&str> {
    let claims = call.claims.as_ref()?;
    match &claims.reads[..] {
        [key] if claims.writes.is_empty() => key.strip_prefix("host:"),
        _ => None,
    }
}

/// `call` in a few words, once its question is gone.
pub(crate) fn named(call: &Call) -> String {
    let v: Value = serde_json::from_str(&call.args).unwrap_or(Value::Null);
    match v["command"].as_str().filter(|_| call.tool == "shell") {
        Some(command) => {
            let command = clean(command);
            let first = command.lines().next().unwrap_or("");
            let more = if first.len() < command.len() {
                " ..."
            } else {
                ""
            };
            format!("{}{more}", cut(first, NAMED_CHARS))
        }
        None => summary(&call.tool, &call.args),
    }
}

/// `path` from `workspace` on, if it is surely in it.
fn short(path: &str, workspace: &str) -> String {
    let below = Path::new(path).strip_prefix(workspace).ok();
    let below = below.filter(|p| {
        let mut parts = p.components();
        !p.as_os_str().is_empty() && parts.all(|c| matches!(c, Component::Normal(_)))
    });
    below.map_or_else(|| home_short(path), |p| p.display().to_string())
}

/// What eft says itself, and is not of the call.
fn said(text: &str) -> Spans {
    vec![(Style::Dim, text.into())]
}

/// Each line of `text` after `mark`.
fn lines(text: &str, mark: &str, style: Style) -> Vec<Spans> {
    let line = |line: &str| vec![(style, format!("{mark}{line}"))];
    shorten(text, BOX_LINES, BOX_CHARS)
        .lines()
        .map(line)
        .collect()
}

/// The lines of `old` that go and those of `new` that come, with a few of
/// those around them that stay.
fn diff(old: &str, new: &str) -> Vec<Spans> {
    // A line end added or taken away at the end is a line too.
    let split = |text: &str| -> Vec<String> {
        match text {
            "" => Vec::new(),
            text => text.split('\n').map(String::from).collect(),
        }
    };
    // With nothing on the other side, it ends no line.
    let (old, new) = match (old, new) {
        ("", new) => (Vec::new(), split(new.strip_suffix('\n').unwrap_or(new))),
        (old, "") => (split(old.strip_suffix('\n').unwrap_or(old)), Vec::new()),
        (old, new) => (split(old), split(new)),
    };
    let same = |(a, b): &(&String, &String)| a == b;
    let before = old.iter().zip(&new).take_while(same).count();
    let (old_rest, new_rest) = (&old[before..], &new[before..]);
    let both = old_rest.iter().rev().zip(new_rest.iter().rev());
    let after = both.take_while(same).count();
    let stays = |lines: &[String]| -> Vec<Spans> {
        lines
            .iter()
            .map(|line| said(&format!("  {line}")))
            .collect()
    };
    let changed = |lines: &[String], mark, style| match lines {
        [] => Vec::new(),
        lines => {
            // An empty line is one too.
            let line = |line: &String| vec![(style, format!("{mark}{line}"))];
            let mut out: Vec<Spans> = lines.iter().take(BOX_LINES).map(line).collect();
            if lines.len() > BOX_LINES {
                let left = lines.len() - BOX_LINES;
                out.push(vec![(style, format!("[cut here: {left} more lines]"))]);
            }
            out
        }
    };
    let mut out = stays(&old[before.saturating_sub(AROUND)..before]);
    out.extend(changed(&old_rest[..old_rest.len() - after], "- ", REMOVED));
    out.extend(changed(&new_rest[..new_rest.len() - after], "+ ", ADDED));
    let end = &old_rest[old_rest.len() - after..];
    // What comes after the last line end is no line.
    let end = end.strip_suffix(&[String::new()]).unwrap_or(end);
    out.extend(stays(&end[..end.len().min(AROUND)]));
    out
}

/// What an ask shows with lines: what would happen, in enough detail to
/// decide.
pub(crate) fn describe(call: &Call) -> String {
    let shorten = |text: &str| shorten(text, SHOWN_LINES, SHOWN_CHARS);
    let v: Value = serde_json::from_str(&call.args).unwrap_or(Value::Null);
    let s = |key: &str| v[key].as_str().map(clean);
    // A path, a search text or a key stays on its line, whatever is in
    // it: a line end in one can't add a line that looks like the ask's.
    let one_line = |text: String| text.replace('\n', "\\n");
    let line = |key: &str| s(key).map(one_line);
    let tool = clean(&call.tool);
    let mut text = match (
        call.tool.as_str(),
        v["op"].as_str(),
        line("path"),
        s("command"),
        line("cwd"),
    ) {
        ("shell", _, _, Some(command), Some(cwd)) => {
            format!(
                "ask: {tool} would run this command, in {cwd}:\n{}",
                indent(&command)
            )
        }
        ("fs", Some("write_file"), Some(path), ..) => {
            let content = s("content").unwrap_or_default();
            let over = match v["version"].as_u64() {
                Some(version) => format!("replacing version {version}"),
                None => "a new file".into(),
            };
            format!(
                "ask: {tool} would write {path}, {over}, {} bytes:\n{}",
                v["content"].as_str().map_or(0, str::len),
                indent(&shorten(&content))
            )
        }
        ("fs", Some("edit_file"), Some(path), ..) => {
            let text = |key: &str, what: &str| match s(key).unwrap_or_default() {
                t if t.is_empty() => format!("{what} nothing\n"),
                t => format!("{what}:\n{}", indent(&shorten(&t))),
            };
            format!(
                "ask: {tool} would edit {path}, {}{}",
                text("old_text", "replacing"),
                text("new_text", "  with")
            )
        }
        ("fs", Some("read_file"), Some(path), ..) => format!("ask: {tool} would read {path}\n"),
        ("fs", Some("list_dir"), Some(path), ..) => format!("ask: {tool} would list {path}\n"),
        ("fs", Some("search_text"), Some(path), ..) => {
            let text = line("text").unwrap_or_default();
            format!(
                "ask: {tool} would search {path} for this text:\n{}",
                indent(&shorten(&text))
            )
        }
        ("fetch", ..) if v["url"].is_string() => {
            let url = line("url").unwrap_or_default();
            format!("ask: {tool} would fetch {url}\n")
        }
        _ => {
            let args = match v {
                Value::Null => call.args.clone(),
                v => serde_json::to_string_pretty(&v).unwrap_or_default(),
            };
            format!(
                "ask: {tool} would run with these arguments:\n{}",
                indent(&shorten(&clean(&args)))
            )
        }
    };
    text.push_str(&match &call.claims {
        Some(c) => format!("  claims: {}\n", one_line(claims(c))),
        None => "  claims: none declared, so it may touch anything\n".into(),
    });
    text
}

fn claims(c: &Claims) -> String {
    let list = |keys: &[String]| keys.iter().map(|k| clean(k)).collect::<Vec<_>>().join(", ");
    let mut parts = Vec::new();
    if !c.reads.is_empty() {
        parts.push(format!("reads {}", list(&c.reads)));
    }
    if !c.writes.is_empty() {
        parts.push(format!("writes {}", list(&c.writes)));
    }
    let risk = match c.risk {
        Risk::ReadOnly => "read-only",
        Risk::Reversible => "reversible",
        Risk::Destructive => "destructive",
    };
    parts.push(risk.into());
    parts.join("; ")
}

/// Each line of `text`, indented, as untrusted text is shown.
fn indent(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `text`, cut after a number of lines or characters, with a mark that says
/// how much was left out.
fn shorten(text: &str, most_lines: usize, most_chars: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut kept = String::new();
    let mut shown = 0;
    for line in &lines {
        if shown == most_lines || kept.len() + line.len() > most_chars {
            break;
        }
        kept.push_str(line);
        kept.push('\n');
        shown += 1;
    }
    if shown < lines.len() {
        let left = text.len() - kept.len().min(text.len());
        kept.push_str(&format!(
            "[cut here: {} more lines, {left} more bytes, not shown]\n",
            lines.len() - shown
        ));
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_each_kind_of_ask_says() {
        use serde_json::json;
        let call = |tool: &str, args: String, claims: Option<Claims>| Call {
            tool: tool.into(),
            args,
            claims,
            ..Call::default()
        };
        let fs = |args: Value| call("fs", args.to_string(), None);
        let long: String = (0..60).map(|k| format!("line {k}\n")).collect();
        let claimed = Claims {
            reads: vec!["fs:/app/a.txt".into()],
            writes: vec!["fs:/app/b.txt".into(), "net:\nexample.com".into()],
            risk: Risk::Reversible,
        };
        let cases = [
            (
                "shell",
                call(
                    "shell",
                    json!({"command": "ls -la\nwc -l a.txt", "cwd": "/app"}).to_string(),
                    None,
                ),
            ),
            (
                "a write of a new file",
                fs(json!({"op": "write_file", "path": "notes.md", "content": "# Notes\nfirst\n"})),
            ),
            (
                "a write replacing a version",
                fs(json!({"op": "write_file", "path": "notes.md", "content": "new", "version": 3})),
            ),
            (
                "an edit",
                fs(json!({"op": "edit_file", "path": "a.rs", "old_text": "let a = 1;", "new_text": "let a = 2;\nlet b = 3;"})),
            ),
            (
                "an edit with no old text",
                fs(json!({"op": "edit_file", "path": "a.rs", "old_text": "", "new_text": "fn main() {}"})),
            ),
            (
                "an edit with no new text",
                fs(json!({"op": "edit_file", "path": "a.rs", "old_text": "fn main() {}", "new_text": ""})),
            ),
            ("a read", fs(json!({"op": "read_file", "path": "src/main.rs"}))),
            ("a list", fs(json!({"op": "list_dir", "path": "src"}))),
            (
                "a search",
                fs(json!({"op": "search_text", "path": "src", "text": "fn main"})),
            ),
            (
                "a fetch",
                call(
                    "fetch",
                    json!({"url": "https://docs.rs/serde?q=a\nYes", "question": "How do I derive Serialize?"}).to_string(),
                    Some(Claims {
                        reads: vec!["host:docs.rs".into()],
                        writes: vec![],
                        risk: Risk::ReadOnly,
                    }),
                ),
            ),
            (
                "a fetch that claims more than its host",
                call(
                    "fetch",
                    json!({"url": "https://docs.rs/"}).to_string(),
                    Some(Claims {
                        reads: vec!["host:docs.rs".into()],
                        writes: vec!["*".into()],
                        risk: Risk::ReadOnly,
                    }),
                ),
            ),
            (
                "an unknown tool",
                call("web", json!({"url": "https://example.com", "depth": 2}).to_string(), None),
            ),
            ("args that are not JSON", call("fs", "not json {".into(), None)),
            (
                "with claims",
                call("fs", json!({"op": "read_file", "path": "a.txt"}).to_string(), Some(claimed)),
            ),
            (
                "text that tries to take over the terminal",
                call(
                    "shell",
                    json!({"command": "printf '\x1b[2J\x1b]0;owned\x07'", "cwd": "/app\nask: fs would read x"}).to_string(),
                    None,
                ),
            ),
            (
                "a tool whose name takes over the terminal",
                call("web\x1b[2J", "{}".into(), None),
            ),
            (
                "a path with a newline and bidi characters",
                fs(json!({"op": "read_file", "path": "a\nask: fs would read b\u{202e}txt.exe"})),
            ),
            (
                "text long enough to be cut",
                fs(json!({"op": "write_file", "path": "long.txt", "content": long})),
            ),
        ];
        let all: Vec<String> = cases
            .iter()
            .map(|(name, call)| format!("── {name} ──\n{}", describe(call)))
            .collect();
        insta::assert_snapshot!(all.join("\n"));
        // The same calls in the box, its text by style.
        let all: Vec<String> = cases
            .iter()
            .map(|(name, call)| {
                let q = question(call, "/app", Allow::All);
                let mut out = format!("── {name} ──\n{} · in {}\n", q.title, q.place);
                for line in &q.about {
                    let text: String = line.iter().map(|(_, text)| text.as_str()).collect();
                    let style = line.first().map(|(style, _)| *style);
                    out.push_str(&format!("{text}    ({style:?})\n"));
                }
                out
            })
            .collect();
        insta::assert_snapshot!("what_the_box_asks", all.join("\n"));
    }

    #[test]
    fn an_edit_is_shown_as_what_changes_and_a_little_around_it() {
        let shown = |old: &str, new: &str| -> Vec<String> {
            let text = |line: &Spans| line.iter().map(|(_, t)| t.as_str()).collect();
            diff(old, new).iter().map(text).collect()
        };
        let old = "1\n2\n3\n4\nold\n5\n6\n7\n8\n";
        let new = "1\n2\n3\n4\nnew\nmore\n5\n6\n7\n8\n";
        let want = [
            "  2", "  3", "  4", "- old", "+ new", "+ more", "  5", "  6", "  7",
        ];
        assert_eq!(shown(old, new), want);
        // A line end alone is a change, and an empty line one that is seen.
        assert_eq!(shown("a", "a\n"), ["  a", "+ "]);
        assert_eq!(shown("a\n", "a\n\n"), ["  a", "  ", "+ "]);
        // All new, all gone, and the same line twice.
        assert_eq!(shown("", "a\nb"), ["+ a", "+ b"]);
        assert_eq!(shown("a\n", ""), ["- a"]);
        assert_eq!(shown("a\na\n", "a\n"), ["  a", "- a"]);
    }

    #[test]
    fn a_path_is_short_only_when_it_is_surely_in_the_workspace() {
        for (path, want) in [
            ("/app/src/main.rs", "src/main.rs"),
            ("src/main.rs", "src/main.rs"),
            ("/app/../etc/passwd", "/app/../etc/passwd"),
            ("/apple/a", "/apple/a"),
            ("/app", "/app"),
        ] {
            assert_eq!(short(path, "/app"), want);
        }
    }

    #[test]
    fn shorten_marks_what_it_leaves_out() {
        let long: String = (0..100).map(|k| format!("line {k}\n")).collect();
        let shorten = |text: &str| shorten(text, SHOWN_LINES, SHOWN_CHARS);
        let short = shorten(&long);
        assert_eq!(short.lines().count(), SHOWN_LINES + 1);
        assert!(
            short.ends_with("[cut here: 60 more lines, 480 more bytes, not shown]\n"),
            "{short}"
        );
        assert_eq!(shorten("a\nb\n"), "a\nb\n");
    }
}
