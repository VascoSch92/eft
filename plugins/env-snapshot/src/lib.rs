//! Default generator of environments: the files that a conversation started
//! from, with the edits that were not committed. They are not copied: the
//! environment names the trajectory that has them.
//!
//! All else is yours to say, in `train.toml`:
//!
//! ```toml
//! [settings.env-snapshot]
//! requires = ["python-3.13", "pytest-8"]
//! limits = { seconds = 900, memory_mb = 2048 }
//! # These may be left out.
//! leave_out = ["notes"]              # files, and directories with all in them
//! must_have = ["pyproject.toml"]     # without them no environment is made
//! accept_omissions = true            # the snapshot itself may lack something
//!
//! [settings.env-snapshot.files]      # put over the others
//! "config/local.toml" = "debug = true"
//! ```
//!
//! There is one such table, whatever repo a conversation was in: it is for the
//! conversations of one repo, and `must_have` refuses the others. A path is
//! written as `a/b`. A file that is put over the others is never executable.
//!
//! It looks at no content of a file. eft does, and refuses to open a workspace
//! with a file whose name often holds secrets or that has one in it.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/generator" });

use std::collections::BTreeMap;

use harness::api::artifact_read::{events, files, get};
use harness::api::generator_settings;
use harness::api::task_types::NewFile;
use serde::Deserialize;
use serde_json::{Value, json};

struct EnvSnapshot;

impl Guest for EnvSnapshot {
    fn kinds() -> GeneratorKinds {
        GeneratorKinds {
            takes: vec![ArtifactKind::Trajectory],
            makes: vec![ArtifactKind::Environment],
        }
    }

    fn generate(inputs: Vec<ArtifactRef>, _seed: u64) -> Result<Vec<ArtifactDraft>, String> {
        let settings = Settings::parse(&generator_settings::get())?;
        // All inputs are of one source, so the first will do.
        let whole = |r: &&ArtifactRef| get(r).is_some_and(|input| from_the_start(&input.body));
        let input = inputs.iter().find(whole).ok_or(NOT_WHOLE)?;
        let start = events(input, 1, 1).unwrap_or_default();
        let start = &start.first().ok_or("the trajectory can't be read")?.body;
        let there = files(input).map(|all| all.into_iter().map(|f| f.path).collect::<Vec<_>>());
        settings.check(start, there.as_deref())?;
        let body = json!({
            "files_from": input.digest,
            "leave_out": settings.leave_out,
            "requires": settings.requires,
            "limits": {
                "seconds": settings.limits.seconds,
                "memory_mb": settings.limits.memory_mb,
            },
        });
        let own = settings.files.into_iter().map(|(path, text)| NewFile {
            path,
            data: text.into_bytes(),
            executable: false,
        });
        Ok(vec![ArtifactDraft {
            kind: ArtifactKind::Environment,
            schema: 1,
            body: body.to_string(),
            files: own.collect(),
        }])
    }
}

export!(EnvSnapshot);

const NOT_WHOLE: &str = "no recorded trajectory has the start of its conversation. eft keeps the files of \
                         that moment alone, so those of a later one can't be made again: record \
                         the conversation from its first event";

/// Whether a trajectory with this body is as it was recorded, from the first
/// event on.
fn from_the_start(body: &str) -> bool {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    body["source"] == "recorded" && body["first"] == 1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    requires: Vec<String>,
    limits: Limits,
    #[serde(default)]
    leave_out: Vec<String>,
    #[serde(default)]
    must_have: Vec<String>,
    #[serde(default)]
    accept_omissions: bool,
    #[serde(default)]
    files: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    seconds: u32,
    memory_mb: u32,
}

impl Settings {
    fn parse(text: &str) -> Result<Settings, String> {
        let wrong = |why: String| format!("[settings.env-snapshot] in train.toml: {why}");
        let settings: Settings = serde_json::from_str(text).map_err(|e| wrong(e.to_string()))?;
        // It would match nothing, and what it is to keep out would get in.
        let plain = |name: &&String| {
            let part = |part: &str| !matches!(part, "" | "." | "..");
            name.split('/').all(part) && !name.contains('*')
        };
        match settings.leave_out.iter().find(|name| !plain(name)) {
            None => Ok(settings),
            Some(name) => Err(wrong(format!(
                "`leave_out` has `{name}`, which is no plain path: name a file or a directory as \
                 `a/b`, with no `/` around it, no `.` or `..`, and no `*`"
            ))),
        }
    }

