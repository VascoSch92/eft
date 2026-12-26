//! `eft mcp`, on an agent that `eft init` made and a server on this machine.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;

/// An MCP server with one tool, for whoever sends the key. Returns its URL.
fn server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let (mut head, mut line) = (String::new(), String::new());
            while line != "\r\n" {
                line.clear();
                if stream.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                head.push_str(&line.to_ascii_lowercase());
            }
            let size = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "));
            let size: usize = size.map_or(0, |n| n.trim().parse().unwrap());
            stream.read_exact(&mut vec![0; size]).unwrap();
            let (status, body) = if head.contains("authorization: bearer s3cr3t\r\n") {
                let tools = r#"[{"name": "look", "description": "Looks.", "inputSchema": {}}]"#;
                let result =
                    format!(r#"{{"jsonrpc": "2.0", "id": 1, "result": {{"tools": {tools}}}}}"#);
                ("200 OK", result)
            } else {
                ("401 Unauthorized", String::new())
            };
            let size = body.len();
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {size}\r\nconnection: close\r\n\r\n{body}"
            );
            stream.get_mut().write_all(reply.as_bytes()).unwrap();
        }
    });
    url
}

fn eft(home: &Path, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_eft"))
        .args(args)
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .envs(["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"].map(|k| (k, "t")))
        .envs(["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"].map(|k| (k, "t@t")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that asks for nothing may be over.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_server_is_added_with_its_key_and_asked_and_then_removed() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let toml = home.join(".eft/source/eft.toml");
    let said = |out: &Output| String::from_utf8([&out.stdout[..], &out.stderr].concat()).unwrap();
    let ok = |args: &[&str], stdin: &str| {
        let out = eft(home, args, stdin);
        assert!(out.status.success(), "{args:?}: {}", said(&out));
        said(&out)
    };
    ok(&["init"], "");
    let before = fs::read_to_string(&toml).unwrap();
    let url = server();

    // The key is asked for, since there is no secret of that name.
    let added = ok(
        &["mcp", "add", "docs", &url, "--key", "k", "--about", "it"],
        "s3cr3t\n",
    );
    assert!(added.ends_with("docs: 1 tool.\n"), "{added}");
    let now = fs::read_to_string(&toml).unwrap();
    assert!(
        now.contains("\"tool-mcp\"") && now.contains("key = \"k\""),
        "{now}"
    );
    assert!(!now.contains("s3cr3t"), "{now}");
    assert_eq!(ok(&["mcp", "list"], ""), format!("docs  {url}  key k\n"));

    // One that can't be asked is added all the same, and that is said.
    let out = eft(home, &["mcp", "add", "locked", &url], "");
    let why = said(&out);
    assert!(
        !out.status.success() && why.contains("locked is added, but"),
        "{why}"
    );
    assert!(why.contains("needs a key"), "{why}");
    // Refused before anything is asked or written.
    for (name, url) in [
        ("docs", &url[..]),
        ("a b", &url),
        ("x", "http://a.example/"),
    ] {
        assert!(
            !eft(home, &["mcp", "add", name, url], "").status.success(),
            "{name}"
        );
    }

    ok(&["mcp", "rm", "locked"], "");
    ok(&["mcp", "rm", "docs"], "");
    assert_eq!(fs::read_to_string(&toml).unwrap(), before);
    assert!(!eft(home, &["mcp", "rm", "docs"], "").status.success());
}
