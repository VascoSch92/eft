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
    WorkspaceSpec, left_in,
};
use sha2::{Digest, Sha256};
use types::{Claims, Risk};

/// Python 3.13 on Alpine, for each processor.
const PYTHON: &str = "docker.io/library/python@sha256:\
                      2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e";

/// A small image that declares a volume.
const VOLUME: &str = "oci:docker.io/library/registry@sha256:\
                      b16f50434f3fc0f545c4b340b166b0d80f229c027859729bff1407396d006586";

fn file(path: &str, text: &str) -> File {
    File {
        path: path.into(),
        data: text.into(),
        executable: path.ends_with(".sh"),
        modified: None,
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
        under: &[],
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

    // Nor do those that run at the same time get in each other's way.
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let ws = provider.open(&spec).unwrap();
                let dir = Path::new(ws.dir());
                assert_eq!(holds(dir), of(&files));
                sh(&*ws, WRITES);
                assert_eq!(fs::read(dir.join("total.py")).unwrap(), b"no\n");
            });
        }
    });
    assert_eq!(left(), 0);

    let ws = provider.open(&spec).unwrap();
    let dir = Path::new(ws.dir());
    std::os::unix::fs::symlink(root, dir.join("link")).unwrap();
    // An engine might make the one that is not there, as root.
    let missing = dir.join("missing");
    for cwd in [root, &missing, &dir.join("total.py"), &dir.join("link")] {
        let cmd = Command {
            argv: vec!["sh".into(), "-c".into(), WRITES.into()],
            cwd: cwd.to_str().unwrap().into(),
            stdin: Vec::new(),
            secrets: Vec::new(),
        };
        let claims = kernel::undeclared();
        let refused = ws.exec(&cmd, &claims, &[], &|| None, &|_, _| {});
        let refused = matches!(refused, Err(GatewayError::SandboxRefused(_)));
        assert!(refused, "{cwd:?}");
    }
    assert!(!missing.exists());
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
        under: &[],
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

/// More directories in each other than eft may open files, or than a path
/// has room for. It is made on this machine: no container gets to see it,
/// since one of those may bring down what the engine runs in.
#[test]
fn a_deep_tree_is_removed_as_any_other() {
    let (tmp, root) = root();
    let runtime = fixture(tmp.path(), &serde_json::json!([]));
    let provider = Fixture::new(&root, tmp.path());
    let spec = WorkspaceSpec {
        files: &[],
        under: &[],
        runtime: &runtime,
        memory_mb: 64,
    };
    let ws = provider.open(&spec).unwrap();
    let dir = PathBuf::from(ws.dir());
    let (tree, around) = (dir.join("tree"), dir.join("around"));
    fs::create_dir(&tree).unwrap();
    // From the inside out, so that no path is long.
    for n in 0..2_500 {
        fs::create_dir(&around).unwrap();
        fs::rename(&tree, around.join("d")).unwrap();
        if n % 100 == 0 {
            fs::set_permissions(&around, fs::Permissions::from_mode(0o300)).unwrap();
        }
        fs::rename(&around, &tree).unwrap();
    }
    ws.close().unwrap();
    assert!(!dir.exists());
}

/// What a program put there to lead a reader elsewhere, or to hang it, is
/// not copied.
#[test]
fn what_a_run_left_is_copied_without_its_links() {
    let (_tmp, root) = root();
    let dir = root.join("ws");
    fs::create_dir_all(dir.join("a/b")).unwrap();
    fs::write(root.join("yours"), "secret").unwrap();
    fs::write(dir.join("a/b/f"), "text").unwrap();
    fs::write(dir.join("run.sh"), "run").unwrap();
    fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(root.join("yours"), dir.join("file")).unwrap();
    std::os::unix::fs::symlink(&root, dir.join("dir")).unwrap();
    let fifo = process::Command::new("mkfifo")
        .arg(dir.join("fifo"))
        .status();
    assert!(fifo.unwrap().success());
    let sealed = dir.join("sealed");
    fs::write(&sealed, "x").unwrap();
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).unwrap();
    let mut left = left_in(&dir).unwrap().unwrap();
    // Nothing is sealed to root.
    left.retain(|f| f.path != "sealed");
    // When it was changed is kept, also in the next workspace.
    let at = left[0].modified.take();
    assert_eq!(at, fs::metadata(dir.join("a/b/f")).unwrap().modified().ok());
    left[1].modified = None;
    assert_eq!(left, [file("a/b/f", "text"), file("run.sh", "run")]);
    assert!(left_in(&dir.join("dir")).is_err());

    // Too much, though it takes no room here.
    let big = fs::File::create(dir.join("a/b/big")).unwrap();
    big.set_len((256 << 20) + 1).unwrap();
    assert_eq!(left_in(&dir).unwrap(), None);
}

