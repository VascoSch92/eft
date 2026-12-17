//! `eft init`: create the source, `~/.eft/source/`, and the store.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Args;

use crate::exit_codes;

/// The default plugins, as (name, component), if `plugins/build.sh` had
/// built them when eft was built. See `build.rs`.
const PLUGINS: Option<&[(&str, &[u8])]> = include!(concat!(env!("OUT_DIR"), "/plugins.rs"));

/// The model, unless `--model` names another. eft sends tools over chat
/// completions, and from GPT-5.4 on OpenAI allows that only with reasoning
/// effort `none`. That is this model's default; newer ones default to more
/// or refuse `none`.
/// <https://developers.openai.com/api/docs/guides/migrate-to-responses>
/// <https://developers.openai.com/api/docs/models/gpt-5.4>
const MODEL: &str = "gpt-5.4";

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
    /// The model's name at the provider. It must take tool calls over chat
    /// completions, which OpenAI's newest models don't.
    #[arg(long, value_name = "NAME", default_value = MODEL)]
    model: String,
    /// The full chat-completions URL of an OpenAI-compatible server
    /// [default: OpenAI's]. `http` only to this machine, which needs no key.
    #[arg(long, value_name = "URL", value_parser = parse_url)]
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
    git(
        dir,
        &[&config[..], &["add", "-f", "eft.toml", "plugins"]].concat(),
    )?;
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
    let url = match &args.url {
        Some(u) => format!(
            "{:<34} # the chat-completions URL\n",
            format!("url = {}", quote(&u.url))
        ),
        None => String::new(),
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

{store}[plugins]                          # each name is the file plugins/<name>.wasm
messages = "context-basic"         # what the model sees: the chat, from the log
context = []                       # plugins that add text to the system prompt
policies = ["policy-base"]         # allows reads in the workspace, asks you about the rest
tools = ["tool-fs", "tool-shell"]  # read and write files, run commands
models = ["model-http"]            # OpenAI-compatible chat completions

[model]
adapter = "model-http"             # one of plugins.models
{name:<34} # the model's name at the provider
{url}max_tokens = 16000                 # the most one reply may use, reasoning included
context_tokens = 64000             # the most of the conversation sent with each request
{key}
[budget]                           # what one turn may spend before it stops
model_calls = 50                   # requests to the model
tokens = 4000000                   # tokens in and out: each request counts all it sends again
wall_ms = 1800000                  # 30 minutes, waiting for your answers included
"#,
        name = format!("name = {}", quote(&args.model)),
    )
}
