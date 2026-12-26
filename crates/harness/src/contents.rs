//! Whether something that leaves a conversation has a secret in it (docs/17,
//! "Fresh runs").
//!
//! All that a plugin of training reads of a conversation, and what a fresh run
//! starts with, is looked at here, so no plugin can leave it out. What has a
//! secret in it is kept back whole: with the secret alone replaced it would no
//! longer be what happened. It is a net, and no guarantee: it finds the
//! secrets of the owner, as they are, and a few formats that nothing
//! else looks like. It guesses at nothing, since a false alarm costs a task.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use event_log::line_digest;
use gateway::{Secret, Secrets};
use serde_json::Value;
use types::Digest;
use versions::{Manifest, Versions};

use crate::Error;

/// The tokens that start with something that nothing else does: what each is,
/// its start, and how many characters follow at least.
const TOKENS: [(&str, &str, usize); 22] = [
    ("a GitHub token", "ghp_", 36),
    ("a GitHub token", "gho_", 36),
    ("a GitHub token", "ghu_", 36),
    ("a GitHub token", "ghs_", 36),
    ("a GitHub token", "ghr_", 36),
    ("a GitHub token", "github_pat_", 22),
    ("a GitLab token", "glpat-", 20),
    ("a Slack token", "xoxb-", 40),
    ("a Slack token", "xoxp-", 40),
    ("a Slack token", "xoxa-", 40),
    ("a Slack token", "xoxs-", 40),
    ("a Slack token", "xapp-", 40),
    ("a Stripe key", "sk_live_", 24),
    ("a Stripe key", "rk_live_", 24),
    ("an npm token", "npm_", 36),
    ("a PyPI token", "pypi-AgEIcHlwaS5vcmc", 40),
    ("a Google API key", "AIza", 35),
    ("a Hugging Face token", "hf_", 34),
    ("the key of a model provider", "sk-ant-", 40),
    ("the key of a model provider", "sk-or-v1-", 40),
    ("the key of a model provider", "sk-proj-", 40),
    ("the key of a model provider", "sk-svcacct-", 40),
];

/// What a private key in PEM starts with, whatever its kind.
const PEM: &[u8] = b"-----BEGIN ";

/// What to look for.
pub struct Contents {
    /// The secrets that `eft.toml` names, by name.
    known: Vec<(String, Secret)>,
    /// Those of them that are not looked for, and why, for the owner.
    unknown: Vec<String>,
    /// All that the owner has: it says only whether one is there.
    all: Option<Arc<dyn Secrets>>,
    /// `fresh.secret_files` of the recipe.
    allowed: Vec<String>,
    kept_back: Mutex<KeptBack>,
}

/// What was kept back so far, for the owner.
#[derive(Default)]
struct KeptBack {
    /// What the first of them had, with the name of the secret.
    first: Option<String>,
    /// Each text and file, however often a plugin asked for it.
    all: HashSet<Digest>,
}