/// What goes under the files of a workspace gives way to them, as the file
/// system has it, and keeps its time.
#[test]
fn what_is_in_the_way_of_a_file_is_left_out() {
    let (tmp, root) = root();
    let runtime = fixture(tmp.path(), &serde_json::json!([]));
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut under: Vec<File> = [
        "a.py",
        "tests/b.py",
        "tests/check.py",
        "tests/check.py/c",
        "tests/check.py/d/e",
        "data",
        "data2",
        "Tests/Check.py",
    ]
    .map(|path| file(path, "left"))
    .into();
    under[0].modified = Some(old);
    under[6].modified = Some(std::time::SystemTime::now() + Duration::from_secs(1_000_000));
    // A program can make one that is longer than any path may be.
    under.push(file(&["x".repeat(250).as_str(); 20].join("/"), "left"));
    let ws = Fixture::new(&root, tmp.path())
        .open(&WorkspaceSpec {
            files: &[file("tests/check.py", "real"), file("data/x", "real")],
            under: &under,
            runtime: &runtime,
            memory_mb: 64,
        })
        .unwrap();
    let dir = Path::new(ws.dir());
    let mut held = holds(dir);
    // A file of its own only where case counts.
    let ignores_case = fs::exists(tmp.path().join("ANSWERS.json")).unwrap();
    assert_eq!(held.remove("Tests/Check.py").is_none(), ignores_case);
    let of = |text: &str| -> Vec<&str> {
        let of = held.iter().filter(|(_, f)| f.0 == text.as_bytes());
        of.map(|(path, _)| path.as_str()).collect()
    };
    assert_eq!(of("real"), ["data/x", "tests/check.py"]);
    assert_eq!(of("left"), ["a.py", "data2", "tests/b.py"]);
    let at = fs::metadata(dir.join("a.py")).unwrap().modified().unwrap();
    assert_eq!(at, old);
    let at = |path| fs::metadata(dir.join(path)).unwrap().modified().unwrap();
    assert!(at("data2") <= at("tests/check.py"));
}

/// Something else may remove files too, such as what cleans up old ones.
#[test]
fn a_workspace_that_others_remove_files_from_is_not_forgotten() {
    let (tmp, root) = root();
    let runtime = fixture(tmp.path(), &serde_json::json!([]));
    let provider = Fixture::new(&root, tmp.path());
    let files: Vec<File> = (0..500).map(|n| file(&format!("d{n}/f"), "")).collect();
    let spec = WorkspaceSpec {
        files: &files,
        under: &[],
        runtime: &runtime,
        memory_mb: 64,
    };
    let ws = provider.open(&spec).unwrap();
    let dir = PathBuf::from(ws.dir());
    let (begun, begins) = std::sync::mpsc::channel();
    let paths: Vec<PathBuf> = files.iter().map(|f| dir.join(&f.path)).collect();
    let other = std::thread::spawn(move || {
        for (n, path) in paths.iter().enumerate() {
            let _ = fs::remove_file(path);
            let _ = fs::remove_dir(path.parent().unwrap());
            if n == 10 {
                begun.send(()).unwrap();
            }
        }
    });
    begins.recv().unwrap();
    // It may fail, but then the next one to open tries again.
    let _ = ws.close();
    other.join().unwrap();
    drop(provider.open(&spec).unwrap());
    // Only the lock of all is left.
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
}

/// It stays, with its lock, until one that opens can remove it.
#[test]
fn a_workspace_that_can_not_be_removed_is_in_nobodys_way() {
    let (tmp, root) = root();
    let runtime = fixture(tmp.path(), &serde_json::json!([]));
    let provider = Fixture::new(&root, tmp.path());
    let spec = WorkspaceSpec {
        files: &[],
        under: &[],
        runtime: &runtime,
        memory_mb: 64,
    };
    fs::create_dir(&root).unwrap();
    let (dead, lock) = (root.join("run-dead"), root.join("run-dead.lock"));
    fs::write(&lock, "").unwrap();
    // It is no directory, which is an error for every user.
    fs::write(&dead, "").unwrap();
    drop(provider.open(&spec).unwrap());
    assert!(dead.exists() && lock.exists());

    fs::remove_file(&dead).unwrap();
    fs::create_dir(&dead).unwrap();
    drop(provider.open(&spec).unwrap());
    assert!(!dead.exists() && !lock.exists());
}

