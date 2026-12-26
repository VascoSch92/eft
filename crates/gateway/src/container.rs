//! The container providers: a run's commands in containers of Docker or of
//! Podman, through the command line of each.
//!
//! A workspace is a directory on this machine, and each command runs in a
//! container of its own that has it at the same path. So the gateway and
//! the commands see the same files, and a container that ends takes along
//! every process that the command started. What a command writes outside of
//! the workspace is gone with it.
//!
//! A container has no network, a file system that is read-only but for the
//! workspace and `/tmp`, no capability of the kernel, and your user, so that
//! what it writes can be removed. It gets no variable of your environment.

use std::cell::Cell;
use std::path::PathBuf;
use std::process;
use std::time::{Duration, Instant};

use kernel::Capabilities;
use types::Claims;

use crate::provider::{Dir, Provider, Reaped, Stuck, Workspace, WorkspaceSpec, clean, starts_in};
use crate::{
    Command, ExecReport, GatewayError, Out, Result, SandboxBackend, Secret, Stop, failed, run,
};

/// How long a question to the engine may take, and how long it may fetch an
/// image (W1).
const ANSWERS: Duration = Duration::from_secs(60);
const FETCHES: Duration = Duration::from_secs(600);

/// How often the engine is asked whether a program runs yet.
const ASKS: Duration = Duration::from_millis(200);

/// How many processes and threads a container may have at once. Without a
/// bound a command could take all that this machine has.
const PROCESSES: u32 = 1024;

/// The label of a container, with the name of its workspace.
const LABEL: &str = "eft.workspace";

/// What runs the containers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// A daemon, which runs as root unless it was set up otherwise.
    Docker,
    /// No daemon: containers are its children, and run as you.
    Podman,
}

impl Engine {
    fn program(self) -> &'static str {
        match self {
            Engine::Docker => "docker",
            Engine::Podman => "podman",
        }
    }

    /// Asks the engine, and returns what it printed. It needs your
    /// environment to find its daemon and its images.
    fn ask(self, args: &[&str], time: Duration) -> Result<String> {
        let program = self.program();
        let mut c = process::Command::new(program);
        c.args(args);
        let deadline = Instant::now() + time;
        let late = || (Instant::now() >= deadline).then(|| format!("no answer in {time:?}"));
        let said = run(c, program, &[], &late, &|_, _| {})?;
        if said.exit_code != 0 {
            let why = String::from_utf8_lossy(&said.stderr);
            return Err(failed(format!("{program} {}: {}", args[0], why.trim())));
        }
        Ok(String::from_utf8_lossy(&said.stdout).trim().into())
    }

    /// Its version, and the platform that it runs programs on.
    fn about(self) -> Result<String> {
        let (about, format) = match self {
            Engine::Docker => (
                "version",
                "{{.Server.Version}} {{.Server.Os}}/{{.Server.Arch}}",
            ),
            // Its `version` tells of the client, which on a Mac is not where
            // the containers are.
            Engine::Podman => ("info", "{{.Version.Version}} {{.Host.OS}}/{{.Host.Arch}}"),
        };
        self.ask(&[about, "--format", format], ANSWERS)
    }

    /// Kills and removes a container, with the volumes it has. Podman would
    /// first wait 10 seconds for a program that does not end when it is
    /// asked to.
    fn remove(self, id: &str) -> Result<()> {
        let args: &[&str] = match self {
            Engine::Docker => &["rm", "--force", "--volumes", id],
            Engine::Podman => &["rm", "--force", "--volumes", "--time=0", id],
        };
        self.ask(args, ANSWERS).map(drop)
    }

    /// Kills and removes every container of a workspace. One can hang though
    /// the engine is there. If a second one does, which `hung` says, the
    /// engine counts as gone: each takes its time, and nobody can open a
    /// workspace meanwhile.
    fn reap(self, workspace: &str, hung: &mut bool) -> Reaped {
        let of = format!("label={LABEL}={workspace}");
        let ps = ["ps", "--all", "--quiet", "--no-trunc", "--filter", &of];
        let found = self.ask(&ps, ANSWERS).map_err(Stuck::Engine)?;
        let mut reaped = Ok(());
        for id in found.lines() {
            let asked = Instant::now();
            if let Err(e) = self.remove(id) {
                if asked.elapsed() >= ANSWERS && std::mem::replace(hung, true) {
                    return Err(Stuck::Engine(e));
                }
                reaped = Err(Stuck::This(e));
            }
        }
        reaped
    }
}

