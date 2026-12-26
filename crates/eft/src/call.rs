//! A tool call as its events tell it, for all that show calls.

use std::collections::{HashMap, VecDeque};

use serde_json::Value;
use types::{BlobRef, Body, By, CallId, CallState, Claims, Event, Timestamp, Vote};

use crate::text::{clean, cut};

/// What a line about a call shows of a command or arguments, at most.
const SUMMARY_CHARS: usize = 100;

/// What the line of a call's group opens on of its output, at most: so many
/// lines, and so many characters of each.
const OUTPUT_LINES: usize = 20;
const LINE_CHARS: usize = SUMMARY_CHARS * 2;

pub(crate) type Calls = HashMap<CallId, Call>;

/// One tool call. `eft run` doesn't show the votes, your answer or the
/// times, and `eft` alone doesn't show the claims.
#[derive(Default)]
pub(crate) struct Call {
    pub tool: String,
    /// Its arguments, as JSON: the last ones, if you edited them.
    pub args: String,
    pub claims: Option<Claims>,
    /// Each policy's vote that said something, with who cast it.
    pub votes: Vec<(String, String)>,
    /// Whether it asked you, and what came of it.
    pub asked: bool,
    pub answer: Option<&'static str>,
    /// Between Enforcing and its final state.
    pub running: bool,
    /// Its final state, why, and what it gave.
    pub state: Option<CallState>,
    pub reason: Option<String>,
    pub output: Option<BlobRef>,
    pub began: Option<Timestamp>,
    pub ended: Option<Timestamp>,
}

/// Takes `e` into the call of `calls` it is of. `args` reads a tool's
/// arguments.
pub(crate) fn take(calls: &mut Calls, e: &Event, args: impl Fn(&str, &BlobRef) -> String) {
    let Some(id) = &e.call else { return };
    if let Body::CallProposed(p) = &e.body {
        let call = Call {
            tool: p.tool.clone(),
            args: args(&p.tool, &p.args),
            ..Call::default()
        };
        calls.insert(id.clone(), call);
        return;
    }
    if let Some(call) = calls.get_mut(id) {
        call.take(e, args);
    }
}

impl Call {
    /// Takes an event of the call, after the one that proposed it.
    fn take(&mut self, e: &Event, args: impl Fn(&str, &BlobRef) -> String) {
        match &e.body {
            // Declared again if you edited it.
            Body::CallDeclared(d) => {
                self.args = args(&self.tool, &d.args);
                self.claims = Some(d.claims.clone());
            }
            Body::CallVote(v) => {
                let by = match &e.by {
                    By::Plugin { plugin, .. } => plugin.clone(),
                    By::Kernel => "eft".into(),
                };
                let vote = match v.vote {
                    Vote::Allow => "allow",
                    Vote::Ask => "ask you",
                    Vote::Deny => "deny",
                    Vote::Failed => "failed, so deny",
                    Vote::Abstain => return,
                };
                let why = v.reason.as_ref().map(|r| format!(": {r}"));
                self.votes
                    .push((by, vote.to_string() + &why.unwrap_or_default()));
            }
            Body::CallState(s) => {
                match s.state {
                    CallState::Asking => self.asked = true,
                    CallState::Enforcing => (self.running, self.began) = (true, Some(e.ts)),
                    CallState::Deciding if self.asked => self.answer = Some("you edited it"),
                    _ => {}
                }
                if self.asked && self.answer.is_none() {
                    self.answer = match kernel::said(s) {
                        Some(kernel::Said::Allow) => Some("you allowed it"),
                        Some(kernel::Said::Deny) => Some("you denied it"),
                        None => None,
                    };
                }
                if s.state.is_final() {
                    self.end(s.state, e.ts);
                    self.reason.clone_from(&s.reason);
                }
            }
            Body::CallResult(r) => {
                self.end(r.state, e.ts);
                self.output = Some(r.output.clone());
            }
            _ => {}
        }
    }

    fn end(&mut self, state: CallState, at: Timestamp) {
        (self.running, self.state, self.ended) = (false, Some(state), Some(at));
    }

