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
        let (limit, most) = (MATCHING_FILE_BYTES, MATCHING_FILES);
        let matching = gateway.matching_files(&workspace.to_string_lossy(), pattern, limit, most);
        let files = match matching {
            Ok(matching) => matching.files,
            Err(e) => {
                let (name, about) = (pattern.clone(), Err(e.to_string()));
                found.push(Skill { name, about });
                continue;
            }
        };
        for file in files {
            let folder = Path::new(&file.path).parent().and_then(Path::file_name);
            let folder = folder.unwrap_or_default().to_string_lossy().into_owned();
            let read = file.read.map_err(|e| e.to_string()).and_then(|start| {
                let text = String::from_utf8_lossy(&start.data);
                skill::skill(&folder, &text).map_err(str::to_string)
            });
            let (name, about) = match read {
                Ok((name, about)) => (name, Ok(about)),
                Err(why) => (folder, Err(why)),
            };
            let same = |s: &Skill| s.about.is_ok() && s.name == name;
            if about.is_err() || !found.iter().any(same) {
                found.push(Skill { name, about });
            }
        }
    }
    Ok(found)
}
