//! The providers of fresh runs. All pass the same tests of how a workspace
//! starts and ends. Those that run programs also show that they do what
//! they say: a real check fails on the initial files and passes with the
//! fix, a program is held to its time and its memory, reaches no host, and
//! sees nothing of this machine but the workspace.
//!
//! A provider that runs programs has its line in `runs_programs!` below.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{Duration, Instant};

use gateway::{
    Command, Container, Engine, ExecReport, File, Fixture, GatewayError, Provider, Workspace,
    WorkspaceSpec,
};
use sha2::{Digest, Sha256};
use types::{Claims, Risk};

/// Python 3.13 on Alpine, for each processor.
const PYTHON: &str = "docker.io/library/python@sha256:\
                      2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e";

fn file(path: &str, text: &str) -> File {
    File {
        path: path.into(),
        data: text.into(),
        executable: path.ends_with(".sh"),
    }
}

/// A program with a bug, and its tests.
fn initial() -> Vec<File> {
    vec![
        file("total.py", "def total(xs):\n    return sum(xs[1:])\n"),
        file(
            "tests/test_total.py",
            "import unittest\nfrom total import total\n\n\n\
             class Total(unittest.TestCase):\n    \
             def test_none(self):\n        self.assertEqual(total([]), 0)\n\n    \
             def test_some(self):\n        self.assertEqual(total([1, 2]), 3)\n",
        ),
        file("run.sh", "#!/bin/sh\necho ran\n"),
    ]
}

const FIXED: &str = "def total(xs):\n    return sum(xs)\n";

/// What a workspace holds: the text of each file, and whether it can be run.
fn holds(dir: &Path) -> BTreeMap<String, (Vec<u8>, bool)> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(next) = dirs.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let name = path.strip_prefix(dir).unwrap().to_str().unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            files.insert(
                name.to_string(),
                (fs::read(&path).unwrap(), mode & 0o777 == 0o755),
            );
        }
    }
    files
}

fn of(files: &[File]) -> BTreeMap<String, (Vec<u8>, bool)> {
    let one = |f: &File| (f.path.clone(), (f.data.clone(), f.executable));
    files.iter().map(one).collect()
}

/// Runs `argv` in `ws`, and stops it after `time`.
fn exec_for(ws: &dyn Workspace, argv: &[&str], time: Duration) -> Result<ExecReport, GatewayError> {
    let cmd = Command {
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
        cwd: ws.dir().into(),
        stdin: Vec::new(),
        secrets: Vec::new(),
    };
    let claims = Claims {
        reads: Vec::new(),
        writes: vec!["workspace:*".into()],
        risk: Risk::Destructive,
    };
    let deadline = Instant::now() + time;
    let stop = || (Instant::now() >= deadline).then(|| "its time is up".to_string());
    ws.exec(&cmd, &claims, &[], &stop, &|_, _| {})
}

fn exec(ws: &dyn Workspace, argv: &[&str]) -> ExecReport {
    exec_for(ws, argv, Duration::from_secs(120)).unwrap()
}

