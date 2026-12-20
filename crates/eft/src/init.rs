//! `eft init`: create the source, `~/.eft/source/`, and the store.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Args;

use crate::exit_codes;

/// The default plugins, as (name, component), if `plugins/build.sh` had
/// built them when eft was built. See `build.rs`.
const PLUGINS: Option<&[(&str, &[u8])]> = include!(concat!(env!("OUT_DIR"), "/plugins.rs"));

/// What a plugin you or the agent write later is built with: the
/// interfaces a plugin fills, and the compiler's version.
const WIT: [(&str, &str); 3] = [
    ("agent.wit", include_str!("../../../wit/agent.wit")),
    ("train.wit", include_str!("../../../wit/train.wit")),
    ("types.wit", include_str!("../../../wit/types.wit")),
];
const TOOLCHAIN_FILE: &str = "rust-toolchain.toml";
const TOOLCHAIN: &str = include_str!("../../../rust-toolchain.toml");

/// The model, unless `--model` names another: the one OpenAI suggests for
/// everyday work, coding included.
/// <https://developers.openai.com/api/docs/models>
const MODEL: &str = "gpt-6.2-sol";

/// The key's secret, when the model needs one.
const SECRET: &str = "openai";

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft init\n",
    "  eft init --model llama3.2 --url http://localhost:11434/v1/chat/completions\n\n",
    exit_codes!()
))]
pub struct InitArgs {
    /// The model's name at the provider.
    #[arg(long, value_name = "NAME", default_value = MODEL)]
    model: String,
    /// The full chat-completions URL of an OpenAI-compatible server, which
    /// needs --model too. Without it, eft uses OpenAI's Responses API.
    /// `http` only to this machine, which needs no key.
    #[arg(long, value_name = "URL", value_parser = parse_url, requires = "model")]
    url: Option<Url>,
    /// Where conversations are logged [default: ~/.eft/store]. Secrets stay
    /// in ~/.eft/secrets.toml.
    #[arg(long, value_name = "DIR")]
    store: Option<PathBuf>,
}

/// A model server's URL, and whether it is on this machine over `http`.
#[derive(Clone)]
struct Url {
    url: String,
    local: bool,
}

fn parse_url(url: &str) -> Result<Url, String> {
    let host = gateway::host_key(url).map_err(|e| e.to_string())?;
    let host = host.trim_start_matches("host:");
    let ip = host.trim_start_matches('[').trim_end_matches(']');
    let here = host.eq_ignore_ascii_case("localhost")
        || ip
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let https = url
        .get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case("https:"));
    if !https && !here {
        return Err("use https, or http to this machine".into());
    }
    Ok(Url {
        url: url.to_string(),
        local: !https,
    })
}

pub fn run(args: InitArgs) -> ExitCode {
    match init(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(m) => {
            eprintln!("eft: {m}");
            ExitCode::FAILURE
        }
    }
}

fn init(args: &InitArgs) -> Result<(), String> {
    let plugins = PLUGINS.ok_or(
        "this eft was built without its plugins: run plugins/build.sh, then build eft again",
    )?;
    let source = eft::default_source().ok_or("HOME is not set")?;
    let dir = source.parent().unwrap();
    if fs::symlink_metadata(&source).is_ok() {
        return Err(format!(
            "{} exists already; nothing changed",
            source.display()
        ));
    }

    // The secrets will live in ~/.eft too, so only you may read it.
    let mut mkdir = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut mkdir, 0o700);
    match mkdir.create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(format!("{}: {e}", dir.display()));
        }
        _ => {}
    }
    let default = event_log::default_store().ok_or("HOME is not set")?;
    let store = args.store.as_ref().unwrap_or(&default);
    fs::create_dir_all(store).map_err(|e| format!("{}: {e}", store.display()))?;
    let made = fs::canonicalize(store).map_err(|e| format!("{}: {e}", store.display()))?;
    let elsewhere = (*store != default).then_some(made.as_path());

    // Made next to the source and renamed, so there is never half a source.
    let tmp = dir.join(format!(".source-{}", std::process::id()));
    let commit = make(&tmp, &manifest(args, elsewhere), plugins)
        .and_then(|commit| {
            fs::rename(&tmp, &source).map_err(|e| format!("{}: {e}", source.display()))?;
            Ok(commit)
        })
        .inspect_err(|_| {
            let _ = fs::remove_dir_all(&tmp);
        })?;

    eprintln!(
        "Made {}, the agent: eft.toml and {} plugins, at commit {}.",
        source.display(),
        plugins.len(),
        &commit[..commit.len().min(12)]
    );
    eprintln!("Made {}, where conversations are logged.", made.display());
    eprintln!("\nNext:");
    if !args.url.as_ref().is_some_and(|u| u.local) {
        eprintln!("  eft secret set {SECRET}    # your API key");
    }
    eprintln!("  eft run");
    Ok(())
}

