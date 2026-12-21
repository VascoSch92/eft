//! Holds a program to a few directories, by the sandbox of the system.
//!
//! On macOS that is Seatbelt, through `sandbox-exec`. The program and
//! everything it starts can do nothing but what is allowed here:
//!
//! - read the system's own programs and libraries, the developer tools,
//!   and the directories it is given;
//! - write in the directories it is given for that;
//! - open connections, if it is given the network.
//!
//! So it reads no file of your home, sees none of its names, and does not
//! open the terminal. The rules can't be put off from inside.
//!
//! No other system has a sandbox here yet: there [`confined`] gives
//! nothing, and the caller decides what that means.

use std::path::Path;
use std::process::Command;

/// What a confined program may reach, besides the system's own files.
/// Each path is a real one: the system knows a file by where it is, not by
/// a link to it.
pub struct Reach<'a> {
    /// The directories it may read, and run the programs of.
    pub read: &'a [&'a Path],
    /// The directories it may write in as well.
    pub write: &'a [&'a Path],
    /// Whether it may open connections.
    pub network: bool,
}

/// The start of a command that is held to `reach`: the program and its
/// arguments come after. `None` on a system with no sandbox here yet.
pub fn confined(reach: &Reach<'_>) -> Option<Command> {
    #[cfg(target_os = "macos")]
    {
        let mut held = Command::new("/usr/bin/sandbox-exec");
        held.arg("-p").arg(seatbelt::profile(reach));
        Some(held)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = reach;
        None
    }
}

#[cfg(target_os = "macos")]
mod seatbelt {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    use super::Reach;

    /// The system's own files: its programs and libraries, what they are
    /// set up with, and the developer tools.
    const SYSTEM: [&str; 5] = [
        "/usr",
        "/bin",
        "/System",
        "/private/etc",
        "/Library/Developer",
    ];

    /// The devices a program reads. The terminal is none of them.
    const DEVICES: [&str; 4] = ["/dev/null", "/dev/urandom", "/dev/random", "/dev/zero"];

    /// Files that programs of the system read to find the developer
    /// tools: the link to the ones you chose, which `cc` of `/usr/bin`
    /// runs, and whether you agreed to their licence. And the link to the
    /// shell that `sh` is.
    const CHOSEN: [&str; 3] = [
        "/private/var/db/xcode_select_link",
        "/Library/Preferences/com.apple.dt.Xcode.plist",
        "/private/var/select/sh",
    ];

    /// The links of `/` that a path may start with.
    const LINKS: [&str; 3] = ["/etc", "/var", "/tmp"];

    /// Where the system answers a lookup of a host's name.
    const NAMES: &str = "/private/var/run/mDNSResponder";

    /// The rules of `reach`, as Seatbelt reads them.
    pub fn profile(reach: &Reach<'_>) -> OsString {
        let mut read: Vec<PathBuf> = SYSTEM.iter().map(PathBuf::from).collect();
        if let Ok(tools) = fs::canonicalize(CHOSEN[0]) {
            // An Xcode is one bundle, and its tools read the rest of it.
            let bundle = tools
                .ancestors()
                .nth(2)
                .filter(|_| tools.ends_with("Contents/Developer"));
            read.push(bundle.map(Path::to_path_buf).unwrap_or(tools));
        }
        read.extend(
            reach
                .read
                .iter()
                .chain(reach.write)
                .map(|p| p.to_path_buf()),
        );

        // A path is walked from `/`, so each directory above is seen, and
        // no more than seen: not what else is in it.
        let mut seen: BTreeSet<&Path> = LINKS.iter().map(Path::new).collect();
        for dir in &read {
            seen.extend(dir.ancestors().skip(1));
        }
        if reach.network {
            seen.extend(Path::new(NAMES).ancestors().take(2));
        }
        let seen = Vec::from_iter(seen);

        let mut rules = b"(version 1)\n(deny default)\n(allow process-fork)\n\
                          (allow signal (target same-sandbox))\n(allow sysctl-read)\n"
            .to_vec();
        let rules = &mut rules;
        allow(rules, "process-exec", "subpath", &read);
        allow(rules, "file-read-metadata", "literal", &seen);
        allow(rules, "file-read*", "subpath", &read);
        allow(rules, "file-read*", "literal", &["/"]);
        allow(rules, "file-read*", "literal", &CHOSEN);
        allow(rules, "file-read*", "literal", &DEVICES);
        allow(rules, "file-write*", "subpath", reach.write);
        allow(rules, "file-write*", "literal", &["/dev/null"]);
        if reach.network {
            // A connection to a host, and the lookup of its name.
            allow(rules, "network-outbound", "literal", &[NAMES]);
            rules.extend(b"(allow network-outbound (remote tcp \"*:*\"))\n");
        }
        OsString::from_vec(std::mem::take(rules))
    }

