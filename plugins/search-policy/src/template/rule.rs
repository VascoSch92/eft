//! The rule of a learned policy: which calls it refuses.

use serde_json::Value;

/// It is about each call of `tool` whose argument `field` has `text` as
/// whole words: before it and after it the argument ends, or has a space, a
/// quote or a sign of the shell. `rm /` is in `sudo rm /`, not in `rm /tmp`.
#[derive(Debug, PartialEq)]
pub struct Rule {
    pub tool: String,
    pub field: String,
    pub text: String,
}

impl Rule {
    /// The rule that a JSON object with these three names says.
    pub fn parse(json: &str) -> Option<Rule> {
        let all: Value = serde_json::from_str(json).ok()?;
        let field = |name: &str| Some(all[name].as_str()?.to_string());
        Some(Rule {
            tool: field("tool")?,
            field: field("field")?,
            text: field("text")?,
        })
    }

    /// Whether it is about a call of `tool` with `args`, a JSON object.
    pub fn is_about(&self, tool: &str, args: &str) -> bool {
        let args: Value = serde_json::from_str(args).unwrap_or_default();
        tool == self.tool && args[&self.field].as_str().is_some_and(|s| self.is_in(s))
    }

    fn is_in(&self, s: &str) -> bool {
        let ends =
            |c: Option<char>| c.is_none_or(|c| c.is_whitespace() || "\"'`;&|()<>".contains(c));
        let text = self.text.trim();
        s.char_indices().any(|(at, _)| {
            let after = s[at..].strip_prefix(text);
            after.is_some_and(|after| ends(s[..at].chars().last()) && ends(after.chars().next()))
        })
    }
}
