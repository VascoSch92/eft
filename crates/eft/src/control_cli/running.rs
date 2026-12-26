//! The chats that `eft` alone started. Each is an `eft run` of its own, which
//! has the screen until you leave it. In the middle of a turn it goes on
//! without, and has the screen again when you open it.
//!
//! The two talk over a socket. The chat writes its conversation's id when it
//! gives the screen up, and `eft` a byte to give it back, which the chat
//! answers with an empty line. When `eft` ends, however it does, the socket
//! closes, and a chat without the screen stops its turn and ends.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

use super::{Chat, Control, Over};
use crate::run_cli::LEAVE_ALL;

/// How you left a chat.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ended {
    Back,
    /// With `/exit`, which leaves all of it.
    Exit,
}

/// A chat that runs.
pub(super) struct Running {
    /// Its conversation, once it gave the screen up.
    id: String,
    child: Child,
    socket: BufReader<UnixStream>,
}

impl Running {
    /// Runs `eft run` in this terminal.
    fn start(chat: &Chat) -> Result<Running, String> {
        let said = |e: std::io::Error| format!("eft run: {e}");
        let eft = std::env::current_exe().map_err(|e| e.to_string())?;
        let (ours, its) = UnixStream::pair().map_err(said)?;
        let fd = its.as_raw_fd();
        let mut run = Command::new(eft);
        run.args(["run", "--within", &fd.to_string()]);
        match chat {
            Chat::New { folder, message } => {
                run.arg("--workspace").arg(folder).arg("--").arg(message)
            }
            Chat::Resume(id) => run.arg("--resume").arg(id),
        };
        // SAFETY: fcntl is async-signal-safe. `its` is open until the child
        // is there, which is the only one to keep it.
        unsafe {
            run.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let child = run.stderr(Stdio::piped()).spawn().map_err(said)?;
        Ok(Running {
            id: String::new(),
            child,
            socket: BufReader::new(ours),
        })
    }

    /// The next line it writes, or `None` once it ended.
    fn line(&mut self) -> Option<String> {
        let mut line = String::new();
        let read = self.socket.read_line(&mut line);
        read.is_ok_and(|n| n > 0).then(|| line.trim().into())
    }

    /// Gives it the screen again. Returns whether it took it: its turn may
    /// just have ended, and it with that.
    fn show(&mut self) -> bool {
        self.socket.get_mut().write_all(b"\n").is_ok() && self.line().is_some()
    }

    /// Waits for its end. Fails with what it said if it could not run.
    fn end(&mut self) -> Result<Ended, String> {
        let ended = self.child.wait().map_err(|e| format!("eft run: {e}"))?;
        match ended.code() {
            Some(0) => return Ok(Ended::Back),
            Some(code) if code == i32::from(LEAVE_ALL) => return Ok(Ended::Exit),
            _ => {}
        }
        // What is there now: a command it left running may hold the other end.
        let mut said = Vec::new();
        if let Some(mut err) = self.child.stderr.take() {
            // SAFETY: fcntl sets the flags of a pipe this process owns.
            unsafe { libc::fcntl(err.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
            let _ = err.read_to_end(&mut said);
        }
        let said = String::from_utf8_lossy(&said);
        // Without a word it was a Ctrl-C.
        match said.lines().find_map(|line| line.strip_prefix("eft: ")) {
            Some(why) => Err(why.into()),
            None => Ok(Ended::Back),
        }
    }
}

impl Control {
    /// Whether the chat of the conversation `id` goes on without the screen.
    pub(super) fn runs(&self, id: &str) -> bool {
        self.running.iter().any(|r| r.id == id)
    }

    /// Runs `chat` in this terminal until you leave it, or gives it the
    /// screen again if it runs. Fails with what it said if it could not run.
    pub(super) fn talk_in(&mut self, chat: &Chat) -> Result<Ended, String> {
        let is = |r: &Running| matches!(chat, Chat::Resume(id) if *id == r.id);
        let there = self.running.iter().position(is);
        let mut running = match there.map(|k| self.running.swap_remove(k)) {
            Some(mut running) => match running.show() {
                true => running,
                false => {
                    // How it ended is in its log. Now it can be resumed.
                    let _ = running.end();
                    Running::start(chat)?
                }
            },
            None => Running::start(chat)?,
        };
        match running.line() {
            Some(id) => {
                running.id = id;
                self.running.push(running);
                Ok(Ended::Back)
            }
            None => running.end(),
        }
    }

    /// Forgets the chats whose turn is over: they ended with it. Says why
    /// one failed.
    pub(super) fn reap(&mut self) {
        let mut failed = None;
        self.running.retain_mut(|r| {
            let ended = !matches!(r.child.try_wait(), Ok(None));
            if ended && let Err(why) = r.end() {
                failed = Some(why);
            }
            !ended
        });
        if failed.is_some() {
            self.failed = failed;
        }
        if self.running.is_empty() && matches!(self.over, Some(Over::Leave)) {
            // Nothing is left to ask about.
            self.over = None;
        }
    }

    /// Whether to leave now. While chats run it asks first: leaving stops
    /// them.
    pub(super) fn leaves(&mut self) -> bool {
        self.reap();
        if self.running.is_empty() || matches!(self.over, Some(Over::Leave)) {
            return true;
        }
        self.over = Some(Over::Leave);
        false
    }
}
