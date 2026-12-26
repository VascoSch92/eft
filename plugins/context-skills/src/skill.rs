//! What a skill says of itself: the start of its `SKILL.md`. The settings of
//! eft read this file too, so that they list what the prompt does.

/// The most characters of one description.
const MAX_DESCRIPTION: usize = 1024;

/// The most characters of one name.
const MAX_NAME: usize = 64;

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
pub fn skill(dir: &str, text: &str) -> Result<(String, String), &'static str> {
    let front = front_matter(text).ok_or("it does not begin with a name and a description")?;
    let about = field(&front, "description").ok_or("it has no description")?;
    let name = field(&front, "name").unwrap_or_else(|| dir.into());
    Ok((line(&name, MAX_NAME), line(&about, MAX_DESCRIPTION)))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