/// Opens workspaces on images that a digest pins: the runtime is
/// `oci:<image>@sha256:<digest>`. An image has to have `sh`.
pub struct Container {
    engine: Engine,
    /// Where the workspaces are.
    root: PathBuf,
}

impl Container {
    /// With its workspaces in `root`.
    pub fn new(engine: Engine, root: impl Into<PathBuf>) -> Container {
        Container {
            engine,
            root: root.into(),
        }
    }
}

/// The image in the name of a runtime, if a digest pins it.
fn image(runtime: &str) -> Option<&str> {
    let image = runtime.strip_prefix("oci:")?;
    let (name, digest) = image.split_once("@sha256:")?;
    let pinned = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
    (pinned && !name.is_empty() && !name.starts_with('-')).then_some(image)
}

impl Provider for Container {
    /// The engine's too, and what it runs on: an image may hold other files
    /// for another processor, under the same digest.
    fn version(&self) -> Result<String> {
        let engine = self.engine.about()?;
        let (eft, program) = (env!("CARGO_PKG_VERSION"), self.engine.program());
        Ok(format!("{eft} ({program} {engine})"))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            runs_programs: true,
            network_allowlist: false,
            resource_limits: true,
        }
    }

    fn takes(&self, runtime: &str) -> bool {
        image(runtime).is_some()
    }

    fn open(&self, spec: &WorkspaceSpec) -> Result<Box<dyn Workspace>> {
        let bad = |why: String| failed(format!("the runtime `{}`: {why}", spec.runtime));
        let image = image(spec.runtime).ok_or_else(|| bad("no digest pins an image".into()))?;
        let engine = self.engine;
        // The one that the version of the plan names, whatever your
        // environment has as the default.
        let about = engine.about()?;
        let platform = about.rsplit(' ').next().unwrap_or_default();
        let platform = format!("--platform={platform}");
        let format = "--format={{range $at, $_ := .Config.Volumes}}{{$at}} {{end}}";
        let volumes = || engine.ask(&["image", "inspect", format, image], ANSWERS);
        let volumes = volumes().or_else(|_| {
            engine.ask(&["pull", "--quiet", &platform, image], FETCHES)?;
            volumes()
        })?;
        if !volumes.is_empty() {
            let why = format!("it declares a volume, a place to write outside: {volumes}");
            return Err(bad(why));
        }
        let opened = Box::new(Opened {
            engine,
            image: image.into(),
            platform,
            memory_mb: spec.memory_mb,
            dir: Dir::new(
                &self.root,
                spec,
                Box::new(move |name, hung| engine.reap(name, hung)),
            )?,
        });
        opened.check()?;
        Ok(opened)
    }

    fn clean(&self) -> Result<()> {
        clean(&self.root, &|name, hung| self.engine.reap(name, hung))
    }
}

struct Opened {
    engine: Engine,
    image: String,
    /// As an argument of the engine.
    platform: String,
    memory_mb: u32,
    dir: Dir,
}

impl Opened {
    /// Runs a first command, so that what is wrong with the image or the
    /// engine is found before the agent begins. The command also reads the
    /// memory that it is held to: an engine that can't hold it may only
    /// warn.
    fn check(&self) -> Result<()> {
        let script = "read -r max < /sys/fs/cgroup/memory.max; echo \"$max\"";
        let first = Command {
            argv: ["sh", "-c", script].map(String::from).into(),
            cwd: self.dir.path.clone(),
            stdin: Vec::new(),
            secrets: Vec::new(),
        };
        let deadline = Instant::now() + ANSWERS;
        let late = || (Instant::now() >= deadline).then(|| "its first command hangs".into());
        let said = self.start(&first, &late, &|_, _| {})?;
        let max = String::from_utf8_lossy(&said.stdout);
        if max.trim() == (u64::from(self.memory_mb) << 20).to_string() {
            return Ok(());
        }
        let why = String::from_utf8_lossy(&said.stderr);
        Err(failed(format!(
            "{} does not hold `{}` to {} MiB: it has {:?}. {}",
            self.engine.program(),
            self.image,
            self.memory_mb,
            max.trim(),
            why.trim()
        )))
    }

