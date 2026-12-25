//! Makes the check of a task from regression tests that you chose: a
//! verifier of schema 1 (docs/17), as `grade-tests` grades it.
//!
//! The tests, the known fix and the wrong ones are in the crate, in
//! `src/chosen.rs`: a generator has no settings. As eft ships it there are
//! none. Copy its directory to a name of your own, such as
//! `plugins/my-tests`, choose them there, name that in `generators` of
//! `train.toml`, and commit both. Leave the `name` in its `Cargo.toml` as it
//! is, which the lock file has too. `eft bump` would write over a change to
//! this one.
//!
//! What is in the crate is private: no search is shown it. Leave it out of
//! what an agent works on, if that is its own source. Nor write or open it
//! in a conversation with the agent that you train: that keeps it, and can
//! be made into a task.
//!
//! What it makes is a proposal. Whether the check can be trusted is found
//! out when eft admits the case.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/generator" });

mod chosen;

use harness::api::artifact_read::get;
use harness::api::task_types::NewFile;
use serde_json::{Value, json};

/// A command that runs a test, and what it prints if the program is right.
///
/// The test has to print what the program computes, and not whether that is
/// right: the answer is for `prints` alone. What is in a file of the test,
/// the program that is graded can read. An answer that is easy to guess,
/// such as `True` or `OK`, shows nothing. It is compared to the byte, so a
/// right program that prints something else too does not pass: run the test
/// so that only the answer is on stdout.
pub struct Test {
    /// A search sees it, so it must not say what is tested for.
    pub name: &'static str,
    pub argv: &'static [&'static str],
    pub prints: &'static str,
}

/// The check of one task.
pub struct Case {
    /// The prompt of the task, to the letter. It is no digest: another seed
    /// or another eft gives the same task another one.
    pub prompt: &'static str,
    /// What the tests need of the environment.
    pub needs: &'static [&'static str],
    /// Some that fail before the fix, and some that hold what works.
    pub tests: &'static [Test],
    /// The files of the tests, by their path in the workspace. They are put
    /// over those of a run. None is executable: run a script with `sh`.
    pub files: &'static [(&'static str, &'static [u8])],
    /// A patch with a known fix.
    pub reference: &'static [u8],
    /// Patches that don't fix it, or that break something else.
    pub wrong: &'static [&'static [u8]],
}

const REFERENCE: &str = "reference.patch";

/// The check of the task with this digest.
fn draft(task: &str, case: &Case) -> ArtifactDraft {
    let wrong = |n: usize| format!("wrong-{}.patch", n + 1);
    let fixes = case.wrong.iter().enumerate();
    let fixes = fixes.map(|(n, patch)| (wrong(n), *patch));
    let files = case
        .files
        .iter()
        .map(|(path, data)| (path.to_string(), *data));
    let files = files.chain([(REFERENCE.to_string(), case.reference)]);
    let each = |of: fn(&Test) -> Value| case.tests.iter().map(of).collect::<Value>();
    ArtifactDraft {
        kind: ArtifactKind::Verifier,
        schema: 1,
        body: json!({
            "task": task,
            "needs": case.needs,
            "commands": each(|t| json!(t.argv)),
            "prints": each(|t| json!(t.prints)),
            "names": each(|t| json!(t.name)),
            "reference": REFERENCE,
            "wrong": (0..case.wrong.len()).map(wrong).collect::<Vec<_>>(),
        })
        .to_string(),
        files: files
            .chain(fixes)
            .map(|(path, data)| NewFile {
                path,
                data: data.into(),
                executable: false,
            })
            .collect(),
    }
}

/// A check for each of `cases` that is of the task with this digest and body.
fn drafts(cases: &[Case], task: &str, body: &str) -> Result<Vec<ArtifactDraft>, String> {
    let body: Value = serde_json::from_str(body).map_err(|e| format!("the task: {e}"))?;
    let of = cases.iter().filter(|case| body["prompt"] == case.prompt);
    Ok(of.map(|case| draft(task, case)).collect())
}

struct VerifyTests;

impl Guest for VerifyTests {
    fn kinds() -> GeneratorKinds {
        GeneratorKinds {
            takes: vec![ArtifactKind::Task],
            makes: vec![ArtifactKind::Verifier],
        }
    }

    fn generate(inputs: Vec<ArtifactRef>, _seed: u64) -> Result<Vec<ArtifactDraft>, String> {
        if chosen::CASES.is_empty() {
            return Err("no test is chosen: src/chosen.rs of its crate says how".into());
        }
        let mut all = Vec::new();
        for task in &inputs {
            let body = get(task).ok_or("the task is not there")?.body;
            all.extend(drafts(chosen::CASES, &task.digest, &body)?);
        }
        Ok(all)
    }
}

export!(VerifyTests);

#[cfg(test)]
mod tests {
    use super::*;

    const CASE: Case = Case {
        prompt: "fix it",
        needs: &["python-3.13"],
        tests: &[
            Test {
                name: "some",
                argv: &["python3", "t.py"],
                prints: "3\n",
            },
            Test {
                name: "none",
                argv: &["python3", "u.py"],
                prints: "0\n",
            },
        ],
        files: &[("t.py", b"test")],
        reference: b"fix",
        wrong: &[b"a", b"b"],
    };

    #[test]
    fn the_tests_and_the_fixes_are_in_one_check() {
        let made = draft("sha256:22b1", &CASE);
        let body: Value = serde_json::from_str(&made.body).unwrap();
        let is = json!({
            "task": "sha256:22b1", "needs": ["python-3.13"],
            "commands": [["python3", "t.py"], ["python3", "u.py"]],
            "prints": ["3\n", "0\n"], "names": ["some", "none"],
            "reference": "reference.patch", "wrong": ["wrong-1.patch", "wrong-2.patch"],
        });
        assert_eq!(body, is);
        let files = made.files.iter().map(|f| (&*f.path, &f.data[..]));
        let are: [(&str, &[u8]); 4] = [
            ("t.py", b"test"),
            ("reference.patch", b"fix"),
            ("wrong-1.patch", b"a"),
            ("wrong-2.patch", b"b"),
        ];
        assert_eq!(files.collect::<Vec<_>>(), are);
    }

    #[test]
    fn a_task_gets_the_checks_that_were_chosen_for_it() {
        let other = Case {
            prompt: "fix it.",
            ..CASE
        };
        let cases = [CASE, other, CASE];
        let made = |body| drafts(&cases, "sha256:22b1", body).map(|all| all.len());
        assert_eq!(made(r#"{"prompt": "fix it"}"#), Ok(2));
        assert_eq!(made(r#"{"prompt": "fix it."}"#), Ok(1));
        assert_eq!(made(r#"{"prompt": "fix"}"#), Ok(0));
        assert_eq!(made(r#"{"needs": []}"#), Ok(0));
        assert!(made("no").is_err());
    }
}