impl Contents {
    /// What to look for in what the agent at `source` trains on, as its
    /// `main` says, with the owner's `secrets`.
    pub fn open(source: &Path, secrets: Arc<dyn Secrets>) -> Result<Contents, Error> {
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
            unknown: Vec::new(),
            all: None,
            allowed: allowed.to_vec(),
            kept_back: Mutex::default(),
        }
    }

    /// The same, and the owner's `secrets`. They stay in here: a reason has
    /// the name of one alone, if `manifest` names it.
    pub(crate) fn of(
        manifest: &Manifest,
        secrets: Arc<dyn Secrets>,
        allowed: &[String],
    ) -> Contents {
        let servers = manifest.mcp.values().map(|server| &server.key);
        let keys = [&manifest.model.key].into_iter().chain(servers).flatten();
        let mut contents = Contents::formats(allowed);
        for name in keys.map(|key| &key.secret) {
            let why = match secrets.resolve(name) {
                Some(secret) if secret.expose().len() >= Secret::SHORTEST => {
                    contents.known.push((name.clone(), secret));
                    continue;
                }
                Some(_) => format!("is shorter than {} bytes", Secret::SHORTEST),
                None => "is not set".into(),
            };
            let why = format!("your secret `{name}`, which eft.toml names, {why}");
            if !contents.unknown.contains(&why) {
                contents.unknown.push(why);
            }
        }
        contents.all = Some(secrets);
        contents
    }

    /// The secrets that `eft.toml` names and that are not looked for, each
    /// with why.
    pub(crate) fn unknown(&self) -> &[String] {
        &self.unknown
    }

    /// The files that may be read although their names often hold secrets.
    pub(crate) fn allowed(&self) -> &[String] {
        &self.allowed
    }

    /// Why nobody may read the file at `path`, if it has a secret in it. One
    /// of the owner's own is never allowed.
    pub(crate) fn file(&self, path: &str, data: &[u8]) -> Option<String> {
        if let Some(what) = self.own(data) {
            return Some(format!("`{path}` has {what} in it: leave it out"));
        }
        let what = format(data).filter(|_| !self.allowed.iter().any(|a| a == path))?;
        self.keeps(data, || format!("what looks like {what}"));
        Some(format!(
            "`{path}` has what looks like {what} in it: leave it out, or name it in \
             fresh.secret_files if the agent may read it"
        ))
    }

    /// What secret is in `text`, if there is one.
    pub(crate) fn text(&self, text: &str) -> Option<String> {
        let data = text.as_bytes();
        self.own(data).or_else(|| {
            let what = format!("what looks like {}", format(data)?);
            self.keeps(data, || what.clone());
            Some(what)
        })
    }

    /// Notes that `data` is kept back, and what the first had.
    fn keeps(&self, data: &[u8], what: impl FnOnce() -> String) {
        let kept = self.kept_back.lock();
        let mut kept = kept.unwrap_or_else(PoisonError::into_inner);
        kept.first.get_or_insert_with(what);
        kept.all.insert(line_digest(data));
    }

    /// How many texts and files were kept back, and what the first had, if
    /// there is one. It can name a secret that `eft.toml` does not, so it is
    /// for the owner alone.
    pub(crate) fn kept_back(&self) -> Option<(usize, String)> {
        let kept = self.kept_back.lock();
        let kept = kept.unwrap_or_else(PoisonError::into_inner);
        Some((kept.all.len(), kept.first.clone()?))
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

    /// Which secret of the owner is in `data`.
    fn own(&self, data: &[u8]) -> Option<String> {
        let known = self.known.iter().find(|(_, secret)| secret.is_in(data));
        if let Some((name, _)) = known {
            let what = format!("your secret `{name}`");
            self.keeps(data, || what.clone());
            return Some(what);
        }
        let all = self.all.as_ref().filter(|all| all.any_in(data))?;
        let other = || "one of your secrets".to_string();
        self.keeps(data, || {
            let name = all.name_in(data);
            name.map_or_else(other, |name| format!("your secret `{name}`"))
        });
        Some(other())
    }
}

/// What the first secret in `data` of a well-known format is.
fn format(data: &[u8]) -> Option<&'static str> {
    (0..data.len()).find_map(|i| {
        let rest = &data[i..];
        match rest[0] {
            b'-' => private_key(rest).then_some("a private key"),
            b'A' | b'g' | b'h' | b'n' | b'p' | b'r' | b's' | b'x' if starts(&data[..i]) => {
                token(rest)
            }
            _ => None,
        }
    })
}

/// Whether a word may start after `before`: also after a character that is
/// written as `\n`, `\u0022` or `%3D`, and after a
/// colour of a terminal.
fn starts(before: &[u8]) -> bool {
    let coded = |lead: &[u8], digits: usize| {
        let (rest, code) = before.split_at(before.len().saturating_sub(digits));
        rest.ends_with(lead) && code.iter().all(u8::is_ascii_hexdigit)
    };
    match before {
        [.., b'\\', b'n' | b'r' | b't'] | [] => true,
        [.., last] if !last.is_ascii_alphanumeric() && *last != b'_' => true,
        _ => coded(b"%", 2) || coded(b"\\u", 4) || coloured(before),
    }
}

/// Whether it ends with `ESC[…m`, or `ESC[K` that comes with it, raw or as
/// JSON has it.
fn coloured(before: &[u8]) -> bool {
    let Some(codes) = before.strip_suffix(b"m").or(before.strip_suffix(b"K")) else {
        return false;
    };
    let code = |b: &u8| b.is_ascii_digit() || *b == b';';
    let start = codes.iter().rposition(|b| !code(b)).map_or(0, |i| i + 1);
    let escapes: [&[u8]; 3] = [b"\x1b[", b"\\u001b[", b"\\u001B["];
    escapes.iter().any(|esc| codes[..start].ends_with(esc))
}

