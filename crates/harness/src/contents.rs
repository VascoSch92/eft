//! Whether something that leaves a conversation has a secret in it (docs/17,
//! "Fresh runs").
//!
//! All that a plugin of training reads of a conversation, and what a fresh run
//! starts with, is looked at here, so no plugin can leave it out. What has a
//! secret in it is kept back whole: with the secret alone replaced it would no
//! longer be what happened. It is a net, and no guarantee: it finds the
//! secrets that `eft.toml` names, as they are, and a few formats that nothing
//! else looks like. It guesses at nothing, since a false alarm costs a task.

use std::path::Path;

use gateway::{Secret, Secrets};
use serde_json::Value;
use versions::{Manifest, Versions};

use crate::Error;

/// A value that is shorter is not looked for: it could be a word.
const SHORTEST: usize = 8;

/// The tokens that start with something that nothing else does: what each is,
/// its start, and how many characters follow at least.
const TOKENS: [(&str, &str, usize); 17] = [
    ("a GitHub token", "ghp_", 36),
    ("a GitHub token", "gho_", 36),
    ("a GitHub token", "ghu_", 36),
    ("a GitHub token", "ghs_", 36),
    ("a GitHub token", "ghr_", 36),
    ("a GitHub token", "github_pat_", 60),
    ("a GitLab token", "glpat-", 20),
    ("a Slack token", "xoxb-", 40),
    ("a Slack token", "xoxp-", 40),
    ("a Slack token", "xoxa-", 40),
    ("a Slack token", "xoxs-", 40),
    ("a Stripe key", "sk_live_", 24),
    ("a Stripe key", "rk_live_", 24),
    ("an npm token", "npm_", 36),
    ("a PyPI token", "pypi-AgEIcHlwaS5vcmc", 40),
    ("the key of a model provider", "sk-ant-", 40),
    ("the key of a model provider", "sk-proj-", 40),
];

/// What a private key in PEM starts with, whatever its kind.
const PEM: &[u8] = b"-----BEGIN ";

/// What to look for.
pub struct Contents {
    /// The secrets that `eft.toml` names, by name.
    known: Vec<(String, Secret)>,
    /// `fresh.secret_files` of the recipe.
    allowed: Vec<String>,
}

impl Contents {
    /// What to look for in what the agent at `source` trains on, as its
    /// `main` says. `secrets` are asked for those that its `eft.toml` names.
    pub fn open(source: &Path, secrets: &dyn Secrets) -> Result<Contents, Error> {
        let versions = Versions::open(source)?;
        let main = versions.resolve("refs/heads/main")?;
        let recipe = train::Recipe::parse(&versions.recipe_file(&main)?.text)?;
        let allowed = recipe.fresh.map_or(vec![], |fresh| fresh.secret_files);
        Ok(Contents::of(&versions.manifest(&main)?, secrets, &allowed))
    }

    /// The formats alone, but for the files that are `allowed`.
    pub(crate) fn formats(allowed: &[String]) -> Contents {
        Contents {
            known: Vec::new(),
            allowed: allowed.to_vec(),
        }
    }

    /// The same, and the secrets that `manifest` names. They stay in here: a
    /// reason has the name of one alone.
    pub(crate) fn of(manifest: &Manifest, secrets: &dyn Secrets, allowed: &[String]) -> Contents {
        let servers = manifest.mcp.values().map(|server| &server.key);
        let keys = [&manifest.model.key].into_iter().chain(servers).flatten();
        let known = keys.filter_map(|key| {
            let secret = secrets.resolve(&key.secret)?;
            (secret.expose().len() >= SHORTEST).then(|| (key.secret.clone(), secret))
        });
        Contents {
            known: known.collect(),
            ..Contents::formats(allowed)
        }
    }

    /// The files that may be read although their names often hold secrets.
    pub(crate) fn allowed(&self) -> &[String] {
        &self.allowed
    }

