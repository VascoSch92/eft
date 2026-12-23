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
/// line. An empty one takes the name away. The file is read again first:
/// another eft may have changed it.
pub fn set(store: &Path, id: &str, name: &str) -> io::Result<Option<String>> {
    let mut all = read(store)?;
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = (!name.is_empty()).then_some(name);
    match &name {
        Some(name) => all.insert(id.into(), name.clone()),
        None => all.remove(id),
    };
    write_json(&store.join(FILE), &serde_json::to_string(&all)?)?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_kept_on_one_line_and_an_empty_one_takes_it_away() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path();
        let kept = set(store, "a", "  The date\n parser ").unwrap();
        assert_eq!(kept.as_deref(), Some("The date parser"));
        set(store, "b", "Photos").unwrap();
        assert_eq!(read(store).unwrap().len(), 2);
        assert_eq!(set(store, "a", " ").unwrap(), None);
        assert_eq!(read(store).unwrap().into_keys().collect::<Vec<_>>(), ["b"]);
        // A file that holds no names is not written over.
        std::fs::write(store.join(FILE), "no names").unwrap();
        assert!(set(store, "a", "x").is_err());
        let left = std::fs::read_to_string(store.join(FILE)).unwrap();
        assert_eq!(left, "no names");
    }
}