    /// Adds one rule: `what` is allowed on each of `paths`, taken as `how`.
    fn allow<P: AsRef<Path>>(rules: &mut Vec<u8>, what: &str, how: &str, paths: &[P]) {
        // A rule that names no path would allow it on every path.
        if paths.is_empty() {
            return;
        }
        rules.extend(format!("(allow {what}").bytes());
        for path in paths {
            rules.extend(format!(" ({how} \"").bytes());
            // A path may hold what would end it.
            for byte in path.as_ref().as_os_str().as_bytes() {
                if matches!(byte, b'"' | b'\\') {
                    rules.push(b'\\');
                }
                rules.push(*byte);
            }
            rules.extend(b"\")");
        }
        rules.extend(b")\n");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::fs;
    use std::net::TcpListener;
    use std::path::Path;
    use std::process::Output;

    use super::{Reach, confined};

    /// Runs `script` by `/bin/sh`, held to `reach`, in the directory it
    /// may write in.
    fn sh(reach: &Reach<'_>, script: &str) -> Output {
        let mut held = confined(reach).unwrap();
        held.args(["/bin/sh", "-c", script])
            .current_dir(reach.write[0]);
        held.output().unwrap()
    }

    /// A directory for a test, by its real path, with `own/` to write in,
    /// `given/file` to read and `kept/file`, which is nobody's.
    fn dirs() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap();
        for (name, file) in [
            ("own", None),
            ("given", Some("file")),
            ("kept", Some("file")),
        ] {
            fs::create_dir(dir.join(name)).unwrap();
            if let Some(file) = file {
                fs::write(dir.join(name).join(file), name).unwrap();
            }
        }
        (tmp, dir)
    }

    fn said(out: &Output) -> String {
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    }

    #[test]
    fn it_reads_and_writes_what_it_is_given_and_nothing_else() {
        let (_tmp, dir) = dirs();
        let (own, given, kept) = (dir.join("own"), dir.join("given"), dir.join("kept"));
        let reach = Reach {
            read: &[&given],
            write: &[&own],
            network: false,
        };
        let at = |p: &Path| p.display().to_string();

        // What it is given.
        let out = sh(
            &reach,
            &format!(
                "cat {0}/file && echo new > {1}/new && cat {1}/new && ls /usr/bin/true",
                at(&given),
                at(&own)
            ),
        );
        assert!(out.status.success(), "{}", said(&out));
        assert_eq!(said(&out), "givennew\n/usr/bin/true\n");
        assert_eq!(fs::read_to_string(own.join("new")).unwrap(), "new\n");

        // And nothing else: each of these is refused.
        let home = std::env::var("HOME").unwrap();
        for script in [
            format!("cat {}/file", at(&kept)),
            format!("ls {}", at(&kept)),
            format!("ls {}", at(&dir)),
            format!("test -e {}/file", at(&kept)),
            format!("echo x > {}/file", at(&kept)),
            format!("echo x > {}/new", at(&kept)),
            format!("echo x > {}/file", at(&given)),
            format!("rm {}/file", at(&given)),
            format!("ls {home}"),
            format!("test -e {home}"),
            // A new terminal, which anyone may open.
            ": < /dev/ptmx".to_string(),
            // Not by a link either.
            format!(
                "ln -s {0}/file {1}/link && cat {1}/link",
                at(&kept),
                at(&own)
            ),
        ] {
            let out = sh(&reach, &script);
            assert!(!out.status.success(), "{script}: {}", said(&out));
        }
        assert_eq!(fs::read_to_string(kept.join("file")).unwrap(), "kept");
        assert_eq!(fs::read_to_string(given.join("file")).unwrap(), "given");
        assert!(!kept.join("new").exists());

        // Given no directory to write in, it writes in none.
        let reach = Reach {
            read: &[&own],
            write: &[],
            network: false,
        };
        let mut held = confined(&reach).unwrap();
        held.args(["/bin/sh", "-c", "cat new && echo x > more"]);
        let out = held.current_dir(&own).output().unwrap();
        assert!(!out.status.success(), "{}", said(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "new\n");
        assert!(!own.join("more").exists());
    }

    #[test]
    fn it_opens_a_connection_only_with_the_network() {
        let (_tmp, dir) = dirs();
        let own = dir.join("own");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
        let run = |network| {
            let reach = Reach {
                read: &[],
                write: &[&own],
                network,
            };
            let mut held = confined(&reach).unwrap();
            held.args(["/bin/bash", "-c", &script]).current_dir(&own);
            held.output().unwrap()
        };

        let out = run(false);
        assert!(!out.status.success(), "{}", said(&out));
        assert!(listener.accept().is_err());

        let out = run(true);
        assert!(out.status.success(), "{}", said(&out));
        assert!(listener.accept().is_ok());
    }

    #[test]
    fn a_path_with_a_quote_is_one_path() {
        let (_tmp, dir) = dirs();
        let odd = dir.join("o\"dd\\ (subpath \"");
        fs::create_dir(&odd).unwrap();
        let reach = Reach {
            read: &[],
            write: &[&odd],
            network: false,
        };
        // The script gets a path by the environment, not in its text.
        let run = |script: &str, path: &Path| {
            let mut held = confined(&reach).unwrap();
            held.args(["/bin/sh", "-c", script]).current_dir(&odd);
            held.env("AT", path).output().unwrap()
        };
        let out = run("echo x > \"$AT/new\" && cat \"$AT/new\"", &odd);
        assert!(out.status.success(), "{}", said(&out));
        assert_eq!(said(&out), "x\n");
        // What is beside it is as closed as before.
        let out = run("cat \"$AT\"", &dir.join("kept/file"));
        assert!(!out.status.success(), "{}", said(&out));
    }
}
