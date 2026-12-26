//! The check of a task: whether it can be trusted, and what it says of a
//! run (docs/17, "Fresh runs").
//!
//! A grading has a workspace of its own, opened after the run: a copy of the
//! files that the run left, with those of the check put over them. The
//! plugin that grades is that of the recipe on `main`. It sees the check and
//! what the commands printed, and runs nothing. No fix, right or wrong, is
//! ever in a workspace of the agent or of its grading.

use std::cell::Cell;
use std::io::{self, Write};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use gateway::{CUT, Command, File, WorkspaceSpec, left_in};
use host::{Artifact, CommandReport, TaskVerifier};
use kernel::{Exclusion, Grade};
use serde::Deserialize;
use train::Access;
use types::{ArtifactKind, ArtifactRef, Digest, GateCase, RunEnd};

use super::{Agent, ExecutionPlan, Input, Run, Runs, TaskBody, fits, no_secrets_in};
use crate::Error;
use crate::snapshot::{git, output};

/// How many commands one check may have.
const COMMANDS: usize = 100;

/// How much of each output of a command the grader gets, and of all of them
/// together: with more, a program could take the grader over its memory.
const OUTPUT: usize = 1 << 20;
const GRADED: usize = 16 << 20;

/// How long git may take for one patch (W1).
const APPLIES: Duration = Duration::from_secs(60);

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
    #[serde(default, rename = "names")]
    _names: serde::de::IgnoredAny,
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

impl Case {
    /// What says which case it is, and on what plan.
    pub(crate) fn named(&self) -> GateCase {
        GateCase {
            task: self.task.digest.clone(),
            environment: self.environment.digest.clone(),
            verifier: self.verifier.digest.clone(),
            plan: serde_json::to_value(&self.plan).expect("a plan is JSON"),
        }
    }
}

impl Runs {
    /// The builds of the resolver and of what grades.
    pub(crate) fn builds(&self) -> Result<[Digest; 2], Error> {
        Ok([self.resolver.1.clone(), self.grader()?.1.clone()])
    }