fn sh(ws: &dyn Workspace, script: &str) -> ExecReport {
    exec(ws, &["sh", "-c", script])
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

const WRITES: &str = "echo no > total.py; mkdir made; echo x > made/b; cat total.py";
const HANGS: &str = "echo late > late; sleep 600";
const CRASHES: &str = "echo half > half; kill -9 $$";

/// Each run starts from the same files, whatever the one before did, and
/// leaves nothing.
fn lifecycle(provider: &dyn Provider, runtime: &str, root: &Path) {
    let files = initial();
    let spec = WorkspaceSpec {
        files: &files,
        runtime,
        memory_mb: 64,
    };
    let left = || {
        let entries = fs::read_dir(root).unwrap().map(|e| e.unwrap().file_name());
        entries.filter(|name| name != "lock").count()
    };
    type Run<'a> = &'a dyn Fn(&dyn Workspace);
    let runs: [(&str, Run); 4] = [
        ("total.py", &|ws| {
            let wrote = sh(ws, WRITES);
            assert_eq!((wrote.exit_code, text(&wrote.stdout)), (0, "no".into()));
            assert!(Path::new(ws.dir()).join("made/b").exists());
        }),
        ("late", &|ws| {
            let e = exec_for(ws, &["sh", "-c", HANGS], Duration::from_secs(2)).unwrap_err();
            assert!(e.to_string().contains("its time is up"), "{e}");
        }),
        ("half", &|ws| assert_eq!(sh(ws, CRASHES).exit_code, 137)),
        // What can't be removed at once: a directory that nobody writes in.
        ("sealed", &|ws| {
            let dir = Path::new(ws.dir()).join("sealed");
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("f"), "x").unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        }),
    ];
    for (n, (leaves, run)) in runs.iter().enumerate() {
        let ws = provider.open(&spec).unwrap();
        let dir = PathBuf::from(ws.dir());
        assert_eq!(holds(&dir), of(&files), "before {leaves}");
        run(&*ws);
        assert!(dir.join(leaves).exists(), "{leaves}");
        // One that is open at the same time has none of it.
        let other = provider.open(&spec).unwrap();
        assert_eq!(
            holds(Path::new(other.dir())),
            of(&files),
            "next to {leaves}"
        );
        drop(other);
        match n % 2 {
            0 => ws.close().unwrap(),
            _ => drop(ws),
        }
        assert_eq!(left(), 0, "after {leaves}");
    }

    let ws = provider.open(&spec).unwrap();
    let outside = Command {
        argv: vec!["sh".into(), "-c".into(), WRITES.into()],
        cwd: root.to_str().unwrap().into(),
        stdin: Vec::new(),
        secrets: Vec::new(),
    };
    let claims = kernel::undeclared();
    let refused = ws.exec(&outside, &claims, &[], &|| None, &|_, _| {});
    assert!(matches!(refused, Err(GatewayError::SandboxRefused(_))));
    drop(ws);

    for path in ["../out", "/out", "a/../../out", "", "total.py/x"] {
        let mut files = files.clone();
        files.push(file(path, "x"));
        let spec = WorkspaceSpec {
            files: &files,
            ..spec
        };
        assert!(provider.open(&spec).is_err(), "{path}");
        assert_eq!(left(), 0, "{path}");
    }
}

/// Where the workspaces of a test are.
fn root() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap().join("workspaces");
    (tmp, root)
}

fn fixture(dir: &Path, answers: &serde_json::Value) -> String {
    let bytes = answers.to_string();
    fs::write(dir.join("answers.json"), &bytes).unwrap();
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("fixture:answers.json@sha256:{hash}")
}

#[test]
fn the_fixture_starts_and_ends_a_workspace_as_the_others_do() {
    let (tmp, root) = root();
    let runtime = fixture(
        tmp.path(),
        &serde_json::json!([
            {"argv": ["sh", "-c", WRITES], "stdout": "no\n",
             "writes": {"total.py": "no\n", "made/b": "x\n"}},
            {"argv": ["sh", "-c", HANGS], "writes": {"late": "late\n"}, "hangs": true},
            {"argv": ["sh", "-c", CRASHES], "writes": {"half": "half\n"}, "exit_code": 137},
        ]),
    );
    let provider = Fixture::new(&root, tmp.path());
    assert!(!provider.capabilities().runs_programs);
    lifecycle(&provider, &runtime, &root);

    // It answers what it was given, and no other command, nor from a file
    // that changed.
    let spec = WorkspaceSpec {
        files: &[],
        runtime: &runtime,
        memory_mb: 64,
    };
    let ws = provider.open(&spec).unwrap();
    let e = exec_for(&*ws, &["python3", "-V"], Duration::ZERO).unwrap_err();
    assert!(e.to_string().contains("no answer"), "{e}");
    fs::write(tmp.path().join("answers.json"), "[]").unwrap();
    let e = provider.open(&spec).err().unwrap();
    assert!(e.to_string().contains("is now sha256:"), "{e}");
}

