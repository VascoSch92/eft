//! Default task verifier: runs the commands of a check, and passes a result
//! if each ends with 0 and prints what the check says, to the byte.
//!
//! The commands run the program that is graded, so all that they do in the
//! workspace may be its doing: it can end a test early with 0, print what a
//! test runner prints, or put a module in the place of another. What it
//! can't do is print an answer that it does not have. So a test prints what
//! the program computes, and what is right is in `prints`, which is never in
//! the workspace. A check without it is refused. An answer that is easy to
//! guess, such as `True`, shows nothing, and a program that is right but
//! prints something else too does not pass.
//!
//! A search sees the names of the checks. So a name is one that the check
//! gives, or a number, and never the command: that may have the test in it.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/task-verifier" });

use serde::Deserialize;

/// The rest of the body is the host's.
#[derive(Debug, Deserialize)]
struct Check {
    commands: Vec<Vec<String>>,
    /// What each command prints, in their order.
    #[serde(default)]
    prints: Vec<String>,
    /// A name for each. Without them it is their number.
    #[serde(default)]
    names: Vec<String>,
}

struct GradeTests;

impl Guest for GradeTests {
    fn plan(check: Artifact) -> Result<Vec<GradingCommand>, String> {
        let commands = read(&check.body)?.commands.into_iter();
        // The host holds them to the limits of the environment.
        let timeout_ms = u32::MAX;
        Ok(commands
            .map(|argv| GradingCommand { argv, timeout_ms })
            .collect())
    }

    fn grade(check: Artifact, reports: Vec<CommandReport>) -> Result<Grade, String> {
        let said: Vec<_> = reports
            .iter()
            .map(|r| (r.exit_code, &r.stdout[..]))
            .collect();
        let checks = checks(&read(&check.body)?, &said)?;
        Ok(Grade {
            passed: checks.iter().all(|(_, passed)| *passed),
            checks,
        })
    }
}

export!(GradeTests);

fn read(body: &str) -> Result<Check, String> {
    let check: Check =
        serde_json::from_str(body).map_err(|e| format!("the check can't be read: {e}"))?;
    if check.commands.is_empty() {
        return Err("the check has no command".into());
    }
    if check.prints.len() != check.commands.len() {
        return Err(
            "`prints` has to say what each command prints: a program can forge an exit code".into(),
        );
    }
    if !check.names.is_empty() && check.names.len() != check.commands.len() {
        return Err("`names` has to have one for each command".into());
    }
    if check.prints.iter().any(|text| text.trim().is_empty()) {
        return Err("a command that is to print nothing shows nothing".into());
    }
    Ok(check)
}

/// Each command by its name, and whether it did what the check says.
fn checks(check: &Check, said: &[(Option<i32>, &[u8])]) -> Result<Vec<(String, bool)>, String> {
    if said.len() != check.commands.len() {
        return Err("there is not one report for each command".into());
    }
    let each = check.prints.iter().zip(said).enumerate();
    Ok(each
        .map(|(n, (prints, (code, stdout)))| {
            let name = check.names.get(n).cloned();
            let passed = *code == Some(0) && *stdout == prints.as_bytes();
            (name.unwrap_or_else(|| (n + 1).to_string()), passed)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{checks, read};

    #[test]
    fn a_command_passes_if_it_ends_with_0_and_prints_the_answer() {
        let body = r#"{"task": "t", "commands": [["a", "1"], ["b"]], "prints": ["3\n", "0\n"],
            "names": ["some", "none"]}"#;
        let check = read(body).unwrap();
        let said = |a, b| -> Vec<bool> {
            let checks = checks(&check, &[a, b]).unwrap();
            assert_eq!((&*checks[0].0, &*checks[1].0), ("some", "none"));
            checks.into_iter().map(|(_, passed)| passed).collect()
        };
        let good = (Some(0), &b"0\n"[..]);
        assert_eq!(said((Some(0), b"3\n"), good), [true, true]);
        for bad in [
            (Some(1), &b"3\n"[..]),
            (None, b"3\n"),
            (Some(0), b""),
            (Some(0), b"OK\n3\n"),
            (Some(0), b"3"),
        ] {
            assert_eq!(said(bad, good), [false, true], "{bad:?}");
        }
        assert!(checks(&check, &[good]).is_err());
        let unnamed = read(r#"{"commands": [["python3", "-c", "secret"]], "prints": ["3"]}"#);
        let checks = checks(&unnamed.unwrap(), &[good]).unwrap();
        assert_eq!(checks, [("1".to_string(), false)]);
    }

    #[test]
    fn a_check_that_a_program_could_forge_is_refused() {
        for body in [
            r#"{"commands": [["a"]]}"#,
            r#"{"commands": [["a"], ["b"]], "prints": ["3\n"]}"#,
            r#"{"commands": [["a"]], "prints": ["\n"]}"#,
            r#"{"commands": [], "prints": []}"#,
            r#"{"commands": [["a"]], "prints": ["3"], "names": ["a", "b"]}"#,
            "",
        ] {
            assert!(read(body).is_err(), "{body}");
        }
    }
}
