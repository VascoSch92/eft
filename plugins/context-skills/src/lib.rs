//! Lists your skills in the system prompt: the name of each, what it says
//! it is for, and its path. The model reads a skill's file when it fits the
//! task, so a long one costs nothing until then.
//!
//! A skill is a directory with a `SKILL.md`, which begins with its `name`
//! and `description` between two lines `---`. eft reads the skills once in a
//! conversation and logs them, so a new one counts in the next conversation.
//! To load those of another directory, change `DIRS`.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/projection" });

use harness::api::log_read;
use serde_json::Value;

/// Where the skills are: in the workspace, and with `~/` in your home
/// folder. Of two with the same name, the one in the first directory counts.
const DIRS: [&str; 2] = [".agents/skills", "~/.agents/skills"];

/// The most that the prompt holds of the list: about 4,000 tokens. It is
/// also at most a quarter of the budget.
const MAX_BYTES: usize = 16 << 10;

/// The most characters of one description.
const MAX_DESCRIPTION: usize = 1024;

/// The most characters of one name.
const MAX_NAME: usize = 64;

/// The most bytes read of one file. eft logs no more of it.
const HEAD_BYTES: u32 = 8 << 10;

/// Events read at a time.
const PAGE: u32 = 256;

const INTRO: &str = "You have skills: instructions for particular tasks, each in a file. When a \
                     skill fits the task, read its file before you start, and follow it, but what \
                     the user says comes first. A path in a skill is relative to the directory of \
                     its file.";

fn pattern(dir: &str) -> String {
    format!("{dir}/*/SKILL.md")
}

/// The name of the directory of the skill at `path`, if it is one of `dir`.
fn skill_in<'a>(dir: &str, path: &'a str) -> Option<&'a str> {
    let name = path.strip_prefix(dir)?.strip_prefix('/')?;
    let name = name.strip_suffix("/SKILL.md")?;
    (!name.contains('/')).then_some(name)
}

/// The files that the log has for `DIRS`, and the errors.
fn logged(at: Seqno) -> Vec<Value> {
    let mut files: Vec<Value> = Vec::new();
    let mut start = 1;
    while start <= at {
        let events = log_read::read(start, PAGE);
        let Some(last) = events.last() else { break };
        start = last.seq + 1;
        for e in events.iter().filter(|e| e.kind == "context.files") {
            let mut body: Value = serde_json::from_str(&e.body).unwrap_or(Value::Null);
            let Some(new) = body["files"].as_array_mut() else {
                continue;
            };
            for file in new.drain(..) {
                let path = file["path"].as_str().unwrap_or("");
                if DIRS.iter().any(|dir| skill_in(dir, path).is_some()) {
                    files.push(file);
                }
            }
        }
    }
    files
}

/// `text` on one line, and at most `most` characters of it.
fn line(text: &str, most: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// The lines between the first two `---`.
fn front_matter(text: &str) -> Option<Vec<&str>> {
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut front = Vec::new();
    for line in lines {
        if line.trim_end() == "---" {
            return Some(front);
        }
        front.push(line);
    }
    None
}

/// The text of the field `key`, which may go on in the indented lines after
/// it. This is not all of YAML, and takes what YAML refuses but many skills
/// have, such as a `: ` in a description without quotes.
fn field(front: &[&str], key: &str) -> Option<String> {
    let value = |l: &&str| Some(l.strip_prefix(key)?.strip_prefix(':')?.trim().to_string());
    let at = front.iter().position(|l| value(l).is_some())?;
    let first = value(&front[at])?;
    let more = front[at + 1..]
        .iter()
        .take_while(|l| l.is_empty() || l.starts_with([' ', '\t']))
        .map(|l| l.trim());
    // `>` or `|`, perhaps with how to end it: the text is below.
    let block = first.starts_with(['>', '|']);
    let first = if block { "" } else { first.as_str() };
    let text = std::iter::once(first).chain(more).collect::<Vec<_>>();
    let text = text.join(" ").trim().to_string();
    let quoted = |q: char| text.strip_prefix(q).and_then(|t| t.strip_suffix(q));
    let text = match (block, quoted('"'), quoted('\'')) {
        (false, Some(t), _) => t.replace("\\\"", "\"").replace("\\n", " "),
        (false, _, Some(t)) => t.replace("''", "'"),
        _ => text,
    };
    (!text.is_empty()).then_some(text)
}

/// The name and the description of the skill in the directory `dir`, whose
/// file starts with `text`.
fn skill(dir: &str, text: &str) -> Result<(String, String), &'static str> {
    let front = front_matter(text).ok_or("it does not begin with a name and a description")?;
    let about = field(&front, "description").ok_or("it has no description")?;
    let name = field(&front, "name").unwrap_or_else(|| dir.into());
    Ok((line(&name, MAX_NAME), line(&about, MAX_DESCRIPTION)))
}