/// Writes the source into `dir` and commits it. Returns the commit.
fn make(dir: &Path, manifest: &str, plugins: &[(&str, &[u8])]) -> Result<String, String> {
    let write = |path: PathBuf, bytes: &[u8]| {
        fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))
    };
    fs::create_dir_all(dir.join("plugins")).map_err(|e| format!("{}: {e}", dir.display()))?;
    write(dir.join("eft.toml"), manifest.as_bytes())?;
    for (name, bytes) in plugins {
        write(dir.join(format!("plugins/{name}.wasm")), bytes)?;
    }
    fs::create_dir_all(dir.join("wit")).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (name, text) in WIT {
        write(dir.join("wit").join(name), text.as_bytes())?;
    }
    write(dir.join(TOOLCHAIN_FILE), TOOLCHAIN.as_bytes())?;
    // No templates, hooks, signing or identity of yours: none is needed,
    // and any could make the commit fail.
    git(dir, &["init", "-q", "--template="])?;
    let config = [
        "-c",
        "user.name=eft",
        "-c",
        "user.email=eft@localhost",
        "-c",
        "commit.gpgSign=false",
        "-c",
        "core.hooksPath=/dev/null",
    ];
    let add = ["add", "-f", "eft.toml", "plugins", "wit", TOOLCHAIN_FILE];
    git(dir, &[&config[..], &add].concat())?;
    let commit = ["commit", "-q", "-m", "eft init"];
    git(dir, &[&config[..], &commit].concat())?;
    let out = git(dir, &["rev-parse", "HEAD"])?;
    Ok(out.trim().to_string())
}

/// Runs `git` in `dir`, without any `GIT_*` variable: in a git hook,
/// `GIT_DIR` names another repo.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    let out = git
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {}: {}", args.join(" "), err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `eft.toml`, with `store` if it is not the default.
fn manifest(args: &InitArgs, store: Option<&Path>) -> String {
    let quote = |s: &str| toml::Value::String(s.into()).to_string();
    let store = match store {
        Some(p) => format!(
            "{:<34} # where conversations are logged\n\n",
            format!("store = {}", quote(&p.to_string_lossy()))
        ),
        None => String::new(),
    };
    let (adapter, speaks, url) = match &args.url {
        Some(u) => (
            "model-http",
            "OpenAI-compatible chat completions",
            format!(
                "{:<34} # the chat-completions URL\n",
                format!("url = {}", quote(&u.url))
            ),
        ),
        None => ("model-responses", "OpenAI's Responses API", String::new()),
    };
    let key = match &args.url {
        Some(u) if u.local => String::new(),
        _ => format!(
            "key = {{ secret = \"{SECRET}\", header = \"authorization\", prefix = \"Bearer \" }}  \
             # sent as `authorization: Bearer <the secret {SECRET}>`\n"
        ),
    };
    format!(
        r#"# The agent, made by `eft init`. eft reads this file and the plugins from
# the last commit, so commit each change with git before eft uses it:
#   git commit -am "Say what changed"

{store}[plugins]                          # each name is plugins/<name>.wasm, or a crate at plugins/<name>/
messages = "context-basic"         # what the model sees: the chat, from the log
context = []                       # plugins that add text to the system prompt
policies = ["policy-base"]         # allows reads in the workspace, asks you about the rest
tools = ["tool-fs", "tool-shell"]  # read and write files, run commands
{models:<34} # {speaks}

[model]
{adapter:<34} # one of plugins.models
{name:<34} # the model's name at the provider
{url}max_tokens = 25000                 # the most one reply may use, reasoning included
context_tokens = 64000             # the most of the conversation sent with each request
# effort = "high"                  # how hard the model reasons, if not its default
# stream = false                   # wait for each reply whole, if the server can't stream
{key}
[budget]                           # what one turn may spend before it stops
model_calls = 50                   # requests to the model
tokens = 4500000                   # tokens in and out: each request counts all it sends again
wall_ms = 1800000                  # 30 minutes, waiting for your answers included
"#,
        models = format!("models = [\"{adapter}\"]"),
        adapter = format!("adapter = \"{adapter}\""),
        name = format!("name = {}", quote(&args.model)),
    )
}
