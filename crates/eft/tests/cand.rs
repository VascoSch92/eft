//! `eft cand` and `eft rollback`, with the real binary and a home of its
//! own: a candidate that passes the gate becomes the agent, one that does
//! not is refused and says why, and a rollback runs an earlier commit.
//!
//! The candidate that passes is a plugin of its own, a copy of the default
//! policy, so the gate builds it with this machine's cargo.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Runs eft with `home` as its home, and this machine's compiler.
fn eft(home: &Path, args: &[&str]) -> Output {
    eft_in(home, home, args)
}

/// Runs eft in the directory `dir`.
fn eft_in(dir: &Path, home: &Path, args: &[&str]) -> Output {
    let own = PathBuf::from(std::env::var_os("HOME").unwrap());
    let or = |name: &str, dir: &str| std::env::var_os(name).unwrap_or(own.join(dir).into());
    Command::new(env!("CARGO_BIN_EXE_eft"))
        .args(args)
        .env("HOME", home)
        .env("CARGO_HOME", or("CARGO_HOME", ".cargo"))
        .env("RUSTUP_HOME", or("RUSTUP_HOME", ".rustup"))
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// What eft prints when it succeeds.
fn says(home: &Path, args: &[&str]) -> String {
    let out = eft(home, args);
    assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    text(&out.stdout)
}

/// What eft says when it fails, with exit code 1.
fn fails(home: &Path, args: &[&str]) -> String {
    let out = eft(home, args);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{args:?}: {}",
        text(&out.stdout)
    );
    text(&out.stderr)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    text(&out.stdout).trim().to_string()
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// Makes a candidate. Returns its id and its directory.
fn new(home: &Path) -> (String, PathBuf) {
    let said = says(home, &["cand", "new"]);
    let id = said.strip_prefix("Made candidate ").unwrap();
    let id = id.split_once('.').unwrap().0.to_string();
    let dir = home.join(".eft/candidates").join(&id);
    assert!(
        said.contains(&format!("  eft cand submit {id}\n")),
        "{said}"
    );
    assert!(said.contains(&format!("{}\n", dir.display())), "{said}");
    (id, dir)
}

/// What a candidate changes: its files, and the `eft.toml` it returns.
type Change<'a> = &'a dyn Fn(&Path, String) -> String;

/// Makes a candidate, changes `eft.toml` in it with `change` and commits.
/// Returns its id and its directory.
fn candidate(home: &Path, change: impl Fn(&Path, String) -> String) -> (String, PathBuf) {
    let (id, dir) = new(home);
    let manifest = fs::read_to_string(dir.join("eft.toml")).unwrap();
    let changed = change(&dir, manifest.clone());
    fs::write(dir.join("eft.toml"), changed).unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "change"]);
    (id, dir)
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_candidate_that_passes_is_the_agent_and_one_that_does_not_says_why() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // A git of yours may name a first branch anything. The agent's is main.
    fs::write(home.join(".gitconfig"), "[init]\n\tdefaultBranch = other\n").unwrap();
    says(home, &["init"]);
    let source = home.join(".eft/source");
    let first = git(&source, &["rev-parse", "HEAD"]);
    assert_eq!(git(&source, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(says(home, &["cand", "list"]), "");

    // A policy of its own next to the default one: a crate, built here.
    // It was learned, and says from what.
    const LEARNED: &str = "kind = \"policy\"\ntier = \"free\"\n\
        learned_from = [\"conv_1\", \"conv_2\"]\nsignal = \"you denied the same call twice\"\n";
    const BOTH: &str = "policies = [\"policy-base\", \"my-policy\"]";
    let (id, dir) = candidate(home, |dir, manifest| {
        copy(
            &dir.join("plugins/policy-base"),
            &dir.join("plugins/my-policy"),
        );
        fs::write(dir.join("plugins/my-policy/plugin.toml"), LEARNED).unwrap();
        let bound = manifest.replace("policies = [\"policy-base\"]", BOTH);
        assert_ne!(bound, manifest);
        bound
    });
    let tip = git(&dir, &["rev-parse", "HEAD"]);
    let listed = says(home, &["cand", "list"]);
    assert!(
        listed.starts_with(&format!("{id}  {}  draft  ", &tip[..12])),
        "{listed}"
    );
    // Nothing moved yet.
    assert_eq!(git(&source, &["rev-parse", "main"]), first);

    // Submitted from its own directory, which is gone once it has landed.
    let out = eft_in(&dir, home, &["cand", "submit", &id]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    let (passed, gone) = said.split_once('\n').unwrap();
    let tag = passed.split_once(", as ").unwrap().1.trim_end_matches('.');
    assert!(passed.starts_with(&format!("Candidate {id} passed.")) && tag.starts_with("h/"));
    assert_eq!(
        gone,
        "You are in its directory, which is gone now: `cd` out of it.\n"
    );
    assert_eq!(
        git(&source, &["rev-parse", "main", "HEAD", tag]),
        [&tip[..]; 3].join("\n")
    );
    assert_eq!(git(&source, &["status", "--porcelain"]), "");
    assert!(
        fs::read_to_string(source.join("eft.toml"))
            .unwrap()
            .contains(BOTH)
    );
    assert!(source.join("plugins/my-policy/src/lib.rs").is_file());
    // What landed names the conversations that it came from.
    let versions = versions::Versions::open(&source).unwrap();
    let main = versions.resolve("main").unwrap();
    let learned = versions.plugin_file(&main, "my-policy").unwrap().unwrap();
    let from: Vec<&str> = learned.learned_from.iter().map(|id| &id.0[..]).collect();
    assert_eq!(from, ["conv_1", "conv_2"]);
    let signal = learned.signal.as_deref();
    assert_eq!(signal, Some("you denied the same call twice"));
    let base = versions.plugin_file(&main, "policy-base").unwrap().unwrap();
    assert!(base.learned_from.is_empty() && base.signal.is_none());
    assert_eq!(says(home, &["cand", "list"]), "");
    assert!(!dir.exists());
    // The ledger still has what happened to it: each state it came to,
    // and the commit that landed. It is in the store, and no conversation.
    let states = |id: &str| {
        let shown = says(home, &["cand", "show", id]);
        let state = |line: &str| line.split_whitespace().nth(1).unwrap().to_string();
        (shown.lines().map(state).collect::<Vec<_>>(), shown)
    };
    let (run, shown) = states(&id);
    let passes = "draft submitted building mechanical validating gating accepted";
    assert_eq!(run.join(" "), passes, "{shown}");
    assert!(shown.trim_end().ends_with(&tip[..12]), "{shown}");
    assert!(home.join(".eft/store/ledger/log").is_dir());
    assert!(!text(&eft(home, &["list"]).stdout).contains("ledger"));
    let e = fails(home, &["cand", "show", "none"]);
    assert_eq!(e, "eft: the ledger has no candidate `none`\n");
    // The agent loads with it, up to the key that this home lacks.
    let run = eft(home, &["run", "--plain"]);
    let e = text(&run.stderr);
    assert!(run.status.success() || e.contains("is not set"), "{e}");

    // What the gate refuses, and what it says. Nothing lands.
    let refused: [(&str, Change); 3] = [
        (
            "it changes plugins/policy-base/src/lib.rs:",
            &|dir, manifest| {
                let file = dir.join("plugins/policy-base/src/lib.rs");
                let lib = fs::read_to_string(&file).unwrap();
                fs::write(file, format!("{lib}// more\n")).unwrap();
                manifest
            },
        ),
        ("it changes eft.toml outside [plugins]", &|_, manifest| {
            manifest.replace("model_calls = 50 ", "model_calls = 500")
        }),
        ("it takes `policy-base` out", &|_, manifest| {
            manifest.replace(BOTH, "policies = [\"my-policy\"]")
        }),
    ];
    let mut ids = Vec::new();
    for (why, change) in refused {
        let (id, _) = candidate(home, change);
        let e = fails(home, &["cand", "submit", &id]);
        assert!(
            e.starts_with(&format!("eft: candidate `{id}`: ")) && e.contains(why),
            "{e}"
        );
        assert_eq!(git(&source, &["rev-parse", "main"]), tip);
        // The ledger says why too.
        let (run, shown) = states(&id);
        assert_eq!(run.join(" "), "draft submitted building rejected");
        assert!(shown.lines().last().unwrap().contains(why), "{shown}");
        ids.push(id);
    }
    // A submodule is refused too, also when eft is started where a
    // .gitmodules says to leave it out of what changed.
    let (id, dir) = new(home);
    let entry = format!("160000,{tip},sub");
    git(&dir, &["update-index", "--add", "--cacheinfo", &entry]);
    git(&dir, &["commit", "-q", "-m", "change"]);
    let hide = "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n";
    fs::write(dir.join(".gitmodules"), hide).unwrap();
    let out = eft_in(&dir, home, &["cand", "submit", &id]);
    let e = text(&out.stderr);
    assert!(
        out.status.code() == Some(1) && e.contains("it changes sub:"),
        "{e}"
    );
    assert_eq!(git(&source, &["rev-parse", "main"]), tip);
    fs::remove_file(dir.join(".gitmodules")).unwrap();
    git(&dir, &["reset", "-q", "--hard"]);
    ids.push(id);

    let listed = says(home, &["cand", "list"]);
    assert_eq!(
        listed
            .lines()
            .filter(|l| l.contains("  rejected: it "))
            .count(),
        4
    );
    for id in &ids {
        says(home, &["cand", "drop", id]);
    }
    assert_eq!(says(home, &["cand", "list"]), "");
    // Removed, they are still in the ledger, as they ended. One that is
    // removed before it ended is cancelled.
    assert_eq!(
        states(&ids[0]).0.join(" "),
        "draft submitted building rejected"
    );
    let (id, _) = new(home);
    says(home, &["cand", "drop", &id]);
    assert_eq!(states(&id).0.join(" "), "draft cancelled");
    let e = fails(home, &["cand", "submit", &ids[0]]);
    assert!(e.contains("there is no candidate"), "{e}");

    // Back to the first commit, and forward again. main keeps both.
    let said = says(home, &["rollback", &first]);
    assert!(
        said.contains("`eft rollback main` runs the latest again"),
        "{said}"
    );
    assert_eq!(
        git(&source, &["rev-parse", "HEAD", "main"]),
        format!("{first}\n{tip}")
    );
    assert!(!source.join("plugins/my-policy").exists());
    says(home, &["rollback", "main"]);
    assert_eq!(git(&source, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(git(&source, &["rev-parse", "HEAD"]), tip);
    let e = fails(home, &["rollback", "h/none"]);
    assert!(e.contains("names no commit"), "{e}");

    // A candidate whose directory holds a file that is not committed
    // lands, and eft says that the directory stays.
    let (id, dir) = candidate(home, |dir, manifest| {
        fs::write(dir.join("note"), "").unwrap();
        manifest.replace(BOTH, "policies = [\"my-policy\", \"policy-base\"]")
    });
    git(&dir, &["rm", "-q", "--cached", "note"]);
    git(&dir, &["commit", "-q", "--amend", "-m", "change"]);
    let said = says(home, &["cand", "submit", &id]);
    // Git names the directory by its real path.
    let real = dir.canonicalize().unwrap();
    assert!(
        said.contains(&format!("and stays:\n  {}\n", real.display())),
        "{said}"
    );
    assert!(dir.join("note").exists());
    assert_ne!(git(&source, &["rev-parse", "main"]), tip);

    // The source has what this eft ships. After a change of yours to one
    // of eft's plugins it has not, and a bump takes eft's again, as one
    // commit.
    let has = "The agent's source has what this eft ships.\n";
    assert_eq!(says(home, &["bump"]), has);
    let file = source.join("plugins/tool-fs/src/lib.rs");
    let shipped = fs::read_to_string(&file).unwrap();
    fs::write(&file, format!("{shipped}// yours\n")).unwrap();
    // And one to your policy, which is then no longer the crate that eft
    // ships built: it has to be built here.
    let policy = source.join("plugins/my-policy/src/lib.rs");
    let yours = format!("{}// yours\n", fs::read_to_string(&policy).unwrap());
    fs::write(&policy, &yours).unwrap();
    git(&source, &["commit", "-q", "-a", "-m", "yours"]);
    let before = git(&source, &["rev-parse", "main"]);
    // On this machine nothing is built: the compiler is not there. That
    // is not the policy's doing: it is not unbound, and nothing moves.
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        bin.join("rustc"),
        "#!/bin/sh\necho 'error: no network' >&2\nexit 101\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(bin.join("rustc"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::var("PATH").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_eft"))
        .arg("bump")
        .env("HOME", home)
        .env("PATH", format!("{}:{path}", bin.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let e = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{e}");
    assert!(
        e.contains("plugin `my-policy` was not built: error: no network"),
        "{e}"
    );
    assert_eq!(git(&source, &["rev-parse", "main"]), before);
    let said = says(home, &["bump"]);
    let now = git(&source, &["rev-parse", "main"]);
    let took = |main: &str| format!("Took what this eft ships: main is at {}.\n", &main[..12]);
    assert_eq!(said, took(&now));
    assert_eq!(git(&source, &["rev-parse", "main^"]), before);
    assert_eq!(fs::read_to_string(&file).unwrap(), shipped);
    assert_eq!(fs::read_to_string(&policy).unwrap(), yours);
    assert_eq!(git(&source, &["status", "--porcelain"]), "");
    assert_eq!(says(home, &["bump"]), has);
    // Your policy is still bound, and the agent loads.
    assert!(
        fs::read_to_string(source.join("eft.toml"))
            .unwrap()
            .contains("\"my-policy\"")
    );
    let run = eft(home, &["run", "--plain"]);
    let e = text(&run.stderr);
    assert!(run.status.success() || e.contains("is not set"), "{e}");
    // While the agent is rolled back, main moves and what runs does not.
    fs::write(&file, format!("{shipped}// yours\n")).unwrap();
    git(&source, &["commit", "-q", "-a", "-m", "yours"]);
    says(home, &["rollback", &now[..12]]);
    let said = says(home, &["bump"]);
    let main = git(&source, &["rev-parse", "main"]);
    let back = "The agent is rolled back: `eft rollback main` runs the latest.\n";
    assert_eq!(said, format!("{}{back}", took(&main)));
    assert_eq!(git(&source, &["rev-parse", "HEAD"]), now);
    says(home, &["rollback", "main"]);
    assert_eq!(git(&source, &["rev-parse", "HEAD"]), main);
    assert_eq!(fs::read_to_string(&file).unwrap(), shipped);

    // A ledger with a line that was changed is not shown as what happened.
    let log = home.join(".eft/store/ledger/log");
    let mut segments: Vec<PathBuf> = fs::read_dir(log)
        .unwrap()
        .map(|f| f.unwrap().path())
        .collect();
    segments.retain(|f| f.extension().is_some_and(|e| e == "jsonl"));
    segments.sort();
    let lines = fs::read_to_string(&segments[0]).unwrap();
    let changed = lines.replacen("\"state\":\"Rejected\"", "\"state\":\"Accepted\"", 1);
    assert_ne!(changed, lines);
    fs::write(&segments[0], changed).unwrap();
    let e = fails(home, &["cand", "show", &ids[0]]);
    assert!(
        e.starts_with("eft: the ledger was changed, at its line "),
        "{e}"
    );
}

/// A source that an eft wrote before a plugin had a `plugin.toml` runs,
/// takes a candidate, and gets the files with a bump.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_source_from_before_plugin_toml_runs_and_takes_candidates_and_a_bump() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    says(home, &["init"]);
    let source = home.join(".eft/source");
    git(&source, &["rm", "-q", "plugins/*/plugin.toml"]);
    // With a tool of yours that has none either.
    copy(
        &source.join("plugins/tool-fs"),
        &source.join("plugins/mine"),
    );
    let file = source.join("eft.toml");
    let manifest = fs::read_to_string(&file).unwrap();
    let (alone, both) = ("tools = [\"mine\"]", "tools = [\"mine\", \"tool-shell\"]");
    let yours = manifest.replace("tools = [\"tool-fs\", \"tool-shell\"]", alone);
    assert_ne!(yours, manifest);
    fs::write(&file, yours).unwrap();
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "before"]);
    let loads = || {
        let run = eft(home, &["run", "--plain"]);
        let e = text(&run.stderr);
        assert!(run.status.success() || e.contains("is not set"), "{e}");
    };
    loads();
    let submits = |change: Change| {
        let (id, _) = candidate(home, change);
        let out = eft(home, &["cand", "submit", &id]);
        if !out.status.success() {
            says(home, &["cand", "drop", &id]);
        }
        text(&out.stdout) + &text(&out.stderr)
    };
    let drops_shell: Change = &|_, manifest| manifest.replace(both, alone);
    let binds_shell: Change = &|_, manifest| manifest.replace(alone, both);

    // It binds a plugin that eft ships.
    let said = submits(binds_shell);
    assert!(said.contains(" passed."), "{said}");
    // Your own crate is changed only with the file.
    let changes = |dir: &Path| {
        let lib = dir.join("plugins/mine/src/lib.rs");
        let text = fs::read_to_string(&lib).unwrap();
        fs::write(lib, format!("{text}// more\n")).unwrap();
    };
    let said = submits(&|dir, manifest| {
        changes(dir);
        manifest
    });
    assert!(said.contains("it has no plugin.toml"), "{said}");
    let said = submits(&|dir, manifest| {
        changes(dir);
        let says = "kind = \"tool\"\ntier = \"free\"\n";
        fs::write(dir.join("plugins/mine/plugin.toml"), says).unwrap();
        manifest
    });
    assert!(said.contains(" passed."), "{said}");

    // A bump brings the files of what eft ships, and unbinds nothing.
    let bound = fs::read_to_string(&file).unwrap();
    let said = says(home, &["bump"]);
    assert!(said.starts_with("Took what this eft ships"), "{said}");
    assert!(source.join("plugins/tool-shell/plugin.toml").is_file());
    assert_eq!(fs::read_to_string(&file).unwrap(), bound);
    loads();

    // The recipe of main freezes what it names (T1), and one that eft
    // can't read lets nothing through.
    let recipe = |params: &str| {
        let rest = "[objective]\noutcomes = [\"denied_refused\"]\n\n[windows]\ndev = 1\n\
                    gate = 1\ntest = 1\n\n[gate]\ncap = 1\nqueries = 1\n\n";
        fs::write(source.join("train.toml"), format!("{rest}{params}")).unwrap();
        git(&source, &["add", "-A"]);
        git(&source, &["commit", "-q", "-m", "recipe"]);
    };
    recipe("[params]\nfrozen = [\"tool.tool-shell\"]\n");
    let said = submits(drops_shell);
    let why = "it changes the tool `tool-shell`, frozen by train.toml, which only you change";
    assert!(said.contains(why), "{said}");
    assert!(!said.contains("no such plugin"), "{said}");
    recipe("[params]\nfrozen = [\"sandbox\"]\n");
    let said = submits(drops_shell);
    assert!(said.contains("eft: train.toml:"), "{said}");
    // A name that no plugin has is told, and holds nothing up.
    recipe("[params]\ntrainable = [\"tool.*\", \"policy.later\"]\n");
    let said = submits(drops_shell);
    assert!(said.contains(" passed."), "{said}");
    let told = "eft: train.toml: [params] names `policy.later`, and main has no such plugin\n";
    assert!(said.contains(told), "{said}");
    let said = submits(binds_shell);
    assert!(said.contains(" passed."), "{said}");
}