/// What the prompt says of the skills, in at most about `most` bytes.
fn section(files: &[Value], most: usize, text: impl Fn(&str) -> String) -> String {
    let mut names: Vec<String> = Vec::new();
    let (mut list, mut notes) = (String::new(), String::new());
    let mut left_out = 0;
    for dir in DIRS {
        for file in files {
            let path = file["path"].as_str().unwrap_or("");
            let Some(folder) = skill_in(dir, path) else {
                continue;
            };
            let found = match (file["error"].as_str(), file["content"]["blob"].as_str()) {
                (Some(why), _) => Err(why),
                (_, Some(digest)) => skill(folder, &text(digest)),
                _ => continue,
            };
            let (to, entry) = match found {
                Ok((name, _)) if names.contains(&name) => continue,
                Ok((name, about)) => {
                    let real = file["real"].as_str().unwrap_or(path);
                    let entry = format!("\n- {name}: {about} ({real})");
                    names.push(name);
                    (&mut list, entry)
                }
                Err(why) => {
                    let entry = format!("\n[eft did not load the skill {path}: {why}]");
                    (&mut notes, entry)
                }
            };
            if to.len() + entry.len() > most {
                left_out += 1;
            } else {
                to.push_str(&entry);
            }
        }
    }
    if left_out > 0 {
        notes += &format!("\n[eft left out {left_out} more: the list is too long]");
    }
    if list.is_empty() {
        return notes.trim_start().into();
    }
    format!("{INTRO}{list}{notes}")
}

struct ContextSkills;

impl Guest for ContextSkills {
    fn files() -> Vec<String> {
        DIRS.iter().map(|dir| pattern(dir)).collect()
    }

    fn view(at: Seqno, budget_tokens: u32) -> String {
        // A token counts as four bytes, so this is a quarter of the budget.
        let most = MAX_BYTES.min(budget_tokens as usize);
        section(&logged(at), most, |digest| {
            log_read::blob(digest, HEAD_BYTES).unwrap_or_default()
        })
    }
}

export!(ContextSkills);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_description_is_read_in_each_form_that_skills_have() {
        for (yaml, expected) in [
            ("description: Fill in forms.", "Fill in forms."),
            (
                "description: Use when: a PDF is open",
                "Use when: a PDF is open",
            ),
            ("description: \"Say \\\"hi\\\".\"", "Say \"hi\"."),
            ("description: 'It''s here.'", "It's here."),
            (
                "description: >-\n  Fill in\n\n  forms.\nother: x",
                "Fill in forms.",
            ),
            (
                "description: |\r\n  Fill in\r\n  forms.\r",
                "Fill in forms.",
            ),
            ("description: Fill in\n  forms.\nother: x", "Fill in forms."),
            ("description:\n  Fill in forms.", "Fill in forms."),
        ] {
            let text = format!("---\nname: pdf\n{yaml}\n---\n# PDF\ndescription: no");
            let expected = Ok(("pdf".into(), expected.into()));
            assert_eq!(skill("dir", &text), expected, "{yaml}");
        }
        let unnamed = skill("dir", "---\ndescription: d\n---\n");
        assert_eq!(unnamed, Ok(("dir".into(), "d".into())));
        for text in ["", "# PDF", "---\ndescription: d\n", "---\nname: n\n---\n"] {
            assert!(skill("dir", text).is_err(), "{text}");
        }
        let long = format!("---\ndescription: {}\n---\n", "é".repeat(2000));
        assert_eq!(skill("dir", &long).unwrap().1.chars().count(), 1025);
    }

    fn file(path: &str, text: &str) -> Value {
        let real = path.replace('~', "/home/me");
        json!({"path": path, "real": real, "content": {"blob": text, "size": 1}})
    }

    #[test]
    fn the_skills_of_the_workspace_come_first_and_the_rest_is_said() {
        let of = |about: &str| format!("---\nname: a\ndescription: {about}\n---\n");
        let (home, work) = (of("home"), of("work"));
        let other = "---\ndescription: other\n---\n";
        let files = [
            file("~/.agents/skills/a/SKILL.md", &home),
            file("~/.agents/skills/b/SKILL.md", other),
            file(".agents/skills/a/SKILL.md", &work),
            json!({"path": ".agents/skills/c/SKILL.md", "error": "no"}),
        ];
        let said = section(&files, 1000, str::to_string);
        let list = "\n- a: work (.agents/skills/a/SKILL.md)\
                    \n- b: other (/home/me/.agents/skills/b/SKILL.md)\
                    \n[eft did not load the skill .agents/skills/c/SKILL.md: no]";
        assert_eq!(said, format!("{INTRO}{list}"));
        let said = section(&files, 60, str::to_string);
        assert!(
            said.ends_with("\n[eft left out 1 more: the list is too long]"),
            "{said}"
        );
        assert_eq!(section(&[], 1000, str::to_string), "");
    }

    #[test]
    fn an_error_about_a_whole_pattern_is_said_too() {
        let path = pattern(DIRS[0]);
        assert_eq!(skill_in(DIRS[0], &path), Some("*"));
    }
}
