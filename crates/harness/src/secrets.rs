//! Secrets in a file only you can read.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use gateway::{Secret, Secrets};

use crate::Error;

/// `~/.eft/secrets.toml`, or `None` if `HOME` is not set.
pub fn default_secrets() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".eft").join("secrets.toml"))
}

/// The secrets in one TOML file, one `name = "value"` per secret. One with
/// a description is a table: `[name]`, with its `value` and its `about`.
///
/// Like `ssh` with a private key, eft reads the file only if you own it
/// and its directory, and nobody else may read, write or enter either. A
/// symlink is refused. A missing file holds no secrets. A change is
/// written to a new file, created with mode `0600`, and renamed into
/// place, with the directory locked, so a crash never leaves the file half
/// written and two changes at once both land. No error names a value.
pub struct FileSecrets(BTreeMap<String, (Secret, String)>);

/// A secret in the file.
struct Kept {
    value: String,
    /// What it is for, in your words. Empty if you did not say.
    about: String,
}

impl FileSecrets {
    /// Reads the secrets in `path`, checked as above.
    pub fn open(path: &Path) -> Result<FileSecrets, Error> {
        let values = read(path)?;
        Ok(FileSecrets(
            values
                .into_iter()
                .map(|(name, kept)| (name, (Secret::new(kept.value), kept.about)))
                .collect(),
        ))
    }

    /// The secrets' names, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// What the secret `name` is for, as you described it, or nothing.
    pub fn about(&self, name: &str) -> &str {
        self.0.get(name).map_or("", |(_, about)| about)
    }

    /// Whether a secret may have this name: it has the characters of a
    /// `secret:<name>` claim key.
    pub fn is_name(name: &str) -> bool {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    }

    /// Sets the secret `name` in `path` to `value`, and leaves its
    /// description as it is. Creates the directory, with mode `0700`, if it
    /// is missing.
    pub fn set(path: &Path, name: &str, value: &str) -> Result<(), Error> {
        if !FileSecrets::is_name(name) {
            return Err(Error::Secrets(format!(
                "`{name}` is not a secret name: use letters, digits, `-`, `_` and `.`"
            )));
        }
        if value.is_empty() {
            return Err(Error::Secrets("the value is empty".into()));
        }
        match DirBuilder::new().mode(0o700).create(dir(path)) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(io(dir(path), e)),
            _ => {}
        }
        update(path, |secrets| {
            let about = secrets.remove(name).map_or(String::new(), |k| k.about);
            let value = value.into();
            secrets.insert(name.into(), Kept { value, about });
            true
        })?;
        Ok(())
    }

    /// Describes the secret `name` in `path` as `about`, or no more if that
    /// is empty. Returns whether there is one.
    pub fn describe(path: &Path, name: &str, about: &str) -> Result<bool, Error> {
        if !dir(path).exists() {
            return Ok(false);
        }
        update(path, |secrets| match secrets.get_mut(name) {
            Some(kept) => {
                kept.about = about.into();
                true
            }
            None => false,
        })
    }

    /// Deletes the secret `name` from `path`. Returns whether there was one.
    pub fn remove(path: &Path, name: &str) -> Result<bool, Error> {
        // No directory, no secrets.
        if !dir(path).exists() {
            return Ok(false);
        }
        update(path, |secrets| secrets.remove(name).is_some())
    }
}

impl Secrets for FileSecrets {
    fn resolve(&self, name: &str) -> Option<Secret> {
        self.0.get(name).map(|(s, _)| Secret::new(s.expose()))
    }

    fn any_in(&self, data: &[u8]) -> bool {
        self.0.values().any(|(s, _)| s.is_in(data))
    }

    fn name_in(&self, data: &[u8]) -> Option<String> {
        let first = self.0.iter().find(|(_, (s, _))| s.is_in(data));
        first.map(|(name, _)| name.clone())
    }
}

