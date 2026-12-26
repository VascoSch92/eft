//! Points at which a test stops a child process, to die there or to wait.

/// Does nothing but in the child of a test that stops at the point `at`.
pub(crate) fn stop(_at: &str) {
    #[cfg(test)]
    if std::env::var("EFT_TEST_STOP").is_ok_and(|stop| stop == _at) {
        println!("stopped");
        let read = std::io::stdin().read_line(&mut String::new());
        if read.unwrap() == 0 {
            std::process::exit(DIED);
        }
    }
}

#[cfg(test)]
const DIED: i32 = 9;

#[cfg(test)]
pub(crate) use child::{Child, root};

#[cfg(test)]
mod child {
    use std::io::{BufRead, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::process::{self, Command, Stdio};

    /// The store of the test that this process is the child of, if it is one.
    pub(crate) fn root() -> Option<PathBuf> {
        std::env::var_os("EFT_TEST_ROOT").map(Into::into)
    }

    /// The same `test` in another process, stopped at a point.
    pub(crate) struct Child(process::Child);

    impl Child {
        pub(crate) fn stopped(test: &str, root: &Path, at: &str) -> Child {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env("EFT_TEST_ROOT", root)
                .env("EFT_TEST_STOP", at)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
            assert!(out.any(|line| line.unwrap().ends_with("stopped")));
            // What it says later must not find a closed pipe.
            std::thread::spawn(move || out.for_each(drop));
            Child(child)
        }

        /// As in a crash there.
        pub(crate) fn dies(mut self) {
            drop(self.0.stdin.take());
            assert_eq!(self.0.wait().unwrap().code(), Some(super::DIED));
        }

        pub(crate) fn goes_on(mut self) {
            self.0.stdin.take().unwrap().write_all(b"\n").unwrap();
            assert!(self.0.wait().unwrap().success());
        }
    }
}