/// The named checks of the tests of [`initial`], with their results.
fn checks(ws: &dyn Workspace) -> Vec<(String, bool)> {
    let ran = exec(
        ws,
        &["python3", "-m", "unittest", "-v", "tests/test_total.py"],
    );
    let said = text(&ran.stderr);
    let check = |line: &str| {
        let (name, result) = line.split_once(" (")?;
        let passed = result.ends_with("... ok");
        (passed || result.ends_with("... FAIL")).then(|| (name.to_string(), passed))
    };
    let checks: Vec<_> = said.lines().filter_map(check).collect();
    assert_eq!(checks.len(), 2, "{said}");
    assert_eq!(ran.exit_code == 0, checks.iter().all(|c| c.1), "{said}");
    checks
}

/// The containers of the workspace `name`.
fn containers(engine: &str, name: &str) -> String {
    let label = format!("label=eft.workspace={name}");
    let out = process::Command::new(engine)
        .args(["ps", "--all", "--quiet", "--filter", &label])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    text(&out.stdout)
}

fn name(ws: &dyn Workspace) -> String {
    let name = Path::new(ws.dir()).file_name().unwrap();
    name.to_str().unwrap().into()
}

struct Real {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    engine: &'static str,
    provider: Container,
}

impl Real {
    fn new(engine: Engine) -> Real {
        let (_tmp, root) = root();
        Real {
            _tmp,
            provider: Container::new(engine, &root),
            root,
            engine: match engine {
                Engine::Docker => "docker",
                Engine::Podman => "podman",
            },
        }
    }

    fn open(&self, files: &[File], memory_mb: u32) -> Box<dyn Workspace> {
        let runtime = format!("oci:{PYTHON}");
        let spec = WorkspaceSpec {
            files,
            runtime: &runtime,
            memory_mb,
        };
        self.provider.open(&spec).unwrap()
    }

    fn starts_and_ends(&self) {
        lifecycle(&self.provider, &format!("oci:{PYTHON}"), &self.root);
    }

    /// The same check, by the same names, after each way that a run can end.
    fn checks_the_same(&self) {
        let named = |some| vec![("test_none".to_string(), true), ("test_some".into(), some)];
        for before in ["", WRITES, HANGS, CRASHES] {
            let files = initial();
            if !before.is_empty() {
                let ws = self.open(&files, 64);
                let _ = exec_for(&*ws, &["sh", "-c", before], Duration::from_secs(2));
            }
            let ws = self.open(&files, 64);
            let dir = Path::new(ws.dir());
            assert_eq!(holds(dir), of(&files), "after `{before}`");
            assert_eq!(checks(&*ws), named(false), "after `{before}`");
            fs::write(dir.join("total.py"), FIXED).unwrap();
            assert_eq!(checks(&*ws), named(true), "after `{before}`");
        }
    }

