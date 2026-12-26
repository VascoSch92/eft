//! What `--help` says for each command, as a snapshot: a change to a
//! command's flags or words shows up in review.

use std::process::Command;

#[test]
fn the_help_of_each_command() {
    let commands: [&[&str]; 26] = [
        &[],
        &["bump"],
        &["cand"],
        &["cand", "new"],
        &["cand", "list"],
        &["cand", "submit"],
        &["cand", "show"],
        &["cand", "review"],
        &["cand", "drop"],
        &["init"],
        &["list"],
        &["log"],
        &["log", "show"],
        &["log", "verify"],
        &["log", "tail"],
        &["mcp"],
        &["mcp", "add"],
        &["mcp", "list"],
        &["mcp", "rm"],
        &["rollback"],
        &["run"],
        &["secret"],
        &["secret", "set"],
        &["secret", "list"],
        &["secret", "rm"],
        &["train"],
    ];
    let mut all = Vec::new();
    for args in commands {
        let out = Command::new(env!("CARGO_BIN_EXE_eft"))
            .args(args)
            .arg("--help")
            .output()
            .unwrap();
        let line = ["eft"]
            .iter()
            .chain(args.iter())
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(out.status.code(), Some(0), "{line:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{line:?}: {out:?}");
        let help = String::from_utf8(out.stdout).unwrap();
        // Each command it lists is one of these too, so none is left out.
        let listed = help
            .lines()
            .skip_while(|l| *l != "Commands:")
            .skip(1)
            .take_while(|l| !l.is_empty())
            .filter_map(|l| l.split_whitespace().next())
            .filter(|name| *name != "help");
        for name in listed {
            let sub: Vec<&str> = args.iter().copied().chain([name]).collect();
            assert!(commands.contains(&&sub[..]), "{sub:?} has no help here");
        }
        all.push(format!(
            "── {} --help ──\n{}",
            line.join(" "),
            help.trim_end()
        ));
    }
    insta::assert_snapshot!(all.join("\n\n"));
}