/// The part of Docker that a workspace needs, with one container that is
/// there until `rm` is asked for it. Both `ps` and `rm` fail while the file
/// `down` is there. Each workspace that is a line of the file `stuck` has one
/// that can't be removed, and `rm` hangs on it while `hangs` is there. An image
/// that has `volume` in its name declares one.
const STAND_IN: &str = r#"#!/bin/sh
cd "${0%/*}" && echo "$*" >> asked || exit 1
case "$1" in
version) echo "1.0 linux/test" ;;
image) case "$*" in *volume*) echo "/data " ;; esac ;;
create) echo c1 > made; echo c1 ;;
start) echo 67108864 ;;
ps) [ -e down ] && exit 1
    for last; do :; done
    if [ -e stuck ] && grep -qx "${last##*=}" stuck; then echo c2; fi
    cat made 2>/dev/null; exit 0 ;;
rm) [ ! -e down ] && case "$*" in *c2) [ ! -e hangs ] || sleep 600; false ;; *) rm -f made ;; esac ;;
esac
"#;

/// Without an engine: how one is asked, and what is left when it fails.
#[test]
fn a_container_that_was_not_removed_is_not_forgotten() {
    if let Some(bin) = std::env::var_os("STAND_IN") {
        let (_tmp, root) = root();
        let provider = Container::new(Engine::Docker, &root);
        let runtime = |name: &str| format!("oci:{name}@sha256:{}", "0".repeat(64));
        let (plain, volume) = (runtime("plain"), runtime("volume"));
        let open = |runtime| {
            provider.open(&WorkspaceSpec {
                files: &[],
                under: &[],
                runtime,
                memory_mb: 64,
            })
        };
        let left = || fs::read_dir(&root).unwrap().count();
        let bin = Path::new(&bin);

        // Closed or dropped, it stays with its lock, since that alone says
        // that there is a container.
        let (one, two) = (open(&plain).unwrap(), open(&plain).unwrap());
        fs::write(bin.join("made"), "c1\n").unwrap();
        fs::write(bin.join("down"), "").unwrap();
        assert!(one.close().is_err());
        drop(two);
        assert_eq!(left(), 5);
        // Its files can go before the container does. An engine that fails is
        // not asked for the next one too.
        let asks = || {
            let asked = fs::read_to_string(bin.join("asked")).unwrap();
            asked.lines().filter(|line| line.starts_with("ps ")).count()
        };
        let before = asks();
        // Both are named.
        let why = provider.clean().unwrap_err().to_string();
        assert_eq!(why.matches("/run-").count(), 2, "{why}");
        assert_eq!((left(), asks()), (3, before + 1));
        fs::remove_file(bin.join("down")).unwrap();
        drop(open(&plain).unwrap());
        assert!(!bin.join("made").exists());
        assert_eq!(left(), 1);

        let ws = open(&plain).unwrap();
        provider.clean().unwrap();
        assert!(Path::new(ws.dir()).exists());
        drop(ws);

        // One container that stays keeps no other workspace, whether it is
        // asked for or another opens.
        for opens in [false, true] {
            for name in ["run-a", "run-b", "run-c"] {
                fs::create_dir(root.join(name)).unwrap();
                fs::write(root.join(format!("{name}.lock")), "").unwrap();
            }
            let first = dead(&root).remove(0);
            fs::write(bin.join("stuck"), &first).unwrap();
            match opens {
                true => drop(open(&plain).unwrap()),
                false => {
                    let why = provider.clean().unwrap_err().to_string();
                    assert!(why.contains(&format!("/{first}: ")), "{why}");
                    assert_eq!(why.matches("/run-").count(), 1, "{why}");
                }
            }
            assert_eq!(left(), 2);
            assert!(root.join(format!("{first}.lock")).exists());
            fs::remove_file(bin.join("stuck")).unwrap();
            provider.clean().unwrap();
            assert_eq!(left(), 1);
        }

        // The engine gets the directory itself, and reads no link or `..`.
        let ws = open(&plain).unwrap();
        let dir = Path::new(ws.dir());
        fs::create_dir_all(dir.join("deep/x")).unwrap();
        fs::create_dir(dir.join("deep/foo")).unwrap();
        std::os::unix::fs::symlink("deep/x", dir.join("l")).unwrap();
        let cmd = Command {
            argv: vec!["true".into()],
            cwd: format!("{}/l/../foo", ws.dir()),
            stdin: Vec::new(),
            secrets: Vec::new(),
        };
        let claims = Claims {
            reads: Vec::new(),
            writes: Vec::new(),
            risk: Risk::Destructive,
        };
        ws.exec(&cmd, &claims, &[], &|| None, &|_, _| {}).unwrap();
        let start = format!("--workdir={}/deep/foo ", ws.dir());
        let asked = fs::read_to_string(bin.join("asked")).unwrap();
        assert!(asked.contains(&start), "{asked}");
        drop(ws);

        let e = open(&volume).err().unwrap();
        assert!(e.to_string().contains("/data"), "{e}");
        let asked = fs::read_to_string(bin.join("asked")).unwrap();
        let all = |verb: &str, has: &str| {
            let mut of = asked.lines().filter(|line| line.starts_with(verb));
            assert!(of.all(|line| line.contains(has)), "{asked}");
        };
        all("create ", "--platform=linux/test");
        all("rm ", "--volumes");
        return;
    }
    with_stand_in("a_container_that_was_not_removed_is_not_forgotten", &[]);
}