    /// What it printed or gave, of its `output`, and the exit code if it
    /// is a command's.
    pub fn gave(&self, output: &str) -> (String, Option<i64>) {
        let shell: Option<Value> = (self.tool == "shell")
            .then(|| serde_json::from_str(output).ok())
            .flatten();
        let Some(v) = shell else {
            return (output.to_string(), None);
        };
        let s = |key: &str| v[key].as_str().unwrap_or("");
        (
            s("stdout").to_string() + s("stderr"),
            v["exit_code"].as_i64(),
        )
    }
}

/// One line about a call: the tool and what it touches.
pub(crate) fn summary(tool: &str, args: &str) -> String {
    let v: Value = serde_json::from_str(args).unwrap_or(Value::Null);
    let s = |key: &str| v[key].as_str().map(clean);
    // A path or a search text stays on this line, whatever is in it.
    let line = |key: &str| s(key).map(|text| text.replace('\n', "\\n"));
    match (
        tool,
        v["op"].as_str(),
        line("path"),
        s("command"),
        line("cwd"),
    ) {
        ("fs", Some("read_file"), Some(path), ..) => format!("fs read {path}"),
        ("fs", Some("edit_file"), Some(path), ..) => format!("fs edit {path}"),
        ("fs", Some("write_file"), Some(path), ..) => format!("fs write {path}"),
        ("fs", Some("list_dir"), Some(path), ..) => format!("fs list {path}"),
        ("fs", Some("search_text"), Some(path), ..) => {
            let text = line("text").unwrap_or_default();
            format!("fs search {path} for {}", cut(&text, SUMMARY_CHARS))
        }
        ("fetch", ..) if v["url"].is_string() => {
            let question = line("question").map(|q| format!(": {}", cut(&q, SUMMARY_CHARS)));
            let url = line("url").unwrap_or_default();
            format!(
                "fetch {}{}",
                cut(&url, SUMMARY_CHARS),
                question.unwrap_or_default()
            )
        }
        ("agent", ..) if v["task"].is_string() => {
            let task = line("task").unwrap_or_default();
            format!("agent {}", cut(&task, SUMMARY_CHARS))
        }
        ("shell", _, _, Some(command), Some(cwd)) => {
            let first = command.lines().next().unwrap_or("");
            let more = if first.len() < command.len() {
                " ..."
            } else {
                ""
            };
            format!("shell {}{more} (in {cwd})", cut(first, SUMMARY_CHARS))
        }
        _ => format!("{} {}", clean(tool), cut(&clean(args), SUMMARY_CHARS)),
    }
}

/// What a call gave, as the line of its group opens on it.
pub(crate) struct Gave {
    rows: Vec<(String, String)>,
    exit_code: Option<i64>,
}

impl Gave {
    /// Of `call`, which gave `output`.
    pub fn new(call: &Call, output: &str) -> Gave {
        let (text, exit_code) = call.gave(output);
        let lines: Vec<&str> = text.trim_end().lines().collect();
        let row = |line: &&str| (String::new(), cut(&clean(line), LINE_CHARS));
        let mut rows: Vec<_> = lines.iter().take(OUTPUT_LINES).map(row).collect();
        if lines.len() > OUTPUT_LINES {
            let more = format!("… {} more lines", lines.len() - OUTPUT_LINES);
            rows.push((String::new(), more));
        }
        Gave { rows, exit_code }
    }
}

/// Reads with `read` what each of `calls` gave, once it did, unless `gave`
/// has it.
pub(crate) fn read_gave(
    gave: &mut HashMap<CallId, Gave>,
    calls: &[(&CallId, &Call)],
    mut read: impl FnMut(&BlobRef) -> String,
) {
    for (id, call) in calls {
        if let Some(output) = &call.output
            && !gave.contains_key(id)
        {
            gave.insert((*id).clone(), Gave::new(call, &read(output)));
        }
    }
}

