//! The skills that the agent is told of, outside a conversation.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_loop::{MATCHING_FILE_BYTES, MATCHING_FILES};
use gateway::{Gateway, Secrets, UnconfinedBackend};
use versions::{SKILLS, Versions};

use crate::harness::loader;
use crate::{Error, shipped};

// One reader for the plugin and for eft: the plugin is another workspace.
#[path = "../../../plugins/context-skills/src/skill.rs"]
mod skill;

/// A skill, and what it is for or why the agent is not told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub about: Result<String, String>,
    /// Its file, as the plugin names it: in the workspace, or with `~/` in
    /// your home folder.
    pub path: String,
    /// What the file says after its name and its description, or all of it if
    /// it has none. Empty if it can't be read.
    pub text: String,
    /// How many bytes of the file come after `text`.
    pub left_out: u64,
}

/// The most of one file that is in [`Skill::text`].
const TEXT_BYTES: u64 = 64 << 10;

/// `text` without what is between the first two `---`.
fn after_front_matter(text: &str) -> &str {
    let mut ends = text.split_inclusive('\n').scan(0, |end, line| {
        *end += line.len();
        Some((line.trim_end() == "---", *end))
    });
    let end = ends.by_ref().skip(1).find(|(rule, _)| *rule);
    end.map_or(text, |(_, end)| &text[end..])
}

/// The skills of a conversation in `workspace` with the agent at `source`,
/// also if it is not told of them now. They are where its own plugin says,
/// which is built if it never was. Of two with the same name, the first counts.
pub fn skills(
    source: &Path,
    workspace: &Path,
    secrets: Arc<dyn Secrets>,
) -> Result<Vec<Skill>, Error> {
    let versions = Versions::open(source)?;
    let head = versions.head()?;
    versions.has(&head, SKILLS)?;
    let (host, kept) = loader(source, &versions)?;
    let (_, component) = versions.plugin(&head, SKILLS, &kept, &shipped::built())?;
    let plugin = host.projection(&component);
    let plugin = plugin.map_err(|e| Error::Plugin(SKILLS.into(), e))?;

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let gateway = Gateway::new(Box::new(UnconfinedBackend), Box::new(secrets))?;
    let gateway = gateway.with_home(home.as_deref());
    let real = fs::canonicalize(workspace);
    let workspace = real.unwrap_or_else(|_| workspace.into());
    let mut found: Vec<Skill> = Vec::new();
    for pattern in plugin.files() {
        let (workspace, most) = (workspace.to_string_lossy(), MATCHING_FILES);
        let matching = gateway.matching_files(&workspace, pattern, TEXT_BYTES, most);
        let files = match matching {
            Ok(matching) => matching.files,
            Err(e) => {
                found.push(Skill {
                    name: pattern.clone(),
                    about: Err(e.to_string()),
                    path: pattern.clone(),
                    text: String::new(),
                    left_out: 0,
                });
                continue;
            }
        };
        for file in files {
            let folder = Path::new(&file.path).parent().and_then(Path::file_name);
            let folder = folder.unwrap_or_default().to_string_lossy().into_owned();
            let skill = match file.read {
                Ok(start) => {
                    // As much of it as the plugin sees.
                    let seen = start.data.len().min(MATCHING_FILE_BYTES as usize);
                    let head = String::from_utf8_lossy(&start.data[..seen]);
                    let all = String::from_utf8_lossy(&start.data);
                    let (name, about, text) = match skill::skill(&folder, &head) {
                        Ok((name, about)) => (name, Ok(about), after_front_matter(&all)),
                        Err(why) => (folder, Err(why.to_string()), &*all),
                    };
                    Skill {
                        name,
                        about,
                        path: file.path,
                        text: text.into(),
                        left_out: start.left_out,
                    }
                }
                Err(e) => Skill {
                    name: folder,
                    about: Err(e.to_string()),
                    path: file.path,
                    text: String::new(),
                    left_out: 0,
                },
            };
            let same = |s: &Skill| s.about.is_ok() && s.name == skill.name;
            if skill.about.is_err() || !found.iter().any(same) {
                found.push(skill);
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::after_front_matter;

    #[test]
    fn the_text_of_a_skill_is_what_comes_after_its_front_matter() {
        for (all, text) in [
            ("---\nname: a\n---\nDo it.\n", "Do it.\n"),
            ("---\r\nname: a\r\n---\r\nDo it.", "Do it."),
            ("---\nname: a\n---\nOne\n---\nTwo", "One\n---\nTwo"),
            ("---\nname: a\n---", ""),
        ] {
            assert_eq!(after_front_matter(all), text, "{all:?}");
        }
    }
}
