//! What an ask says of its call.

use serde_json::Value;
use types::{Claims, Risk};

use crate::call::Call;
use crate::text::clean;

/// What an ask shows of a file's new content, at most.
const SHOWN_LINES: usize = 40;
const SHOWN_CHARS: usize = 4000;

/// What an ask shows: what would happen, in enough detail to decide.
pub(crate) fn describe(call: &Call) -> String {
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
fn shorten(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut kept = String::new();
    let mut shown = 0;
    for line in &lines {
        if shown == SHOWN_LINES || kept.len() + line.len() > SHOWN_CHARS {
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
    }

    #[test]
    fn shorten_marks_what_it_leaves_out() {
        let long: String = (0..100).map(|k| format!("line {k}\n")).collect();
        let short = shorten(&long);
        assert_eq!(short.lines().count(), SHOWN_LINES + 1);
        assert!(
            short.ends_with("[cut here: 60 more lines, 480 more bytes, not shown]\n"),
            "{short}"
        );
        assert_eq!(shorten("a\nb\n"), "a\nb\n");
    }
}