fn token(rest: &[u8]) -> Option<&'static str> {
    TOKENS.iter().find_map(|(what, start, least)| {
        let tail = rest.strip_prefix(start.as_bytes())?;
        let more: &[u8] = match *start {
            // That of an app is `ghs_<id>_<JWT>`.
            "ghs_" => b"-_.",
            // The others have no `_` later: a name in code has.
            start if start.ends_with('_') => b"",
            _ => b"-_",
        };
        let ends = |b: &u8| !b.is_ascii_alphanumeric() && !more.contains(b);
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
    // An old one has its cipher first. Where a text has a JSON text in it, the
    // end of a line is `\n` there.
    let rest = String::from_utf8_lossy(&rest[..rest.len().min(256)]);
    let rest = rest.replace("\\r", "\n").replace("\\n", "\n");
    let around = |c: char| c.is_whitespace() || "\"'\\,".contains(c);
    // A tool can put something in front of each line, as a diff does.
    let code = |c: char| c.is_ascii_alphanumeric() || "+/=".contains(c);
    let end = |line| str::rsplit(line, |c| !code(c)).next().unwrap_or_default();
    let lines = rest
        .lines()
        .skip(1)
        .map(|line| end(line.trim_matches(around)));
    // Not what stands in for one, nor a word of code.
    let real = |line: &&str| line.len() >= 16 && line.bytes().any(|b| b != line.as_bytes()[0]);
    lines.filter(real).map(str::len).sum::<usize>() >= 40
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
        // An app's, with its id and a JWT.
        let jwt = [36, 200, 86].map(|n| format!("ey{}", random(n))).join(".");
        all.push(("a GitHub token", format!("ghs_1234567_{jwt}")));
        for kind in ["PRIVATE KEY", "RSA PRIVATE KEY", "OPENSSH PRIVATE KEY"] {
            all.push(("a private key", pem(kind, "")));
        }
        all.push(("a private key", pem("PGP PRIVATE KEY BLOCK", "\n")));
        let cipher = "Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0123456789ABCDEF\n\n";
        all.push(("a private key", pem("RSA PRIVATE KEY", cipher)));
        let key = random(64);
        let short = [&key[..20], &key[20..40], &key[40..60], &key[60..]];
        let line = "-".repeat(5);
        all.push((
            "a private key",
            format!("{line}BEGIN PRIVATE KEY{line}\n{}\n", short.join("\n")),
        ));
        // As a tool puts it out: a diff, `cat -n`, `grep -n`, a quote.
        let key = pem("PRIVATE KEY", "");
        for front in ["-", "     2\t", "2:", "a/key.pem-2-", "> ", "# "] {
            let lines: Vec<_> = key.lines().map(|line| format!("{front}{line}")).collect();
            all.push(("a private key", lines.join("\n")));
        }
        for (what, secret) in all {
            let text = format!("a = \"{secret}\"");
            let inner = Value::from(format!("x\n{secret}")).to_string();
            let coloured = format!("\x1b[1;32m{secret}\x1b[0m");
            let in_json = Value::from(&*coloured).to_string();
            let empty = format!("\x1b[m\x1b[K{secret}");
            let coded = [format!("k%3D{secret}"), format!("\\u0022{secret}")];
            for text in [&secret, &text, &inner, &coloured, &in_json, &empty]
                .into_iter()
                .chain(&coded)
            {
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
            format!("[32mghp_{}", random(36)),
            "hf_a_function_with_a_name_that_goes_on_and_on".into(),
            format!("{line}BEGIN PRIVATE KEY{line}\nput the text of your own key here, all of it"),
            "the task-proj-of-a-name-that-goes-on-and-on-and-on-for-long".into(),
            format!("if text.starts_with(\"{line}BEGIN PRIVATE KEY{line}\") {{"),
            format!("{line}BEGIN PRIVATE KEY{line}\n...\n{line}END PRIVATE KEY{line}"),
            format!(
                "grep '{line}BEGIN PRIVATE KEY{line}' /srv/{0} /srv/{0}",
                random(30)
            ),
            format!("{line}BEGIN PRIVATE KEY{line}\n{}\n", "x".repeat(64)),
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
            ..Contents::formats(&["ok".into()])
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

    /// Those that `eft.toml` does not name have no name here either.
    #[test]
    fn all_that_the_secret_file_has_is_looked_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("own/secrets.toml");
        let value = format!("a \"b\"\n{}", random(20));
        crate::FileSecrets::set(&path, "other", &value).unwrap();
        crate::FileSecrets::set(&path, "short", "a word").unwrap();
        let all = crate::FileSecrets::open(&path).unwrap();
        let contents = Contents {
            all: Some(Arc::new(Arc::new(all))),
            ..none()
        };
        let once = Value::from(&*value).to_string();
        let twice = Value::from(&*once).to_string();
        for text in [&value, &once, &twice] {
            let found = contents.text(&format!("x{text}"));
            assert_eq!(found.unwrap(), "one of your secrets");
        }
        // The owner learns which, and each text counts once.
        assert!(contents.text(&format!("x{value}")).is_some());
        let told = (3, "your secret `other`".to_string());
        assert_eq!(contents.kept_back(), Some(told));
        assert_eq!(contents.text("a word"), None);
    }
}