/// The engine is there, and `rm` never ends for the first and the third. The
/// second goes, and the fourth is not tried.
#[test]
#[ignore = "waits two minutes for answers"]
fn a_container_that_hangs_keeps_no_other_workspace() {
    if let Some(bin) = std::env::var_os("STAND_IN") {
        let (_tmp, root) = root();
        fs::create_dir(&root).unwrap();
        for name in ["run-a", "run-b", "run-c", "run-d"] {
            fs::create_dir(root.join(name)).unwrap();
            fs::write(root.join(format!("{name}.lock")), "").unwrap();
        }
        let mut names = dead(&root);
        let bin = Path::new(&bin);
        fs::write(bin.join("stuck"), format!("{}\n{}", names[0], names[2])).unwrap();
        fs::write(bin.join("hangs"), "").unwrap();
        let why = Container::new(Engine::Docker, &root).clean().unwrap_err();
        let why = why.to_string();
        let gone = names.remove(1);
        assert!(!why.contains(&gone), "{why}");
        assert!(names.iter().all(|name| why.contains(name)), "{why}");
        names.sort();
        let mut left = dead(&root);
        left.sort();
        assert_eq!(left, names);
        let asked = fs::read_to_string(bin.join("asked")).unwrap();
        assert_eq!(asked.matches("rm ").count(), 2, "{asked}");
        return;
    }
    with_stand_in(
        "a_container_that_hangs_keeps_no_other_workspace",
        &["--ignored"],
    );
}

/// The workspaces in `root` that have a lock, in the order in which they are
/// cleaned up.
fn dead(root: &Path) -> Vec<String> {
    let names = fs::read_dir(root).unwrap().map(|e| e.unwrap().file_name());
    let names = names.map(|name| name.into_string().unwrap());
    let dead = names.filter_map(|n| n.strip_suffix(".lock").map(str::to_string));
    dead.collect()
}

/// Runs the test `name` in a process that finds the stand-in first.
fn with_stand_in(name: &str, more: &[&str]) {
    let tmp = tempfile::tempdir().unwrap();
    let docker = tmp.path().join("docker");
    fs::write(&docker, STAND_IN).unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let out = process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .args(more)
        .env("PATH", format!("{}:{path}", tmp.path().display()))
        .env("STAND_IN", tmp.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out.stdout).contains("1 passed"), "{out:?}");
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
            under: &[],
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
        // What a compiler built there runs.
        let built = sh(&*ws, "cp /bin/busybox /tmp/ && /tmp/busybox echo runs");
        assert_eq!(text(&built.stdout), "runs");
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
            (VOLUME, "/var/lib/registry"),
        ] {
            let spec = WorkspaceSpec {
                files: &[],
                under: &[],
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