    /// The case that `named` names, which was admitted already with what
    /// grades now. `None` if something of it is gone, or if its plan is no
    /// longer what this recipe and this provider carry out. Nothing is run, and
    /// no resolver is asked.
    pub(crate) fn again(&self, access: &Access, named: &GateCase) -> Result<Option<Case>, Error> {
        let digests = [&named.task, &named.environment, &named.verifier];
        let kinds = [
            ArtifactKind::Task,
            ArtifactKind::Environment,
            ArtifactKind::Verifier,
        ];
        let read = |(kind, digest): (_, &Digest)| {
            let digest = digest.clone();
            Input::stored(&self.registry, access, &ArtifactRef { kind, digest })
        };
        let read = kinds.into_iter().zip(digests).map(read);
        // It was revoked, or a file of it was redacted.
        let read: Vec<_> = match read.collect() {
            Ok(read) => read,
            Err(Error::Refused(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let [task, environment, verifier] = &read[..] else {
            unreachable!("there are three")
        };
        // Another eft may have written another plan.
        let Ok(plan) = serde_json::from_value::<ExecutionPlan>(named.plan.clone()) else {
            return Ok(None);
        };
        let version = self.provider.version()?;
        match self.planned(environment, version, &plan.runtime) {
            Ok(now) if now == plan => {}
            Ok(_) | Err(Error::Refused(_)) => return Ok(None),
            Err(e) => return Err(e),
        }
        match self.case(&plan, [task, environment, verifier]) {
            Ok((case, _)) => Ok(Some(case)),
            Err(Error::Refused(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The case of the three on `plan`, and what the check says, if they are of
    /// one source and fit.
    fn case(&self, plan: &ExecutionPlan, all: [&Input; 3]) -> Result<(Case, VerifierBody), Error> {
        let [task, environment, verifier] = all;
        let body: VerifierBody = verifier.read("verifier")?;
        if body.task != task.digest {
            let why = format!("the verifier checks the task {}, not this one", body.task.0);
            return Err(Error::Refused(why));
        }
        fits("task", &task.read::<TaskBody>("task")?.needs, environment)?;
        fits("verifier", &body.needs, environment)?;
        self.one_source(&all)?;
        self.readable(&all)?;
        let fix = |file: &&File| file.path == body.reference || body.wrong.contains(&file.path);
        let tests = verifier.files.iter().filter(|file| !fix(file));
        let case = Case {
            plan: plan.clone(),
            task: task.clone(),
            environment: environment.clone(),
            verifier: verifier.clone(),
            tests: tests.cloned().collect(),
            grader: self.grader()?.1.clone(),
        };
        Ok((case, body))
    }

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
        let all = [
            ("task", task),
            ("environment", environment),
            ("verifier", verifier),
        ];
        no_secrets_in(&self.formats(), &all)?;
        let (case, body) = self.case(plan, [task, environment, verifier])?;
        let patch = |name: &String| match verifier.files.iter().find(|f| f.path == *name) {
            Some(file) => Ok((name.clone(), &file.data[..])),
            None => Err(Error::Refused(format!("the verifier has no file `{name}`"))),
        };
        let known = patch(&body.reference)?;
        let wrong = body.wrong.iter().map(patch);
        let wrong = wrong.collect::<Result<Vec<_>, _>>()?;

        // At least twice, or nothing would show that it is flaky.
        let repeats = self.reproduce.max(2);
        let tried = match self.provider.version() {
            Err(why) => Err(Exclusion::NotSetUp(why.to_string())),
            Ok(version) => {
                if self.planned(environment, version, &plan.runtime)? != *plan {
                    return Err(super::other_plan());
                }
                let fixed = |patch: &[u8]| self.patched(&case, patch);
                let grade = |files: &[File]| self.grade(&case, Some(files));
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
    /// says so. One that was cut short gets none. A run that left too much to
    /// copy is a failed one: it could else hide that it failed.
    pub fn measure(&self, agent: &Agent, case: &Case) -> Result<Run, Error> {
        if self.grader()?.1 != case.grader {
            let why = "the case was admitted with another build of the task verifier";
            return Err(Error::Refused(why.into()));
        }
        no_secrets_in(&agent.contents, &[("verifier", &case.verifier)])?;
        self.readable(&[&case.verifier])?;
        let mut run = self.run(agent, &case.plan, &case.task, &case.environment)?;
        if let (Some(workspace), true) = (&run.workspace, run.report.end != RunEnd::CutShort) {
            let left = left_in(Path::new(workspace.dir())).map_err(|e| e.to_string());
            match left.and_then(|left| {
                let grade = self.grade(case, left.as_deref());
                let grade = grade.map_err(|e| match e {
                    Exclusion::NotSetUp(why) | Exclusion::NoGrade(why) => why,
                    e => e.to_string(),
                });
                Ok((left.is_some(), grade?))
            }) {
                Ok((all, grade)) => {
                    run.report.grade = Some(grade);
                    run.report.why = (!all).then(|| TOO_MUCH.into());
                }
                Err(why) => (run.report.end, run.report.why) = (RunEnd::Ungraded, Some(why)),
            }
        }
        Ok(run)
    }

    /// Whether no file of `case` was redacted since it was admitted.
    pub(crate) fn still(&self, case: &Case) -> Result<bool, Error> {
        match self.unredacted(&[&case.task, &case.environment, &case.verifier]) {
            Ok(()) => Ok(true),
            Err(Error::Refused(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The grade of a result, which is `files`, in a new workspace. Without
    /// them it is that of a program that never ends. An error is no grade.
    fn grade(&self, case: &Case, files: Option<&[File]>) -> Result<Grade, Exclusion> {
        let none = Exclusion::NoGrade;
        let (_, _, grader) = self.grader().map_err(|e| none(e.to_string()))?;
        let check = Artifact {
            schema: case.verifier.schema,
            body: case.verifier.body.clone(),
            parents: Vec::new(),
        };
        let commands = grader
            .plan(&check)
            .map_err(|crash| none(crash.to_string()))?;
        let commands = commands.map_err(none)?;
        if commands.is_empty() || commands.len() > COMMANDS {
            let n = commands.len();
            return Err(none(format!("it has {n} commands, not 1 to {COMMANDS}")));
        }
        let spec = WorkspaceSpec {
            files: &case.tests,
            under: files.unwrap_or_default(),
            runtime: &case.plan.runtime,
            memory_mb: case.plan.limits.memory_mb.get(),
        };
        let workspace = self.provider.open(&spec);
        let workspace = workspace.map_err(|e| Exclusion::NotSetUp(e.to_string()))?;
        // One time for all of them, as a run has it. It goes on only while
        // a program runs: an engine that is slow is nobody's failed task.
        let mut left = Duration::from_secs(case.plan.limits.seconds.get().into());
        let most = (GRADED / (2 * commands.len())).min(OUTPUT);
        let mut reports = Vec::new();
        for command in commands {
            let time = left.min(Duration::from_millis(command.timeout_ms.into()));
            let (began, took) = (Cell::new(None), Cell::new(Duration::ZERO));
            let late = || {
                let now = Instant::now();
                let start = began.get().unwrap_or(now);
                began.set(Some(start));
                took.set(now - start);
                (took.get() >= time).then(|| "its time is up".to_string())
            };
            let command = Command {
                argv: command.argv,
                cwd: workspace.dir().into(),
                stdin: Vec::new(),
                secrets: Vec::new(),
            };
            let stopped = || CommandReport {
                exit_code: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            if time.is_zero() || files.is_none() {
                reports.push(stopped());
                continue;
            }
            let claims = kernel::undeclared();
            let ran = workspace.exec(&command, &claims, &[], &late, &|_, _| {});
            reports.push(match ran {
                Ok(report) => CommandReport {
                    exit_code: Some(report.exit_code),
                    stdout: cut(report.stdout, most),
                    stderr: cut(report.stderr, most),
                },
                Err(_) if took.get() >= time => stopped(),
                Err(why) => return Err(none(why.to_string())),
            });
            left = left.saturating_sub(took.get());
        }
        let grade = grader.grade(&check, &reports);
        let grade = grade.map_err(|crash| none(crash.to_string()))?;
        let grade = grade.map_err(none)?;
        Ok(Grade {
            passed: grade.passed,
            checks: grade.checks,
        })
    }

    /// The initial files with a patch applied to them, by git.
    fn patched(&self, case: &Case, patch: &[u8]) -> Patched {
        let spec = WorkspaceSpec {
            files: &case.environment.files,
            under: &[],
            runtime: &case.plan.runtime,
            memory_mb: case.plan.limits.memory_mb.get(),
        };
        let none = Exclusion::NoGrade;
        let workspace = self.provider.open(&spec);
        let workspace = workspace.map_err(|e| Exclusion::NotSetUp(e.to_string()))?;
        let dir = Path::new(workspace.dir());
        let (stdin, mut to) = io::pipe().map_err(|e| none(format!("git: {e}")))?;
        let mut git = git();
        // The files are not yours, and git runs programs that the settings
        // of a repo name. So it looks for none, and reads no settings of
        // yours either. It refuses a patch that leads out, also by a link.
        git.env("GIT_DIR", "/dev/null")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .current_dir(dir)
            .args(["-c", "core.attributesFile=/dev/null", "apply", "-"])
            .stdin(stdin);
        let patch = patch.to_vec();
        // It ends when git does, which may not read all of it.
        thread::spawn(move || to.write_all(&patch));
        let deadline = Instant::now() + APPLIES;
        output(git, deadline).map_err(|why| match Instant::now() >= deadline {
            true => none(format!("git took more than {} s", APPLIES.as_secs())),
            false => none(why),
        })?;
        let left = left_in(dir).map_err(|e| none(e.to_string()))?;
        left.ok_or_else(|| none(TOO_MUCH.into()))
    }
}

const TOO_MUCH: &str = "the workspace holds more than 256 MiB or 100,000 files";

/// The first `most` bytes, and that there were more. So what was cut is
/// never what a check asks for.
fn cut(mut bytes: Vec<u8>, most: usize) -> Vec<u8> {
    if bytes.len() > most {
        bytes.truncate(most);
        bytes.extend(CUT.as_bytes());
    }
    bytes
}

/// A patch, by its name in the check.
type Named<'a> = (String, &'a [u8]);

/// The files that a patch makes, or why it makes none.
type Patched = Result<Vec<File>, Exclusion>;

/// Whether a check can be trusted: `grade` says what it gives for a result,
/// and `fixed` makes one from a patch.
fn try_check(
    start: &[File],
    known: Named,
    wrong: &[Named],
    repeats: u32,
    fixed: &dyn Fn(&[u8]) -> Patched,
    grade: &dyn Fn(&[File]) -> Result<Grade, Exclusion>,
) -> Result<(), Exclusion> {
    let each = |files: &[File]| -> Result<Vec<Grade>, Exclusion> {
        let grades = (0..repeats).map(|_| grade(files));
        grades.collect()
    };
    let of = |(name, patch): &Named| {
        let files = fixed(patch).map_err(|e| match e {
            Exclusion::NoGrade(why) => {
                Exclusion::NoGrade(format!("`{name}` is no patch of it: {why}"))
            }
            e => e,
        });
        each(&files?)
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
            modified: None,
        }
    }

    #[test]
    fn what_was_cut_is_not_what_it_would_have_been() {
        assert_eq!(cut(b"abc".to_vec(), 3), b"abc");
        assert_eq!(cut(b"abcd".to_vec(), 3), [b"abc", CUT.as_bytes()].concat());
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
                    return Err(Exclusion::NoGrade("no engine".into()));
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