/// What `call` did, how it ended, and what it `gave`, as rows of a name and
/// what it means.
pub(crate) fn call_rows(call: &Call, gave: Option<&Gave>) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    // The tool, and for a file its operation, then what it is on.
    let what = summary(&call.tool, &call.args);
    let words = if call.tool == "fs" { 2 } else { 1 };
    let at = what.match_indices(' ').nth(words - 1).map(|(k, _)| k);
    let (tool, what) = at.map_or((what.as_str(), ""), |k| (&what[..k], &what[k + 1..]));
    rows.push((tool.into(), what.into()));
    let mut state = match call.state {
        None if call.running => "running".to_string(),
        None => "waiting".into(),
        Some(CallState::Done) => "done".into(),
        Some(CallState::Refused) => "refused".into(),
        Some(CallState::Failed) => "failed".into(),
        Some(CallState::Cancelled) => "cancelled".into(),
        Some(other) => format!("{other:?}").to_lowercase(),
    };
    if let Some(why) = &call.reason {
        // A reason may say the state already.
        let why = clean(why);
        state = match why.strip_prefix(&format!("{state}: ")) {
            Some(_) => why,
            None => format!("{state}: {why}"),
        };
    }
    if let Some(code) = gave.and_then(|g| g.exit_code) {
        state.push_str(&format!(" · exit code {code}"));
    }
    rows.push((String::new(), state));
    rows.extend(gave.into_iter().flat_map(|g| g.rows.iter().cloned()));
    rows
}

/// The last lines a running command printed. It keeps only what it shows,
/// however much the command prints.
#[derive(Default)]
pub(crate) struct Tail {
    lines: VecDeque<String>,
    /// The last of them has its end.
    ended: bool,
    /// How many came before them.
    earlier: usize,
}

impl Tail {
    pub fn push(&mut self, text: &str) {
        for piece in text.split_inclusive('\n') {
            if self.ended || self.lines.is_empty() {
                self.lines.push_back(String::new());
            }
            if self.lines.len() > OUTPUT_LINES {
                self.lines.pop_front();
                self.earlier += 1;
            }
            self.ended = piece.ends_with('\n');
            if let Some(line) = self.lines.back_mut() {
                // One more than is shown, which says that it is cut.
                let room = (LINE_CHARS + 1).saturating_sub(line.chars().count());
                line.extend(piece.trim_end_matches(['\r', '\n']).chars().take(room));
            }
        }
    }

