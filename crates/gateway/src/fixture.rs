//! The fixture provider: it plays back answers, for tests of how a run
//! starts, ends and is cleaned up. No program runs, so it takes only an
//! environment that requires `scripted`.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use kernel::Capabilities;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use types::Claims;

use crate::provider::{Dir, Provider, Workspace, WorkspaceSpec, clean, inside, starts_in};
use crate::{
    Command, ExecReport, GatewayError, Out, POLL, Pipe, Result, SandboxBackend, Secret, Stop,
    failed,
};

/// Opens workspaces whose commands get their answers from a file, named by
/// the runtime: `fixture:<path>@sha256:<hash>`.
///
/// The file is a JSON list of answers. A command gets the first whose
/// `argv` is its own:
///
/// ```json
/// [{"argv": ["sh", "-c", "make"], "exit_code": 0, "stdout": "ok\n",
///   "stderr": "", "writes": {"out.txt": "made"}, "hangs": false}]
/// ```
///
/// All but `argv` may be left out. One that hangs goes on until it is
/// stopped, after it wrote. One with `when`, such as `{"in.txt": "a"}`, is
/// for a workspace whose files have this text, and is passed over elsewhere.
pub struct Fixture {
    /// Where the workspaces are.
    root: PathBuf,
    /// Where the files of answers are.
    answers: PathBuf,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    argv: Vec<String>,
    /// The files, by their path, that have to have this text.
    #[serde(default)]
    when: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    exit_code: i32,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    /// The files that it writes, by their path in the workspace.
    #[serde(default)]
    writes: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    hangs: bool,
}

impl Fixture {
    /// With its workspaces in `root`, and the path of a file of answers
    /// taken from `answers` on.
    pub fn new(root: impl Into<PathBuf>, answers: impl Into<PathBuf>) -> Fixture {
        Fixture {
            root: root.into(),
            answers: answers.into(),
        }
    }
}

/// The path and the hash in the name of a runtime.
fn named(runtime: &str) -> Option<(&str, &str)> {
    runtime.strip_prefix("fixture:")?.rsplit_once("@sha256:")
}

impl Provider for Fixture {
    fn version(&self) -> Result<String> {
        Ok(env!("CARGO_PKG_VERSION").into())
    }

    /// Nothing runs, so nothing goes over a limit or reaches a host.
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            runs_programs: false,
            network_allowlist: false,
            resource_limits: true,
        }
    }

    fn takes(&self, runtime: &str) -> bool {
        named(runtime).is_some()
    }

    fn open(&self, spec: &WorkspaceSpec) -> Result<Box<dyn Workspace>> {
        let bad = |why: String| failed(format!("the runtime `{}`: {why}", spec.runtime));
        let (path, hash) = named(spec.runtime).ok_or_else(|| bad("it is no fixture".into()))?;
        let bytes = fs::read(self.answers.join(path)).map_err(|e| bad(e.to_string()))?;
        let is: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if is != hash {
            return Err(bad(format!("the file is now sha256:{is}")));
        }
        let answers = serde_json::from_slice(&bytes).map_err(|e| bad(e.to_string()))?;
        Ok(Box::new(Played {
            dir: Dir::new(&self.root, spec, Box::new(|_, _| Ok(())))?,
            answers,
        }))
    }

    fn clean(&self) -> Result<()> {
        clean(&self.root, &|_, _| Ok(()))
    }
}

struct Played {
    dir: Dir,
    answers: Vec<Answer>,
}

impl SandboxBackend for Played {
    fn exec(
        &self,
        cmd: &Command,
        _claims: &Claims,
        _env: &[(String, Secret)],
        stop: Stop,
        out: Out,
    ) -> Result<ExecReport> {
        starts_in(&self.dir.path, &cmd.cwd)?;
        let has = |(path, text): (&String, &String)| {
            fs::read(Path::new(&self.dir.path).join(path)).is_ok_and(|is| is == text.as_bytes())
        };
        let fits = |a: &&Answer| a.argv == cmd.argv && a.when.iter().all(has);
        let answer = self.answers.iter().find(fits);
        let answer = answer.ok_or_else(|| {
            GatewayError::SandboxRefused(format!("the fixture has no answer to {:?}", cmd.argv))
        })?;
        for (path, text) in &answer.writes {
            let path = inside(Path::new(&self.dir.path), path)?;
            fs::create_dir_all(path.parent().expect("a file in a directory"))
                .and_then(|()| fs::write(&path, text))
                .map_err(failed)?;
        }
        if answer.hangs {
            loop {
                if let Some(why) = stop() {
                    return Err(failed(format!("the command was killed: {why}")));
                }
                thread::sleep(POLL);
            }
        }
        for (pipe, text) in [
            (Pipe::Stdout, &answer.stdout),
            (Pipe::Stderr, &answer.stderr),
        ] {
            if !text.is_empty() {
                out(pipe, text.as_bytes());
            }
        }
        Ok(ExecReport {
            exit_code: answer.exit_code,
            stdout: answer.stdout.clone().into_bytes(),
            stderr: answer.stderr.clone().into_bytes(),
        })
    }
}

impl Workspace for Played {
    fn dir(&self) -> &str {
        &self.dir.path
    }

    fn close(self: Box<Self>) -> Result<()> {
        self.dir.remove()
    }
}
