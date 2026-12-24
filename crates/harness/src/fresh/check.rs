//! The check of a task: whether it can be trusted, and what it says of a
//! run (docs/17, "Fresh runs").
//!
//! A grading has a workspace of its own, opened after the run: a copy of the
//! files that the run left, with those of the check put over them. The
//! plugin that grades is that of the recipe on `main`. It sees the check and
//! what the commands printed, and runs nothing. No fix, right or wrong, is
//! ever in a workspace of the agent or of its grading.

use std::cell::Cell;
use std::path::Path;
use std::process::{self, Stdio};
use std::time::{Duration, Instant};

use gateway::{Command, File, WorkspaceSpec, left_in};
use host::{Artifact, CommandReport, TaskVerifier};
use kernel::{Exclusion, Grade};
use serde::Deserialize;
use types::{Digest, RunEnd};

use super::{Agent, ExecutionPlan, Input, Run, Runs, TaskBody, fits};
use crate::Error;

/// How many commands one check may have.
const COMMANDS: usize = 100;

/// What the host reads of a check. The rest is the grader's.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifierBody {
    /// The one task that it checks.
    task: Digest,
    #[serde(default)]
    needs: Vec<String>,
    /// One of its files: a patch with a known fix.
    reference: String,
    /// More of them: patches that don't fix it.
    #[serde(default)]
    wrong: Vec<String>,
    #[serde(rename = "commands")]
    _commands: serde::de::IgnoredAny,
    #[serde(default, rename = "prints")]
    _prints: serde::de::IgnoredAny,
}

/// A case whose check can be trusted on a plan. Only [`Runs::admit`] makes
/// one, and it holds what was admitted, so nothing can be put in its place.
#[derive(Clone, Debug)]
pub struct Case {
    plan: ExecutionPlan,
    task: Input,
    environment: Input,
    verifier: Input,
    /// The files of the check that go into a workspace: no fix is one.
    tests: Vec<File>,
    /// The build of the plugin that grades.
    grader: Digest,
}

/// Whether a case can be run on a plan, and if not, why. It is yours: the
/// reason may tell what is in the check.
#[derive(Clone, Debug)]
pub struct Admission {
    pub task: Digest,
    pub environment: Digest,
    pub verifier: Digest,
    pub plan: Digest,
    /// The build of the plugin that graded.
    pub grader: Digest,
    /// How often each result was graded.
    pub repeats: u32,
    /// The wrong fixes that the check was tried on.
    pub wrong: Vec<String>,
    pub case: Result<Case, Exclusion>,
}

impl Runs {
    fn grader(&self) -> Result<&(String, Digest, TaskVerifier), Error> {
        let lacks = || Error::Recipe("it lacks plugins.task_verifier, which grades a run".into());
        self.grader.as_ref().ok_or_else(lacks)
    }

    /// Tries the check of a task on `plan`: it has to fail on the initial
    /// files and with each wrong fix, to pass with the known one, and to say
    /// the same each time. No model is called.
    ///
    /// [`Error::Refused`] if the three or the plan don't fit. Whatever else
    /// goes wrong is a reason not to run the case, and is in the answer.
    pub fn admit(
        &self,
        plan: &ExecutionPlan,
        task: &Input,
        environment: &Input,
        verifier: &Input,
    ) -> Result<Admission, Error> {
        let (_, grader, _) = self.grader()?;
        let body: VerifierBody = verifier.read("verifier")?;
        if body.task != task.digest {
            let why = format!("the verifier checks the task {}, not this one", body.task.0);
            return Err(Error::Refused(why));
        }
        fits("task", &task.read::<TaskBody>("task")?.needs, environment)?;
        fits("verifier", &body.needs, environment)?;
        let patch = |name: &String| match verifier.files.iter().find(|f| f.path == *name) {
            Some(file) => Ok((name.clone(), &file.data[..])),
            None => Err(Error::Refused(format!("the verifier has no file `{name}`"))),
        };
        let known = patch(&body.reference)?;
        let wrong = body.wrong.iter().map(patch);
        let wrong = wrong.collect::<Result<Vec<_>, _>>()?;
        let fix = |file: &&File| file.path == body.reference || body.wrong.contains(&file.path);
        let tests = verifier.files.iter().filter(|file| !fix(file));
        let case = Case {
            plan: plan.clone(),
            task: task.clone(),
            environment: environment.clone(),
            verifier: verifier.clone(),
            tests: tests.cloned().collect(),
            grader: grader.clone(),
        };

        // At least twice, or nothing would show that it is flaky.
        let repeats = self.reproduce.max(2);
        let tried = match self.provider.version() {
            Err(why) => Err(Exclusion::NoGrade(why.to_string())),
            Ok(version) => {
                if self.planned(environment, version, &plan.runtime)? != *plan {
                    return Err(super::other_plan());
                }
                let fixed = |patch: &[u8]| self.patched(&case, patch);
                let grade = |files: &[File]| self.grade(&case, files);
                try_check(&environment.files, known, &wrong, repeats, &fixed, &grade)
            }
        };
        Ok(Admission {
            task: task.digest.clone(),
            environment: environment.digest.clone(),
            verifier: verifier.digest.clone(),
            plan: plan.digest(),
            grader: grader.clone(),
            repeats,
            wrong: body.wrong,
            case: tried.map(|()| case),
        })
    }