    /// Whether the files are enough: `start` is the first event of the
    /// conversation, and `there` are the paths of its files, if they are
    /// known.
    fn check(&self, start: &str, there: Option<&[String]>) -> Result<(), String> {
        let start: Value = serde_json::from_str(start).map_err(|e| e.to_string())?;
        let snapshot = &start["snapshot"];
        let Some(there) = there else {
            let why = snapshot["error"].as_str();
            let why = why.unwrap_or("nothing says why");
            return Err(format!(
                "eft did not keep the files that the conversation started from: {why}. Use \
                 another conversation"
            ));
        };
        let left_out = snapshot["left_out"].as_u64().unwrap_or_default();
        let out = |path: &str| {
            let mut all = self.leave_out.iter();
            all.any(|name| {
                let rest = path.strip_prefix(name.as_str());
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        };
        let has =
            |path: &String| self.files.contains_key(path) || there.contains(path) && !out(path);
        if let Some(path) = self.must_have.iter().find(|path| !has(path)) {
            return Err(format!(
                "`{path}` is in `must_have`, and not among the files that the conversation \
                 started from ({left_out} were left out then, and `leave_out` leaves out more). \
                 Give it in [settings.env-snapshot.files]"
            ));
        }
        if left_out > 0 && !self.accept_omissions {
            return Err(format!(
                "{left_out} files or directories of the workspace were not kept when the \
                 conversation started: names that often hold secrets, other repos and what could \
                 not be read. eft does not know which. If the task can do without, set \
                 `accept_omissions = true` in [settings.env-snapshot], and give what it needs in \
                 [settings.env-snapshot.files]"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(more: Value) -> Result<Settings, String> {
        let mut all = json!({"requires": [], "limits": {"seconds": 1, "memory_mb": 1}});
        for (key, value) in more.as_object().unwrap() {
            all[key] = value.clone();
        }
        Settings::parse(&all.to_string())
    }

    #[test]
    fn what_can_not_be_guessed_has_to_be_said() {
        let e = Settings::parse("{}").err().unwrap();
        assert!(
            e.contains("[settings.env-snapshot]") && e.contains("`requires`"),
            "{e}"
        );
        let e = Settings::parse(r#"{"requires": []}"#).err().unwrap();
        assert!(e.contains("`limits`"), "{e}");
        assert!(settings(json!({"must_hvae": []})).is_err());
        for name in ["", "/a", "a/", "./a", "a/../b", "a//b", "a/*", "."] {
            let e = settings(json!({"leave_out": ["b", name]})).err().unwrap();
            assert!(e.contains("no plain path"), "{name}: {e}");
        }
        settings(json!({"leave_out": ["a/.b", "..c"]})).unwrap();
        assert!(settings(json!({"limits": {"seconds": 1, "memory_mb": 1, "cpu": 1}})).is_err());
    }

    #[test]
    fn what_is_missing_is_said_with_what_to_do() {
        let there = ["a.txt".to_string(), "notes/b.txt".to_string()];
        let check = |more: Value, left_out: u64| {
            let start = json!({"snapshot": {"commit": "1", "left_out": left_out}}).to_string();
            settings(more).unwrap().check(&start, Some(&there))
        };
        check(json!({"must_have": ["a.txt", "notes/b.txt"]}), 0).unwrap();
        check(json!({"must_have": ["c"], "files": {"c": "x"}}), 0).unwrap();
        check(
            json!({"must_have": ["notes/b.txt"], "leave_out": ["note"]}),
            0,
        )
        .unwrap();
        for more in [
            json!({"must_have": ["c"]}),
            json!({"must_have": ["notes/b.txt"], "leave_out": ["notes"]}),
            json!({"must_have": ["a.txt"], "leave_out": ["a.txt"]}),
        ] {
            let e = check(more, 0).unwrap_err();
            assert!(
                e.contains("is in `must_have`") && e.contains(".files]"),
                "{e}"
            );
        }
        let e = check(json!({}), 2).unwrap_err();
        assert!(
            e.starts_with("2 files") && e.contains("accept_omissions"),
            "{e}"
        );
        check(json!({"accept_omissions": true}), 2).unwrap();

        let none = r#"{"snapshot": {"left_out": 0, "error": "too many files"}}"#;
        let e = settings(json!({})).unwrap().check(none, None).unwrap_err();
        assert!(e.contains("too many files"), "{e}");
    }
}