    /// Its lines, as rows under those of [`call_rows`].
    pub fn rows(&self) -> impl Iterator<Item = (String, String)> {
        let earlier = (self.earlier > 0).then(|| format!("… {} earlier lines", self.earlier));
        let lines = self.lines.iter().map(|l| cut(&clean(l), LINE_CHARS));
        earlier
            .into_iter()
            .chain(lines)
            .map(|row| (String::new(), row))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows of what is printed in `pieces`.
    fn tail(pieces: &[&str]) -> Vec<String> {
        let mut tail = Tail::default();
        pieces.iter().for_each(|p| tail.push(p));
        tail.rows().map(|(_, row)| row).collect()
    }

    #[test]
    fn a_running_command_shows_its_last_lines_however_they_come() {
        assert!(tail(&[]).is_empty());
        assert_eq!(tail(&["a", "b\n", "\nc\r\nd"]), ["ab", "", "c", "d"]);
        // A line that has its end stays the last until more comes.
        let many: String = (1..=22).map(|k| format!("line {k}\n")).collect();
        let rows = tail(&[&many]);
        assert_eq!(rows.len(), 21);
        assert_eq!(rows[..2], ["… 2 earlier lines", "line 3"]);
        assert_eq!(rows[20], "line 22");
        let each: Vec<&str> = many.split("").collect();
        assert_eq!(tail(&each), rows);
        assert_eq!(tail(&["\x1b[2J"]), ["\\x1b[2J"]);
    }

    #[test]
    fn a_line_with_no_end_does_not_fill_the_memory() {
        let mut tail = Tail::default();
        (0..1000).for_each(|_| tail.push(&"é".repeat(100)));
        assert_eq!(tail.lines[0].chars().count(), LINE_CHARS + 1);
        let row = tail.rows().next().unwrap().1;
        assert_eq!(row, "é".repeat(LINE_CHARS) + "...");
    }

    #[test]
    fn what_a_call_gave_is_read_once() {
        let ids = ["a", "b", "c"].map(|id| CallId(id.into()));
        let mut calls = ids.each_ref().map(|_| Call::default());
        let (mut gave, mut reads) = (HashMap::new(), Vec::new());
        // One after the other gives something; each time all are shown.
        for k in 0..calls.len() {
            let output = BlobRef {
                blob: types::Digest(format!("output {k}")),
                size: 8,
            };
            calls[k].output = Some(output);
            let all: Vec<_> = ids.iter().zip(&calls).collect();
            read_gave(&mut gave, &all, |o| {
                reads.push(o.blob.0.clone());
                o.blob.0.clone()
            });
        }
        assert_eq!(reads, ["output 0", "output 1", "output 2"]);
        let rows = call_rows(&calls[1], gave.get(&ids[1]));
        assert_eq!(rows[2].1, "output 1");
    }

    #[test]
    fn what_a_fold_shows_of_each_call() {
        use serde_json::json;
        let call = |tool: &str, args: Value, state: Option<CallState>, reason: Option<&str>| Call {
            tool: tool.into(),
            args: args.to_string(),
            state,
            reason: reason.map(Into::into),
            ..Call::default()
        };
        let read = json!({"op": "read_file", "path": "a.txt"});
        let write = json!({"op": "write_file", "path": "/etc/hosts", "content": "x"});
        let shell = |command: &str| json!({"command": command, "cwd": "/app"});
        let shell_output = |code: i64, stdout: &str, stderr: &str| {
            Some(json!({"exit_code": code, "stdout": stdout, "stderr": stderr}).to_string())
        };
        let many: String = (0..30).map(|k| format!("line {k}\n")).collect();
        let cases = [
            (
                "done",
                call("fs", read.clone(), Some(CallState::Done), None),
                Some("hello\nworld\n".to_string()),
            ),
            (
                "refused, with a reason that says so",
                call(
                    "fs",
                    write.clone(),
                    Some(CallState::Refused),
                    Some("refused: you said no"),
                ),
                None,
            ),
            (
                "refused, with a reason that does not",
                call(
                    "fs",
                    write,
                    Some(CallState::Refused),
                    Some("it writes outside the workspace"),
                ),
                None,
            ),
            (
                "failed",
                call(
                    "fs",
                    read.clone(),
                    Some(CallState::Failed),
                    Some("no such file"),
                ),
                None,
            ),
            (
                "a sub-agent and its answer",
                call(
                    "agent",
                    json!({"task": "Find where the budget is checked."}),
                    Some(CallState::Done),
                    None,
                ),
                Some("In budget.rs, line 48.".to_string()),
            ),
            (
                "a shell call and its exit code",
                call("shell", shell("make test"), Some(CallState::Done), None),
                shell_output(2, "1 passed\n", "1 failed\n"),
            ),
            (
                "output long enough to be cut",
                call("shell", shell("seq 30"), Some(CallState::Done), None),
                shell_output(0, &many, ""),
            ),
            (
                "a line too long, and one that takes over the terminal",
                call("fs", read.clone(), Some(CallState::Done), None),
                Some(format!("{}\n\x1b[2J\u{202e}gone", "word ".repeat(60))),
            ),
            (
                "running",
                Call {
                    running: true,
                    ..call("shell", shell("sleep 5\necho done"), None, None)
                },
                None,
            ),
            ("waiting", call("fs", read, None, None), None),
            (
                "a fetch",
                call(
                    "fetch",
                    json!({"url": "https://docs.rs/serde", "question": "How do I derive Serialize?"}),
                    None,
                    None,
                ),
                None,
            ),
        ];
        let all: Vec<String> = cases
            .into_iter()
            .map(|(name, call, output)| {
                let gave = output.map(|o| Gave::new(&call, &o));
                let rows = call_rows(&call, gave.as_ref());
                let rows: Vec<String> = rows
                    .iter()
                    .map(|(name, what)| format!("{name:8} │ {what}"))
                    .collect();
                format!("── {name} ──\n{}\n", rows.join("\n"))
            })
            .collect();
        insta::assert_snapshot!(all.join("\n"));
    }
}