    /// Runs `agent` on `case` once, as [`Runs::run`] does, and grades what
    /// it left. A check that gives no grade is no failed task: the report
    /// says so.
    pub fn measure(&self, agent: &Agent, case: &Case) -> Result<Run, Error> {
        if self.grader()?.1 != case.grader {
            let why = "the case was admitted with another build of the task verifier";
            return Err(Error::Refused(why.into()));
        }
        let mut run = self.run(agent, &case.plan, &case.task, &case.environment)?;
        if let Some(workspace) = &run.workspace {
            let left = left_in(Path::new(workspace.dir())).map_err(|e| e.to_string());
            match left.and_then(|left| self.grade(case, &left)) {
                Ok(grade) => run.report.grade = Some(grade),
                Err(why) => (run.report.end, run.report.why) = (RunEnd::Ungraded, Some(why)),
            }
        }
        Ok(run)
    }

    /// The grade of a result, which is `files`, in a new workspace. An
    /// error is no grade.
    fn grade(&self, case: &Case, files: &[File]) -> Result<Grade, String> {
        let (_, _, grader) = self.grader().map_err(|e| e.to_string())?;
        let check = Artifact {
            schema: case.verifier.schema,
            body: case.verifier.body.clone(),
            parents: Vec::new(),
        };
        let commands = grader.plan(&check).map_err(|crash| crash.to_string())??;
        if commands.is_empty() || commands.len() > COMMANDS {
            let n = commands.len();
            return Err(format!("it has {n} commands, not 1 to {COMMANDS}"));
        }
        let spec = WorkspaceSpec {
            files: &put_over(files, &case.tests),
            runtime: &case.plan.runtime,
            memory_mb: case.plan.limits.memory_mb.get(),
        };
        let workspace = self.provider.open(&spec).map_err(|e| e.to_string())?;
        // One time for all of them, as a run has it.
        let end = Instant::now() + Duration::from_secs(case.plan.limits.seconds.get().into());
        let mut reports = Vec::new();
        for command in commands {
            let time = Duration::from_millis(command.timeout_ms.into());
            let deadline = end.min(Instant::now() + time);
            let stopped = Cell::new(false);
            let late = || {
                stopped.set(Instant::now() >= deadline);
                stopped.get().then(|| "its time is up".to_string())
            };
            let command = Command {
                argv: command.argv,
                cwd: workspace.dir().into(),
                stdin: Vec::new(),
                secrets: Vec::new(),
            };
            let claims = kernel::undeclared();
            let ran = workspace.exec(&command, &claims, &[], &late, &|_, _| {});
            reports.push(match ran {
                Ok(report) => CommandReport {
                    exit_code: Some(report.exit_code),
                    stdout: report.stdout,
                    stderr: report.stderr,
                },
                Err(_) if stopped.get() => CommandReport {
                    exit_code: None,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                },
                Err(why) => return Err(why.to_string()),
            });
        }
        let grade = grader.grade(&check, &reports);
        let grade = grade.map_err(|crash| crash.to_string())??;
        Ok(Grade {
            passed: grade.passed,
            checks: grade.checks,
        })
    }

    /// The initial files with a patch applied to them, by git.
    fn patched(&self, case: &Case, patch: &[u8]) -> Patched {
        // A repo that the environment brings has settings, and git would run
        // the programs in them.
        let repo = |f: &File| f.path.split('/').any(|n| n.eq_ignore_ascii_case(".git"));
        let files = case.environment.files.iter().cloned();
        let (repo, mut files): (Vec<File>, Vec<File>) = files.partition(repo);
        // Named as no file of the environment, and gone before it is read.
        let name = format!("{}.patch", case.verifier.digest.0.replace(':', "-"));
        files.push(File {
            path: name.clone(),
            data: patch.to_vec(),
            executable: false,
        });
        let spec = WorkspaceSpec {
            files: &files,
            runtime: &case.plan.runtime,
            memory_mb: case.plan.limits.memory_mb.get(),
        };
        let workspace = self.provider.open(&spec).map_err(|e| e.to_string())?;
        let dir = Path::new(workspace.dir());
        let mut git = process::Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        let out = git
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(dir))
            .current_dir(dir)
            .args(["apply", &name])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("git: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().into());
        }
        let mut files = left_in(dir).map_err(|e| e.to_string())?;
        files.retain(|file| file.path != name);
        files.extend(repo);
        Ok(files)
    }
}

