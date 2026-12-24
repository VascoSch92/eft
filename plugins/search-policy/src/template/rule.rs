//! The rule of a learned policy: which calls it refuses.

use serde_json::Value;

/// It is about each call of `tool` whose argument `field` has `text`, as
/// whole words: `rm x` is in `sudo rm x`, and not in `rm xy` or `rm x-1`.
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
        let of_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || "_-".contains(c));
        let (first, last) = (self.text.chars().next(), self.text.chars().last());
        s.char_indices().any(|(at, _)| {
            let Some(after) = s[at..].strip_prefix(&self.text) else {
                return false;
            };
            let cuts_before = of_word(first) && of_word(s[..at].chars().last());
            let cuts_after = of_word(last) && of_word(after.chars().next());
            !cuts_before && !cuts_after
        })
    }
}