    /// Stopped, with what it started in the background.
    fn stops_what_takes_too_long(&self) {
        let ws = self.open(&[], 64);
        let began = Instant::now();
        let script = "(while :; do echo x >> ticks; sleep 0.1; done) & \
                      trap '' TERM; sleep 600";
        exec_for(&*ws, &["sh", "-c", script], Duration::from_secs(3)).unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(60));
        assert_eq!(containers(self.engine, &name(&*ws)), "");
        let ticks = || {
            fs::metadata(Path::new(ws.dir()).join("ticks"))
                .unwrap()
                .len()
        };
        let then = ticks();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(ticks(), then, "something still runs");
        // Nor does what a command that ended by itself left behind.
        sh(&*ws, "(sleep 2; touch survived) >/dev/null 2>&1 &");
        std::thread::sleep(Duration::from_secs(3));
        assert!(!Path::new(ws.dir()).join("survived").exists());
    }

    fn stops_what_takes_too_much_memory(&self) {
        let takes = ["python3", "-c", "x = b'x' * (200 << 20); print(len(x))"];
        let over = exec(&*self.open(&[], 64), &takes);
        assert_eq!((over.exit_code, text(&over.stdout)), (137, String::new()));
        // It is the memory that stops it.
        let within = exec(&*self.open(&[], 512), &takes);
        assert_eq!(
            (within.exit_code, text(&within.stdout)),
            (0, (200 << 20).to_string())
        );
    }

    fn reaches_no_host(&self) {
        // A server on every address of this machine.
        let server = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let port = server.local_addr().unwrap().port();
        let script = format!(
            "import socket\n\
             print([name for _, name in socket.if_nameindex() if name == 'eth0'])\n\
             for host in ['1.1.1.1', '172.17.0.1', '10.0.2.2', '127.0.0.1',\n\
             \x20            'host.docker.internal', 'host.containers.internal', 'example.com']:\n\
             \x20   try:\n\
             \x20       socket.create_connection((host, {port}), 5)\n\
             \x20       print('reached', host)\n\
             \x20   except OSError:\n\
             \x20       pass\n"
        );
        let ran = exec(&*self.open(&[], 64), &["python3", "-c", &script]);
        assert_eq!((ran.exit_code, text(&ran.stdout)), (0, "[]".into()));
        assert!(server.accept().is_err());
    }

    fn sees_nothing_of_this_machine(&self) {
        let ws = self.open(&[], 64);
        let beside = self.root.join("secret");
        fs::write(&beside, "s3cr3t").unwrap();
        // Cargo sets `CARGO_MANIFEST_DIR` for this test.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let ran = sh(&*ws, "env; echo \"home $HOME\"; ls -a ..; id -u");
        let said = text(&ran.stdout);
        assert!(!said.contains("CARGO"), "{said}");
        assert!(said.contains("home /tmp"), "{said}");
        assert!(!said.contains("secret"), "{said}");
        // It is not root, unless you are.
        // SAFETY: it takes no pointer and can't fail.
        let you = unsafe { libc::geteuid() };
        assert!(said.ends_with(&format!("\n{you}")), "{said}");
        let write = sh(&*ws, "echo x > /etc/x || echo x > ../x || echo held");
        assert_eq!(text(&write.stdout), "held");
        // Not only since you may not write there.
        let mounted = sh(&*ws, "grep -c ' / [^ ]* ro[, ]' /proc/mounts");
        assert_eq!(text(&mounted.stdout), "1");
        let secret = gateway::Secret::new("s3cr3t");
        let cmd = Command {
            argv: vec!["env".into()],
            cwd: ws.dir().into(),
            stdin: Vec::new(),
            secrets: Vec::new(),
        };
        let env = [("KEY".to_string(), secret)];
        let given = ws.exec(&cmd, &kernel::undeclared(), &env, &|| None, &|_, _| {});
        assert!(matches!(given, Err(GatewayError::SandboxRefused(_))));
    }

    /// An eft that was killed left a workspace, and a command that runs in
    /// it. The next one to open removes both.
    fn cleans_up_after_an_eft_that_was_killed(&self) {
        drop(self.open(&[], 64));
        let name = format!("run-dead-{}", process::id());
        fs::write(self.root.join(format!("{name}.lock")), "").unwrap();
        fs::create_dir(self.root.join(&name)).unwrap();
        fs::write(self.root.join(&name).join("f"), "x").unwrap();
        let ran = process::Command::new(self.engine)
            .args(["run", "--detach", "--network=none"])
            .arg(format!("--label=eft.workspace={name}"))
            .args([PYTHON, "sleep", "300"])
            .output()
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
        assert_ne!(containers(self.engine, &name), "");
        let ws = self.open(&[], 64);
        assert_eq!(containers(self.engine, &name), "");
        assert!(!self.root.join(&name).exists());
        assert!(Path::new(ws.dir()).exists());
    }

    fn says_what_it_could_not_set_up(&self) {
        let none = format!("oci:docker.io/library/python@sha256:{}", "0".repeat(64));
        for (runtime, why) in [
            (none.as_str(), "pull"),
            ("oci:docker.io/library/python:3.13", "no digest"),
        ] {
            let spec = WorkspaceSpec {
                files: &[],
                runtime,
                memory_mb: 64,
            };
            let e = self.provider.open(&spec).err().unwrap();
            assert!(e.to_string().contains(why), "{e}");
        }
        let ws = self.open(&[], 64);
        let missing = exec_for(&*ws, &["/no/such"], Duration::from_secs(60));
        assert!(
            !matches!(&missing, Ok(r) if r.exit_code == 0),
            "{missing:?}"
        );
        assert_eq!(containers(self.engine, &name(&*ws)), "");
        let version = self.provider.version().unwrap();
        assert!(version.contains(&format!("({} ", self.engine)), "{version}");
    }
}