    /// What `create` is given for `cmd`, which starts in `cwd`.
    fn create(&self, cmd: &Command, cwd: &str) -> Vec<String> {
        let (dir, memory) = (&self.dir.path, format!("{}m", self.memory_mb));
        // SAFETY: neither call takes a pointer, and neither can fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let mut args: Vec<String> = vec![
            "create".into(),
            self.platform.clone(),
            "--interactive".into(),
            "--init".into(),
            format!("--label={LABEL}={}", self.dir.name),
            "--network=none".into(),
            "--read-only".into(),
            // Compilers build programs there, and run them.
            "--tmpfs=/tmp:exec".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            format!("--user={uid}:{gid}"),
            format!("--memory={memory}"),
            format!("--memory-swap={memory}"),
            format!("--pids-limit={PROCESSES}"),
            // What it prints is read as it runs, and kept nowhere else.
            "--log-driver=none".into(),
            format!("--mount=type=bind,src={dir},dst={dir}"),
            format!("--workdir={cwd}"),
            "--env=HOME=/tmp".into(),
        ];
        match self.engine {
            // The proxies in your configuration of Docker, which may have a
            // password in them, would be variables of each container.
            Engine::Docker => {
                for proxy in ["HTTP", "HTTPS", "FTP", "NO", "ALL"] {
                    args.push(format!("--env={proxy}_PROXY="));
                    args.push(format!("--env={}_proxy=", proxy.to_lowercase()));
                }
            }
            Engine::Podman => {
                args.push("--http-proxy=false".into());
                // Without a daemon you are root in there, unless it is told.
                if uid != 0 {
                    args.push("--userns=keep-id".into());
                }
            }
        }
        if let Some((program, rest)) = cmd.argv.split_first() {
            args.push(format!("--entrypoint={program}"));
            args.push(self.image.clone());
            args.extend_from_slice(rest);
        }
        args
    }

    /// Runs `cmd` in a container of its own, and removes it however the
    /// command ended.
    fn start(&self, cmd: &Command, stop: Stop, out: Out) -> Result<ExecReport> {
        let program = cmd.argv.first().ok_or_else(|| failed("empty command"))?;
        let cwd = starts_in(&self.dir.path, &cmd.cwd)?;
        let args = self.create(cmd, &cwd);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let made = self.engine.ask(&args, ANSWERS)?;
        // The engine may warn before it says the id.
        let id = made.lines().last().unwrap_or_default();
        let mut c = process::Command::new(self.engine.program());
        c.args(["start", "--attach", "--interactive", id]);
        let state = || {
            let format = "--format={{.State.StartedAt}} {{.State.Error}}";
            self.engine.ask(&["inspect", format, id], ANSWERS)
        };
        let not_started = |state: &str| state.starts_with("0001-");
        // `stop` is asked once the program runs, so that whoever counts its
        // time does not count the engine's. Most programs end before the
        // engine is asked whether it does.
        let (began, asked, runs) = (Instant::now(), Cell::new(Instant::now()), Cell::new(false));
        let stop = || {
            if !runs.get() {
                if asked.get().elapsed() < ASKS {
                    return None;
                }
                match state() {
                    Err(why) => return Some(why.to_string()),
                    Ok(state) => runs.set(!not_started(&state)),
                }
                asked.set(Instant::now());
            }
            match runs.get() {
                true => stop(),
                false => (began.elapsed() >= ANSWERS).then(|| "it did not start".into()),
            }
        };
        let ran = run(c, program, &cmd.stdin, &stop, out).and_then(|report| {
            if report.exit_code != 0 {
                let state = state()?;
                // The engine's failure, and no answer of the command.
                if not_started(&state) {
                    return Err(failed(format!("{program} did not start: {state}")));
                }
            }
            Ok(report)
        });
        self.engine.remove(id)?;
        ran
    }
}

impl SandboxBackend for Opened {
    fn exec(
        &self,
        cmd: &Command,
        _claims: &Claims,
        env: &[(String, Secret)],
        stop: Stop,
        out: Out,
    ) -> Result<ExecReport> {
        if !env.is_empty() {
            return Err(GatewayError::SandboxRefused(
                "a container gets no secret".into(),
            ));
        }
        self.start(cmd, stop, out)
    }
}

impl Workspace for Opened {
    fn dir(&self) -> &str {
        &self.dir.path
    }

    fn close(self: Box<Self>) -> Result<()> {
        self.dir.remove()
    }
}