fn dir(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

fn io(path: &Path, e: std::io::Error) -> Error {
    Error::Secrets(format!("{}: {e}", path.display()))
}

/// The secrets in `path`, read from the same open file whose owner and
/// mode were checked.
fn read(path: &Path) -> Result<BTreeMap<String, Kept>, Error> {
    // No symlink; and a FIFO put there must not block the open.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            let why = format!("{} is a symlink; eft reads only a file", path.display());
            return Err(Error::Secrets(why));
        }
        Err(e) => return Err(io(path, e)),
    };
    let meta = fs::metadata(dir(path)).map_err(|e| io(dir(path), e))?;
    check(dir(path), &meta, "700")?;
    let meta = file.metadata().map_err(|e| io(path, e))?;
    if !meta.is_file() {
        return Err(Error::Secrets(format!("{} is not a file", path.display())));
    }
    check(path, &meta, "600")?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| io(path, e))?;
    parse(path, &text)
}

/// Refuses `path` unless you own it and nobody else may read, write or
/// enter it. The error gives the `chmod` that fixes it.
fn check(path: &Path, meta: &Metadata, chmod: &str) -> Result<(), Error> {
    // SAFETY: geteuid takes nothing and always succeeds.
    let me = unsafe { libc::geteuid() };
    if meta.uid() != me {
        return Err(Error::Secrets(format!(
            "{} is owned by user {}, not by you",
            path.display(),
            meta.uid()
        )));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(Error::Secrets(format!(
            "{p} has mode {mode:04o}, open to others; fix it with `chmod {chmod} {p}`",
            p = path.display()
        )));
    }
    Ok(())
}

/// The secrets in `text`. The TOML parser's own message
/// may quote a line, and so a value: an error names only the line.
fn parse(path: &Path, text: &str) -> Result<BTreeMap<String, Kept>, Error> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        let line = e
            .span()
            .map_or(1, |s| text[..s.start].matches('\n').count() + 1);
        Error::Secrets(format!(
            "{}, line {line}: not `name = \"value\"`",
            path.display()
        ))
    })?;
    table
        .into_iter()
        .map(|(name, value)| match kept(value) {
            Some(kept) if FileSecrets::is_name(&name) => Ok((name, kept)),
            Some(_) => Err(Error::Secrets(format!(
                "{}: `{name}` is not a secret name: use letters, digits, `-`, `_` and `.`",
                path.display()
            ))),
            None => Err(Error::Secrets(format!(
                "{}: `{name}` is not a string, nor a table with only a value and an about",
                path.display()
            ))),
        })
        .collect()
}

/// A secret as the file has it: its value, or a table with that and what
/// it is for.
fn kept(value: toml::Value) -> Option<Kept> {
    use toml::Value::{String as Text, Table};
    match value {
        Text(value) => Some(Kept {
            value,
            about: String::new(),
        }),
        Table(mut table) => match (table.remove("value"), table.remove("about")) {
            (Some(Text(value)), Some(Text(about))) if table.is_empty() => {
                Some(Kept { value, about })
            }
            _ => None,
        },
        _ => None,
    }
}

/// What the file has for a secret: [`kept`] reads it.
fn written(kept: &Kept) -> toml::Value {
    let value = kept.value.as_str().into();
    if kept.about.is_empty() {
        return value;
    }
    let about = kept.about.as_str().into();
    toml::Table::from_iter([("value".into(), value), ("about".into(), about)]).into()
}

/// Changes the secrets in `path` with `change`, with the directory
/// locked, and writes them back if it says it changed them. Returns what
/// it said.
fn update(
    path: &Path,
    change: impl FnOnce(&mut BTreeMap<String, Kept>) -> bool,
) -> Result<bool, Error> {
    let dir = dir(path);
    let lock = File::open(dir).map_err(|e| io(dir, e))?;
    lock.lock().map_err(|e| io(dir, e))?;
    // Checked even when there is no file yet, which `read` doesn't.
    check(dir, &lock.metadata().map_err(|e| io(dir, e))?, "700")?;
    let mut secrets = read(path)?;
    if !change(&mut secrets) {
        return Ok(false);
    }
    let secrets = secrets
        .iter()
        .map(|(name, kept)| (name.clone(), written(kept)));
    let text = toml::to_string(&toml::Table::from_iter(secrets))
        .map_err(|_| Error::Secrets(format!("{}: can't write the secrets", path.display())))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    // Left by a crash: nobody else writes here while the lock is held.
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(io(&tmp, e)),
        _ => {}
    }
    let wrote = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = wrote {
        let _ = fs::remove_file(&tmp);
        return Err(io(path, e));
    }
    lock.sync_all().map_err(|e| io(dir, e))?;
    Ok(true)
}