/// `files` with `tests` put over them. What is in the way of a test goes,
/// also a file where it needs a directory.
fn put_over(files: &[File], tests: &[File]) -> Vec<File> {
    let in_the_way = |file: &File| {
        let path = Path::new(&file.path);
        let of =
            |test: &File| path.starts_with(&test.path) || Path::new(&test.path).starts_with(path);
        tests.iter().any(of)
    };
    let kept = files.iter().filter(|file| !in_the_way(file));
    kept.chain(tests).cloned().collect()
}

/// A patch, by its name in the check.
type Named<'a> = (String, &'a [u8]);

/// The files that a patch makes, or why it makes none.
type Patched = Result<Vec<File>, String>;

/// Whether a check can be trusted: `grade` says what it gives for a result,
/// and `fixed` makes one from a patch.
fn try_check(
    start: &[File],
    known: Named,
    wrong: &[Named],
    repeats: u32,
    fixed: &dyn Fn(&[u8]) -> Patched,
    grade: &dyn Fn(&[File]) -> Result<Grade, String>,
) -> Result<(), Exclusion> {
    let each = |files: &[File]| -> Result<Vec<Grade>, Exclusion> {
        let grades = (0..repeats).map(|_| grade(files));
        grades.collect::<Result<_, _>>().map_err(Exclusion::NoGrade)
    };
    let of = |(name, patch): &Named| {
        let files = fixed(patch);
        each(
            &files
                .map_err(|why| Exclusion::NoGrade(format!("`{name}` is no patch of it: {why}")))?,
        )
    };
    let (start, known) = (each(start)?, of(&known)?);
    let wrong = wrong.iter().map(|w| Ok((w.0.clone(), of(w)?)));
    kernel::trusted(&start, &known, &wrong.collect::<Result<Vec<_>, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, text: &str) -> File {
        File {
            path: path.into(),
            data: text.into(),
            executable: false,
        }
    }

    #[test]
    fn a_test_replaces_whatever_is_in_its_way() {
        let tests = [file("tests/a.py", "real"), file("data/x", "real")];
        let left = [
            file("a.py", "work"),
            file("tests/a.py", "weak"),
            file("tests/b.py", "work"),
            file("tests/a.py/c", "weak"),
            file("data", "weak"),
            file("data2", "work"),
        ];
        let graded = put_over(&left, &tests);
        let of = |text: &str| -> Vec<&str> {
            let of = graded.iter().filter(|f| f.data == text.as_bytes());
            of.map(|f| f.path.as_str()).collect()
        };
        assert_eq!(of("work"), ["a.py", "tests/b.py", "data2"]);
        assert_eq!(of("real"), ["tests/a.py", "data/x"]);
        assert!(of("weak").is_empty());
    }

    /// Each result is graded `repeats` times, on the files that its patch
    /// makes, and one grade that differs is enough.
    #[test]
    fn a_check_that_changes_its_mind_is_not_trusted() {
        let start = [file("a", "start")];
        let wrong = [("w".to_string(), &b"wrong"[..])];
        let fixed = |patch: &[u8]| Ok(vec![file("a", std::str::from_utf8(patch).unwrap())]);
        let go = |odd: usize, no_grade: bool| {
            let n = Cell::new(0);
            let grade = |files: &[File]| {
                n.set(n.get() + 1);
                if n.get() == odd && no_grade {
                    return Err("no engine".into());
                }
                let passed = (files[0].data == b"right") != (n.get() == odd);
                let checks = vec![("new".into(), passed), ("old".into(), true)];
                Ok(Grade { passed, checks })
            };
            let known = ("k".to_string(), &b"right"[..]);
            let said = try_check(&start, known, &wrong, 3, &fixed, &grade);
            (said, n.get())
        };
        assert_eq!(go(0, false), (Ok(()), 9));
        for odd in 1..=9 {
            let (said, _) = go(odd, false);
            assert!(matches!(said, Err(Exclusion::Flaky(_))), "{odd}: {said:?}");
            let no_grade = Err(Exclusion::NoGrade("no engine".into()));
            assert_eq!(go(odd, true), (no_grade, odd));
        }
    }
}