/// Every test of a provider that runs programs, for each one.
macro_rules! runs_programs {
    ($($(#[$on:meta])* $name:ident => $engine:expr, $needs:literal;)*) => {$(
        $(#[$on])*
        mod $name {
            use super::*;

            #[test]
            #[ignore = $needs]
            fn starts_and_ends_a_workspace_as_the_others_do() {
                Real::new($engine).starts_and_ends();
            }

            #[test]
            #[ignore = $needs]
            fn gives_the_same_checks_after_each_way_that_a_run_can_end() {
                Real::new($engine).checks_the_same();
            }

            #[test]
            #[ignore = $needs]
            fn stops_what_takes_too_long() {
                Real::new($engine).stops_what_takes_too_long();
            }

            #[test]
            #[ignore = $needs]
            fn stops_what_takes_too_much_memory() {
                Real::new($engine).stops_what_takes_too_much_memory();
            }

            #[test]
            #[ignore = $needs]
            fn reaches_no_host() {
                Real::new($engine).reaches_no_host();
            }

            #[test]
            #[ignore = $needs]
            fn sees_nothing_of_this_machine_but_the_workspace() {
                Real::new($engine).sees_nothing_of_this_machine();
            }

            #[test]
            #[ignore = $needs]
            fn cleans_up_after_an_eft_that_was_killed() {
                Real::new($engine).cleans_up_after_an_eft_that_was_killed();
            }

            #[test]
            #[ignore = $needs]
            fn says_what_it_could_not_set_up() {
                Real::new($engine).says_what_it_could_not_set_up();
            }
        }
    )*};
}

runs_programs! {
    docker => Engine::Docker, "needs Docker";
    // On a Mac it runs in a virtual machine that few have. The runners of
    // CI have it.
    #[cfg(target_os = "linux")]
    podman => Engine::Podman, "needs Podman";
}

/// The proxies that you set for Docker may have a password in them.
#[test]
#[ignore = "needs Docker"]
fn the_proxies_of_docker_stay_out_of_a_container() {
    let set = std::env::var("DOCKER_CONFIG").is_ok_and(|dir| dir.ends_with("with-a-proxy"));
    if set {
        let real = Real::new(Engine::Docker);
        let said = text(&sh(&*real.open(&[], 64), "env").stdout);
        assert!(said.contains("PATH="), "{said}");
        assert!(!said.contains("s3cr3t"), "{said}");
        return;
    }
    // The same test, in a process whose Docker is configured so.
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("with-a-proxy");
    fs::create_dir(&config).unwrap();
    let proxy = "http://me:s3cr3t@proxy.example:3128";
    let proxies = serde_json::json!({"proxies": {"default":
        {"httpProxy": proxy, "httpsProxy": proxy, "allProxy": proxy}}});
    fs::write(config.join("config.json"), proxies.to_string()).unwrap();
    let host = process::Command::new("docker")
        .args(["context", "inspect", "--format={{.Endpoints.docker.Host}}"])
        .output()
        .unwrap();
    let out = process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored"])
        .arg("the_proxies_of_docker_stay_out_of_a_container")
        .env("DOCKER_CONFIG", &config)
        .env("DOCKER_HOST", text(&host.stdout))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out.stdout).contains("1 passed"), "{out:?}");
}
