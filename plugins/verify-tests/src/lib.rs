//! Makes the check of a task from regression tests that were chosen: a
//! verifier of schema 1 (docs/17), as `grade-tests` grades it.
//!
//! It is a function and no plugin yet: eft has no `generator` world. A
//! plugin that chooses the tests calls it for its draft.

use serde_json::json;

/// A command that runs a test, and what it prints if the program is right.
///
/// The test has to print what the program computes, and not whether that is
/// right: the answer is for `prints` alone. What is in a file of the test,
/// the program that is graded can read. An answer that is easy to guess,
/// such as `True` or `OK`, shows nothing. It is compared to the byte, so a
/// right program that prints something else too does not pass: run the test
/// so that only the answer is on stdout.
#[derive(Clone, Debug)]
pub struct Test {
    /// A search sees it, so it must not say what is tested for.
    pub name: String,
    pub argv: Vec<String>,
    pub prints: String,
}

/// A file, by its path in the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub data: Vec<u8>,
    pub executable: bool,
}

/// What a check is made from.
#[derive(Clone, Debug)]
pub struct Selected {
    /// The digest of the task that it checks.
    pub task: String,
    pub needs: Vec<String>,
    /// Some that fail before the fix, and some that hold what works.
    pub tests: Vec<Test>,
    /// The files that they need. They are put over those of a run.
    pub files: Vec<File>,
    /// A patch with a known fix.
    pub reference: Vec<u8>,
    /// Patches that don't fix it, or that break something else.
    pub wrong: Vec<Vec<u8>>,
}

/// The body and the files of the check. An error says what is wrong.
pub fn package(from: Selected) -> Result<(String, Vec<File>), String> {
    if from.tests.is_empty() {
        return Err("no test was chosen".into());
    }
    if let Some(test) = from.tests.iter().find(|t| t.prints.trim().is_empty()) {
        return Err(format!(
            "`{}` prints nothing that could be checked",
            test.name
        ));
    }
    let fix = |path: String, data| File {
        path,
        data,
        executable: false,
    };
    let reference = "reference.patch".to_string();
    let wrong = (1..=from.wrong.len()).map(|n| format!("wrong-{n}.patch"));
    let wrong: Vec<String> = wrong.collect();
    let mut files = from.files;
    files.push(fix(reference.clone(), from.reference));
    files.extend(
        wrong
            .iter()
            .cloned()
            .zip(from.wrong)
            .map(|(p, d)| fix(p, d)),
    );
    for (n, file) in files.iter().enumerate() {
        if files[..n].iter().any(|other| other.path == file.path) {
            return Err(format!("two files are named `{}`", file.path));
        }
    }
    let names: Vec<_> = from.tests.iter().map(|t| &t.name).collect();
    let commands: Vec<_> = from.tests.iter().map(|t| &t.argv).collect();
    let prints: Vec<_> = from.tests.iter().map(|t| &t.prints).collect();
    let body = json!({
        "task": from.task, "needs": from.needs, "commands": commands, "prints": prints,
        "names": names,
        "reference": reference, "wrong": wrong,
    });
    Ok((body.to_string(), files))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected() -> Selected {
        Selected {
            task: "sha256:22b1".into(),
            needs: vec!["python-3.13".into()],
            tests: vec![Test {
                name: "some".into(),
                argv: vec!["python3".into(), "t.py".into()],
                prints: "3\n".into(),
            }],
            files: vec![File {
                path: "t.py".into(),
                data: b"test".to_vec(),
                executable: true,
            }],
            reference: b"fix".to_vec(),
            wrong: vec![b"a".to_vec(), b"b".to_vec()],
        }
    }

    #[test]
    fn the_tests_and_the_fixes_are_in_one_check() {
        let (body, files) = package(selected()).unwrap();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        let is = json!({
            "task": "sha256:22b1", "needs": ["python-3.13"],
            "commands": [["python3", "t.py"]], "prints": ["3\n"], "names": ["some"],
            "reference": "reference.patch", "wrong": ["wrong-1.patch", "wrong-2.patch"],
        });
        assert_eq!(body, is);
        let files: Vec<_> = files.iter().map(|f| (&*f.path, &f.data[..])).collect();
        let are: [(&str, &[u8]); 4] = [
            ("t.py", b"test"),
            ("reference.patch", b"fix"),
            ("wrong-1.patch", b"a"),
            ("wrong-2.patch", b"b"),
        ];
        assert_eq!(files, are);
    }

    #[test]
    fn what_would_make_no_check_is_refused() {
        let none = Selected {
            tests: vec![],
            ..selected()
        };
        assert!(package(none).unwrap_err().contains("no test"));
        let mut blank = selected();
        blank.tests[0].prints = "\n".into();
        assert!(package(blank).unwrap_err().contains("`some`"));
        let mut twice = selected();
        twice.files[0].path = "wrong-2.patch".into();
        assert!(package(twice).unwrap_err().contains("wrong-2.patch"));
    }
}