    /// Why nobody may read the file at `path`, if it has a secret in it. One
    /// of the owner's own is never allowed.
    pub(crate) fn file(&self, path: &str, data: &[u8]) -> Option<String> {
        if let Some(name) = self.own(data) {
            return Some(format!(
                "`{path}` has your secret `{name}` in it: leave it out"
            ));
        }
        let what = format(data).filter(|_| !self.allowed.iter().any(|a| a == path))?;
        Some(format!(
            "`{path}` has what looks like {what} in it: leave it out, or name it in \
             fresh.secret_files if the agent may read it"
        ))
    }

    /// What secret is in `text`, if there is one.
    pub(crate) fn text(&self, text: &str) -> Option<String> {
        let own = self.own(text.as_bytes());
        own.map(|name| format!("your secret `{name}`"))
            .or_else(|| format(text.as_bytes()).map(|what| format!("what looks like {what}")))
    }

    /// `body`, a JSON text, with null in place of each string that has a
    /// secret in it, and of an object with one in a name. Then also what the
    /// first of them had.
    pub(crate) fn body(&self, body: String) -> (String, Option<String>) {
        let mut had = None;
        // What is no JSON is looked at as it is.
        let mut value = serde_json::from_str(&body).unwrap_or_else(|_| Value::from(&*body));
        self.keep_back(&mut value, &mut had);
        match had {
            None => (body, None),
            had => (value.to_string(), had),
        }
    }

    fn keep_back(&self, value: &mut Value, had: &mut Option<String>) {
        match value {
            Value::String(text) => {
                if let Some(what) = self.text(text) {
                    *value = Value::Null;
                    had.get_or_insert(what);
                }
            }
            Value::Array(all) => all.iter_mut().for_each(|v| self.keep_back(v, had)),
            Value::Object(all) => {
                all.values_mut().for_each(|v| self.keep_back(v, had));
                if let Some(what) = all.keys().find_map(|name| self.text(name)) {
                    *value = Value::Null;
                    had.get_or_insert(what);
                }
            }
            _ => {}
        }
    }

    /// The name of the owner's secret that is in `data`.
    fn own(&self, data: &[u8]) -> Option<&str> {
        let is_in = |(_, secret): &&(String, Secret)| {
            let value = secret.expose().as_bytes();
            data.windows(value.len()).any(|part| part == value)
        };
        self.known.iter().find(is_in).map(|(name, _)| &**name)
    }
}

/// What the first secret in `data` of a well-known format is.
fn format(data: &[u8]) -> Option<&'static str> {
    (0..data.len()).find_map(|i| {
        let rest = &data[i..];
        match rest[0] {
            b'-' => private_key(rest).then_some("a private key"),
            b'g' | b'n' | b'p' | b'r' | b's' | b'x' if starts(&data[..i]) => token(rest),
            _ => None,
        }
    })
}

/// Whether a word may start after `before`. Where a text has a JSON text in
/// it, the end of a line is `\n` there.
fn starts(before: &[u8]) -> bool {
    match before {
        [.., b'\\', b'n' | b'r' | b't'] => true,
        [.., last] => !last.is_ascii_alphanumeric() && *last != b'_',
        [] => true,
    }
}

fn token(rest: &[u8]) -> Option<&'static str> {
    TOKENS.iter().find_map(|(what, start, least)| {
        let tail = rest.strip_prefix(start.as_bytes())?;
        let ends = |b: &u8| !b.is_ascii_alphanumeric() && !b"-_".contains(b);
        let tail = &tail[..tail.iter().position(ends).unwrap_or(tail.len())];
        // In a manual it is `ghp_xxxx…`.
        let real = tail.iter().any(|b| *b != tail[0]);
        (tail.len() >= *least && real).then_some(*what)
    })
}

