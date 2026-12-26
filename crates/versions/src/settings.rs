//! Changing a value of `eft.toml`, as one commit on `main`.

use toml_edit::{Array, DocumentMut, Item, Table, Value};
use types::Commit;

use crate::bump::{Index, take_out};
use crate::gate::{MAIN, said};
use crate::{Error, KeyEntry, McpServer, Versions, git};

const FILE: &str = "eft.toml";

/// The plugin that uses the MCP servers of `eft.toml`.
pub const MCP_TOOL: &str = "tool-mcp";

/// The plugin that tells the agent of your skills.
pub const SKILLS: &str = "context-skills";

/// Whether an MCP server may have this name and URL, or why not.
pub fn check_server(name: &str, url: &str) -> Result<(), String> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    if name.is_empty() || !name.bytes().all(plain) {
        return Err("a server's name has only letters, digits, `-` and `_`".into());
    }
    if !gateway::encrypted_or_local(url) {
        return Err("a server's URL starts with https://, or http:// on this machine".into());
    }
    Ok(())
}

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
    let none = || Error::Manifest(format!("there is no `{}`", path.join(".")));
    let mut all = parse(text)?;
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

fn parse(text: &str) -> Result<DocumentMut, Error> {
    text.parse()
        .map_err(|e: toml_edit::TomlError| Error::Manifest(e.to_string()))
}

/// `text` with the server `name`, and with [`MCP_TOOL`] among the tools.
fn with_server(text: &str, name: &str, server: &McpServer) -> Result<String, Error> {
    let odd = |what: &str| Error::Manifest(format!("{what} is not as eft writes it"));
    let mut all = parse(text)?;
    let servers = all.entry("mcp").or_insert_with(|| {
        let mut table = Table::new();
        // No line `[mcp]` before the first server's.
        table.set_implicit(true);
        Item::Table(table)
    });
    let servers = servers.as_table_mut().ok_or_else(|| odd("[mcp]"))?;
    if servers.contains_key(name) {
        let why = format!("there is an MCP server `{name}` already");
        return Err(Error::Manifest(why));
    }
    let mut table = Table::new();
    table.decor_mut().set_prefix("\n");
    table.insert("url", server.url.as_str().into());
    if let Some(about) = &server.about {
        table.insert("about", about.as_str().into());
    }
    if let Some(key) = &server.key {
        if *key == KeyEntry::bearer(key.secret.clone()) {
            table.insert("key", key.secret.as_str().into());
        } else {
            let mut entry = toml_edit::InlineTable::new();
            entry.insert("secret", key.secret.as_str().into());
            entry.insert("header", key.header.as_str().into());
            entry.insert("prefix", key.prefix.as_str().into());
            table.insert("key", Item::Value(entry.into()));
        }
    }
    servers.insert(name, Item::Table(table));
    bind(&mut all, "tools", MCP_TOOL)?;
    Ok(all.to_string())
}

/// Puts the plugin `name` in the list `slot` of `[plugins]`, if it is not
/// there.
fn bind(all: &mut DocumentMut, slot: &str, name: &str) -> Result<(), Error> {
    let odd = |what: &str| Error::Manifest(format!("{what} is not as eft writes it"));
    let plugins = all.get_mut("plugins").and_then(Item::as_table_like_mut);
    let names = plugins
        .ok_or_else(|| odd("[plugins]"))?
        .entry(slot)
        .or_insert(Item::Value(Array::new().into()));
    let names = names
        .as_array_mut()
        .ok_or_else(|| odd(&format!("plugins.{slot}")))?;
    if !names.iter().any(|n| n.as_str() == Some(name)) {
        names.push(name);
    }
    Ok(())
}

/// `text` with [`SKILLS`] in the context, or without it.
fn with_skills(text: &str, on: bool) -> Result<String, Error> {
    let mut all = parse(text)?;
    if on {
        bind(&mut all, "context", SKILLS)?;
    } else if let Some(names) = all["plugins"]["context"].as_array_mut() {
        take_out(names, |name| name == SKILLS);
    }
    Ok(all.to_string())
}

/// `text` without the server `name`. With the last one, [`MCP_TOOL`] goes
/// from the tools too: it has nothing to do then.
fn without_server(text: &str, name: &str) -> Result<String, Error> {
    let mut all = parse(text)?;
    let servers = all.get_mut("mcp").and_then(Item::as_table_like_mut);
    let left = servers.and_then(|s| s.remove(name).map(|_| s.len()));
    let Some(left) = left else {
        return Err(Error::Manifest(format!("there is no MCP server `{name}`")));
    };
    if left == 0 {
        all.remove("mcp");
        if let Some(tools) = all["plugins"]["tools"].as_array_mut() {
            take_out(tools, |tool| tool == MCP_TOOL);
        }
    }
    Ok(all.to_string())
}

impl Versions {
    /// Adds the MCP server `name` to `eft.toml`, and [`MCP_TOOL`] to its
    /// tools, as [`set`](Self::set) changes a value.
    pub fn add_mcp(&self, name: &str, server: &McpServer) -> Result<Commit, Error> {
        check_server(name, &server.url).map_err(Error::Source)?;
        self.has(&self.resolve(MAIN)?, MCP_TOOL)?;
        let message = format!("Add the MCP server {name}");
        let added = self.edit(&message, |text| with_server(text, name, server))?;
        Ok(added.expect("a server more is a change"))
    }

