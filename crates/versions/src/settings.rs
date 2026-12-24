//! Changing a value of `eft.toml`, as one commit on `main`.

use toml_edit::{DocumentMut, Item, Value};
use types::Commit;

use crate::bump::Index;
use crate::gate::{MAIN, said};
use crate::{Error, Versions, git};

const FILE: &str = "eft.toml";

/// What a value of `eft.toml` becomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setting {
    Text(String),
    Number(u32),
    /// Its line goes.
    Gone,
}

/// `text` with the value at `path` changed, as `["model", "name"]`. The
/// rest stays as it was written, with its comments.
fn change(text: &str, path: &[&str], to: &Setting) -> Result<String, Error> {
    let invalid = |e: toml_edit::TomlError| Error::Manifest(e.to_string());
    let none = || Error::Manifest(format!("there is no `{}`", path.join(".")));
    let mut all: DocumentMut = text.parse().map_err(invalid)?;
    let (key, tables) = path.split_last().ok_or_else(none)?;
    let mut table = all.as_item_mut();
    for name in tables {
        table = table.get_mut(name).ok_or_else(none)?;
    }
    let table = table.as_table_like_mut().ok_or_else(none)?;
    let mut value: Value = match to {
        Setting::Text(text) => text.as_str().into(),
        Setting::Number(n) => i64::from(*n).into(),
        Setting::Gone => {
            table.remove(key);
            return Ok(all.to_string());
        }
    };
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(was) => {
            // The comment on its line stays.
            *value.decor_mut() = was.decor().clone();
            *was = value;
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
    Ok(all.to_string())
}

impl Versions {
    /// Changes the value at `path` of `eft.toml`, as one commit on `main`
    /// that says `message`. `None` if it has that value.
    ///
    /// Fails, and changes nothing, if the version that runs is not the
    /// last of `main`, if `eft.toml` has changes that are not committed,
    /// or if it would no longer be read.
    pub fn set(&self, path: &[&str], to: &Setting, message: &str) -> Result<Option<Commit>, Error> {
        let mut head = git(&self.git_dir);
        head.args(["symbolic-ref", "-q", "HEAD"]);
        if !said(head, "symbolic-ref").is_ok_and(|head| head == MAIN) {
            let why = "an earlier version runs; `eft rollback main` runs the latest again";
            return Err(Error::Source(why.into()));
        }
        if self.changed(&self.source)?.iter().any(|f| f == FILE) {
            let why = "it has changes that are not committed; commit them first";
            return Err(Error::Manifest(why.into()));
        }
        let base = self.resolve(MAIN)?;
        let was = String::from_utf8(self.read(&base, FILE)?)
            .map_err(|e| Error::Manifest(e.to_string()))?;
        let text = change(&was, path, to)?;
        if text == was {
            return Ok(None);
        }
        let index = Index::new(self, "set");
        index.read(&base)?;
        index.add(FILE, text.as_bytes())?;
        let commit = self.commit(&index.tree()?, &base, message)?;
        self.manifest(&commit)?;
        if !self.land(&commit, &base)? {
            let why = "main moved meanwhile: try again";
            return Err(Error::Source(why.into()));
        }
        Ok(Some(commit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_value_changes_and_the_rest_stays_as_written() {
        let text = "# yours\n[model]\nname = \"a\"   # the name\n\
                    key = { secret = \"s\", header = \"h\" }  # sent\n\n\
                    [budget] # a turn\ntokens = 5 # in and out\n";
        let to = |path: &[&str], to| change(text, path, &to).unwrap();
        assert_eq!(
            to(&["model", "name"], Setting::Text("b \"c\"".into())),
            text.replace("\"a\"", "'b \"c\"'")
        );
        assert_eq!(
            to(&["model", "key", "secret"], Setting::Text("t".into())),
            text.replace("\"s\"", "\"t\"")
        );
        assert_eq!(
            to(&["budget", "tokens"], Setting::Number(7)),
            text.replace("= 5", "= 7")
        );
        assert_eq!(
            to(&["budget", "tokens"], Setting::Gone),
            text.replace("tokens = 5 # in and out\n", "")
        );
        // One that is not there yet, in a table and before all of them.
        assert_eq!(
            to(&["budget", "wall_ms"], Setting::Number(9)),
            format!("{text}wall_ms = 9\n")
        );
        let first = to(&["ask_ms"], Setting::Number(9));
        assert!(first.starts_with("ask_ms = 9\n"), "{first}");
        assert!(first.ends_with(text), "{first}");
        // With no table for it, nothing is made up.
        assert!(change(text, &["none", "x"], &Setting::Number(1)).is_err());
    }
}