/// Whether a private key in PEM starts here. Code that only names its first
/// line has none.
fn private_key(rest: &[u8]) -> bool {
    let Some(rest) = rest.strip_prefix(PEM) else {
        return false;
    };
    let Some(end) = rest.iter().take(40).position(|b| *b == b'-') else {
        return false;
    };
    let (kind, rest) = rest.split_at(end);
    if !kind.ends_with(b"PRIVATE KEY") && !kind.ends_with(b"PRIVATE KEY BLOCK") {
        return false;
    }
    // An old one has its cipher first.
    let rest = &rest[..rest.len().min(256)];
    let base64 = |b: &u8| b.is_ascii_alphanumeric() || b"+/=".contains(b);
    rest.split(|b| !base64(b)).any(|line| line.len() >= 40)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As random as a real one looks, and made here: no scanner finds it in
    /// this file.
    fn random(n: usize) -> String {
        let all = b"q7Zk2MvX9tBw4LrJ8sNd3HfY6cPg5TaR";
        (0..n).map(|i| char::from(all[i * 7 % 32])).collect()
    }

    fn pem(kind: &str, head: &str) -> String {
        let line = "-".repeat(5);
        format!(
            "{line}BEGIN {kind}{line}\n{head}{}\n{line}END {kind}{line}\n",
            random(64)
        )
    }

    fn none() -> Contents {
        Contents::formats(&[])
    }

    #[test]
    fn each_format_is_found_wherever_it_is() {
        let mut all: Vec<_> = TOKENS
            .iter()
            .map(|(what, start, least)| (*what, format!("{start}{}", random(*least))))
            .collect();
        for kind in ["PRIVATE KEY", "RSA PRIVATE KEY", "OPENSSH PRIVATE KEY"] {
            all.push(("a private key", pem(kind, "")));
        }
        all.push(("a private key", pem("PGP PRIVATE KEY BLOCK", "\n")));
        let cipher = "Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0123456789ABCDEF\n\n";
        all.push(("a private key", pem("RSA PRIVATE KEY", cipher)));
        for (what, secret) in all {
            let text = format!("a = \"{secret}\"");
            let inner = Value::from(format!("x\n{secret}")).to_string();
            for text in [&secret, &text, &inner] {
                let found = none().text(text).unwrap();
                assert_eq!(found, format!("what looks like {what}"));
            }
            let mut bytes = vec![0, 0xff];
            bytes.extend(text.as_bytes());
            assert!(none().file("a", &bytes).unwrap().contains(what));
        }
    }

    #[test]
    fn what_only_resembles_one_is_no_alarm() {
        let line = "-".repeat(5);
        for text in [
            format!("ghp_{}", random(35)),
            format!("ghp_{}", "x".repeat(36)),
            format!("aghp_{}", random(36)),
            "the task-proj-of-a-name-that-goes-on-and-on-and-on-for-long".into(),
            format!("if text.starts_with(\"{line}BEGIN PRIVATE KEY{line}\") {{"),
            format!("{line}BEGIN PRIVATE KEY{line}\n...\n{line}END PRIVATE KEY{line}"),
            pem("CERTIFICATE", ""),
            pem("PUBLIC KEY", ""),
            random(400),
            String::new(),
        ] {
            assert_eq!(none().text(&text), None, "{text}");
        }
    }

    #[test]
    fn a_secret_of_the_owner_is_named_and_not_shown() {
        let value = format!("own-{}", random(20));
        let contents = Contents {
            known: vec![("model".into(), Secret::new(value.clone()))],
            allowed: vec!["ok".into()],
        };
        let found = contents.text(&format!("use {value} here")).unwrap();
        assert!(found.contains("`model`") && !found.contains(&value));
        // The owner allows a format, and never that.
        let token = format!("ghp_{}", random(36));
        assert_eq!(contents.file("ok", token.as_bytes()), None);
        assert!(contents.file("ok", value.as_bytes()).is_some());
        assert!(contents.file("no", token.as_bytes()).is_some());

        let body = serde_json::json!({"a": [{"text": value, "size": 20}], "b": "x"});
        let (body, had) = contents.body(body.to_string());
        assert_eq!(body, r#"{"a":[{"size":20,"text":null}],"b":"x"}"#);
        assert_eq!(had, Some(found));
        let named = format!(r#"[{{"{value}": 1}}]"#);
        assert_eq!(contents.body(named).0, "[null]");
        assert_eq!(contents.body("[1, 2]".into()), ("[1, 2]".into(), None));
        assert_eq!(contents.body(value.clone()).0, "null");
    }
}
