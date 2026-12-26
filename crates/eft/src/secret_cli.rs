//! `eft secret`: set, list and delete the secrets in `~/.eft/secrets.toml`.

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::mem::MaybeUninit;
use std::path::Path;
use std::process::ExitCode;
use std::sync::OnceLock;

use clap::{Args, Subcommand};
use harness::FileSecrets;

use crate::exit_codes;

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft secret set openai\n",
    "  eft secret set openai < key.txt\n",
    "  eft secret list\n",
    "  eft secret rm openai\n\n",
    exit_codes!()
))]
pub struct SecretArgs {
    #[command(subcommand)]
    command: SecretCommand,
}

#[derive(Subcommand)]
enum SecretCommand {
    /// Set a secret. Its value is read at a hidden prompt on a terminal, or
    /// from stdin otherwise, without one trailing newline. Never from a
    /// flag, so it stays out of shell history and process lists.
    Set {
        /// The secret's name: letters, digits, `-`, `_` and `.`.
        name: String,
    },
    /// Print the secrets' names, one per line. Never their values.
    List,
    /// Delete a secret.
    Rm {
        /// The secret's name.
        name: String,
    },
}

pub fn run(args: SecretArgs) -> ExitCode {
    let Some(path) = harness::default_secrets() else {
        eprintln!("eft: HOME is not set");
        return ExitCode::FAILURE;
    };
    let result = match args.command {
        SecretCommand::Set { name } => set(&path, &name),
        SecretCommand::List => list(&path),
        SecretCommand::Rm { name } => match FileSecrets::remove(&path, &name) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("no secret `{name}`")),
            Err(e) => Err(e.to_string()),
        },
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(m) => {
            eprintln!("eft: {m}");
            ExitCode::FAILURE
        }
    }
}

/// Sets the secret `name` to what is typed at a hidden prompt, or to stdin.
pub fn set(path: &Path, name: &str) -> Result<(), String> {
    let stdin = io::stdin();
    let mut value = String::new();
    let read = if stdin.is_terminal() {
        hidden(|| {
            eprint!("Value of `{name}`: ");
            stdin.lock().read_line(&mut value)
        })
    } else {
        stdin.lock().read_to_string(&mut value)
    };
    read.map_err(|e| format!("reading the value: {e}"))?;
    let value = value.strip_suffix('\n').unwrap_or(&value);
    FileSecrets::set(path, name, value).map_err(|e| e.to_string())
}

/// A closed stdout, as by `| head`, ends it quietly.
fn list(path: &Path) -> Result<(), String> {
    let secrets = FileSecrets::open(path).map_err(|e| e.to_string())?;
    let mut out = io::stdout().lock();
    let written = secrets
        .names()
        .try_for_each(|name| writeln!(out, "{name}"))
        .and_then(|()| out.flush());
    match written {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// The terminal's settings before `hidden` turned echo off.
static SAVED: OnceLock<libc::termios> = OnceLock::new();

/// Runs `read` with the terminal on stdin not echoing what is typed, but
/// the newline. A Ctrl-C turns echo back on before it ends eft.
fn hidden(read: impl FnOnce() -> io::Result<usize>) -> io::Result<usize> {
    let fd = libc::STDIN_FILENO;
    let mut term = MaybeUninit::uninit();
    // SAFETY: tcgetattr fills `term` when it returns 0.
    if unsafe { libc::tcgetattr(fd, term.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: filled just above.
    let saved: libc::termios = unsafe { term.assume_init() };
    let saved = *SAVED.get_or_init(|| saved);
    let mut quiet = saved;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ECHONL;

    // SAFETY: a zeroed sigaction is valid: no flags, an empty mask.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = restore as extern "C" fn(libc::c_int) as libc::sighandler_t;
    let mut old = MaybeUninit::uninit();
    // SAFETY: valid pointers; `restore` only calls async-signal-safe
    // functions. Installed before echo goes off, so no Ctrl-C finds it off
    // with nothing to turn it back on.
    unsafe {
        libc::sigaction(libc::SIGINT, &action, old.as_mut_ptr());
        libc::tcsetattr(fd, libc::TCSAFLUSH, &quiet);
    }
    let read = read();
    // SAFETY: `saved` came from tcgetattr, and `old` from sigaction.
    unsafe {
        libc::tcsetattr(fd, libc::TCSANOW, &saved);
        libc::sigaction(libc::SIGINT, old.as_ptr(), std::ptr::null_mut());
    }
    read
}

/// On a signal at the prompt: turns echo back on, then dies of the signal.
extern "C" fn restore(signal: libc::c_int) {
    if let Some(saved) = SAVED.get() {
        // SAFETY: tcsetattr, signal and raise are async-signal-safe.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, saved);
        }
    }
    // SAFETY: as above.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}
