//! The names you gave conversations, in a file of the store. Not in their
//! logs: a name says nothing of what happened, and one can be given while
//! another eft writes to the log.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use crate::recent::{read_json, write_json};

const FILE: &str = "names.json";

/// The name of each conversation that has one, by its id.
pub type Names = BTreeMap<String, String>;

pub fn read(store: &Path) -> io::Result<Names> {
    Ok(serde_json::from_slice(&read_json(
        &store.join(FILE),
        "{}",
    )?)?)
}

/// Names the conversation `id`, and returns the name as it is kept: on one
/// line. The file is read again first: another eft may have changed it.
pub fn set(store: &Path, id: &str, name: &str) -> io::Result<String> {
    let mut all = read(store)?;
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    all.insert(id.into(), name.clone());
    write_json(&store.join(FILE), &serde_json::to_string(&all)?)?;
    Ok(name)
}

/// Takes the name of the conversation `id` away, if it has one.
pub fn forget(store: &Path, id: &str) -> io::Result<()> {
    let mut all = read(store)?;
    if all.remove(id).is_some() {
        write_json(&store.join(FILE), &serde_json::to_string(&all)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_kept_on_one_line_and_beside_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path();
        let kept = set(store, "a", "  The date\n parser ").unwrap();
        assert_eq!(kept, "The date parser");
        set(store, "b", "Photos").unwrap();
        set(store, "a", "Dates").unwrap();
        let all: Vec<String> = read(store).unwrap().into_values().collect();
        assert_eq!(all, ["Dates", "Photos"]);
        forget(store, "a").unwrap();
        forget(store, "a").unwrap();
        let left: Vec<String> = read(store).unwrap().into_keys().collect();
        assert_eq!(left, ["b"]);
        // A file that holds no names is not written over.
        std::fs::write(store.join(FILE), "no names").unwrap();
        assert!(set(store, "a", "x").is_err());
        let left = std::fs::read_to_string(store.join(FILE)).unwrap();
        assert_eq!(left, "no names");
    }
}