    /// Takes the MCP server `name` out of `eft.toml`, in the same way.
    pub fn remove_mcp(&self, name: &str) -> Result<Commit, Error> {
        let message = format!("Remove the MCP server {name}");
        let removed = self.edit(&message, |text| without_server(text, name))?;
        Ok(removed.expect("a server less is a change"))
    }

    /// Tells the agent of your skills from now on, or no more, in the same
    /// way. `None` if it is so already.
    pub fn set_skills(&self, on: bool) -> Result<Option<Commit>, Error> {
        if on {
            self.has(&self.resolve(MAIN)?, SKILLS)?;
        }
        let message = format!("Turn skills {}", if on { "on" } else { "off" });
        self.edit(&message, |text| with_skills(text, on))
    }

    /// Fails if `commit` has no plugin `name`, one that eft ships.
    pub fn has(&self, commit: &Commit, name: &str) -> Result<(), Error> {
        if self.installed(commit)?.iter().any(|p| p.name == name) {
            return Ok(());
        }
        let why = format!("the source has no plugin `{name}`; `eft bump` brings it");
        Err(Error::Source(why))
    }

    /// Changes the value at `path` of `eft.toml`, as one commit on `main`
    /// that says `message`. `None` if it has that value.
    ///
    /// Fails, and changes nothing, if the version that runs is not the
    /// last of `main`, if `eft.toml` has changes that are not committed,
    /// or if it would no longer be read.
    pub fn set(&self, path: &[&str], to: &Setting, message: &str) -> Result<Option<Commit>, Error> {
        self.edit(message, |text| change(text, path, to))
    }

    /// Makes `eft.toml` what `to` makes of it, as `set` says.
    fn edit(
        &self,
        message: &str,
        to: impl FnOnce(&str) -> Result<String, Error>,
    ) -> Result<Option<Commit>, Error> {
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
        let text = to(&was)?;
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

    #[test]
    fn the_first_server_binds_the_tool_and_the_last_one_unbinds_it() {
        let text =
            "[plugins]\ntools = [\"tool-fs\"]  # what it does\n\n[budget]\nmodel_calls = 5\n";
        let server = |key: Option<KeyEntry>| McpServer {
            url: "https://a.example/mcp".into(),
            about: Some("issues".into()),
            key,
        };
        let one = with_server(text, "a", &server(Some(KeyEntry::bearer("k".into())))).unwrap();
        assert_eq!(
            one,
            text.replace("\"tool-fs\"", "\"tool-fs\", \"tool-mcp\"")
                + "\n[mcp.a]\nurl = \"https://a.example/mcp\"\nabout = \"issues\"\nkey = \"k\"\n"
        );
        let odd = KeyEntry {
            secret: "k".into(),
            header: "x-key".into(),
            prefix: String::new(),
        };
        let two = with_server(&one, "b", &server(Some(odd.clone()))).unwrap();
        // What is written is read as the same.
        #[derive(serde::Deserialize)]
        struct Read {
            mcp: std::collections::BTreeMap<String, McpServer>,
        }
        let read: Read = toml::from_str(&two).unwrap();
        assert_eq!(read.mcp["a"], server(Some(KeyEntry::bearer("k".into()))));
        assert_eq!(read.mcp["b"], server(Some(odd)));
        assert!(with_server(&two, "a", &server(None)).is_err());

        assert_eq!(without_server(&two, "b").unwrap(), one);
        assert_eq!(without_server(&one, "a").unwrap(), text);
        assert!(without_server(&one, "c").is_err());
    }

    #[test]
    fn skills_go_on_and_off_and_the_rest_stays_as_written() {
        let off = "[plugins]\ncontext = [\"a\"]  # what it adds\ntools = []\n";
        let on = off.replace("[\"a\"]", "[\"a\", \"context-skills\"]");
        assert_eq!(with_skills(off, true).unwrap(), on);
        assert_eq!(with_skills(&on, true).unwrap(), on);
        assert_eq!(with_skills(&on, false).unwrap(), off);
        assert_eq!(with_skills(off, false).unwrap(), off);
        // With no list yet.
        let none = "[plugins]\ntools = []\n";
        assert_eq!(with_skills(none, false).unwrap(), none);
        let one = format!("{none}context = [\"context-skills\"]\n");
        assert_eq!(with_skills(none, true).unwrap(), one);
    }

    #[test]
    fn a_server_has_a_plain_name_and_a_safe_url() {
        assert!(check_server("my-server_2", "https://a.example/mcp").is_ok());
        assert!(check_server("a", "http://localhost:8080/mcp").is_ok());
        for (name, url) in [
            ("", "https://a.example"),
            ("a.b", "https://a.example"),
            ("a b", "https://a.example"),
            ("a", "http://a.example"),
            ("a", "a.example"),
        ] {
            assert!(check_server(name, url).is_err(), "{name} {url}");
        }
    }
}
