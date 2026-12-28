//! User-local project page/tab selection, never part of shared page files.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use canexus_project::{DockNode, WorkspaceDefinition};
use serde::{Deserialize, Serialize};

use crate::project_pages::WindowPlacement;

const MAX_BYTES: u64 = 512 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Navigation {
    active_page: String,
    tabs: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    windows: WindowPlacement,
}

#[derive(Serialize, Deserialize)]
struct Record {
    schema_version: u32,
    project: String,
    navigation: Navigation,
}

impl Navigation {
    pub(crate) fn from_workspace(model: &WorkspaceDefinition) -> Self {
        let tabs = model
            .pages()
            .iter()
            .map(|page| {
                let tabs = page
                    .nodes
                    .iter()
                    .filter_map(|node| {
                        if let DockNode::Tabs {
                            id,
                            widgets,
                            active,
                        } = node
                        {
                            widgets
                                .get(*active)
                                .map(|widget| (id.clone(), widget.clone()))
                        } else {
                            None
                        }
                    })
                    .collect();
                (page.id.clone(), tabs)
            })
            .collect();
        Self {
            active_page: model.active_page().into(),
            tabs,
            windows: WindowPlacement::default(),
        }
    }

    pub(crate) fn with_windows(mut self, windows: &WindowPlacement) -> Self {
        self.windows = windows.clone();
        self
    }

    pub(crate) fn windows(&self) -> &WindowPlacement {
        &self.windows
    }

    pub(crate) fn apply(&self, model: &WorkspaceDefinition) -> WorkspaceDefinition {
        let (mut active, mut pages) = model.clone().into_parts();
        if pages.iter().any(|page| page.id == self.active_page) {
            active.clone_from(&self.active_page);
        }
        for page in &mut pages {
            let Some(tabs) = self.tabs.get(&page.id) else {
                continue;
            };
            for node in &mut page.nodes {
                // A page file names its nodes itself, so only the widgets count.
                if let DockNode::Tabs {
                    widgets, active, ..
                } = node
                {
                    if let Some(index) = widgets
                        .iter()
                        .position(|widget| tabs.values().any(|selected| selected == widget))
                    {
                        *active = index;
                    }
                }
            }
        }
        model
            .replace_layout(active, pages)
            .unwrap_or_else(|_| model.clone())
    }
}

fn error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn location(dir: &Path, project: &Path) -> io::Result<(PathBuf, String)> {
    if !dir.is_absolute() || !project.is_absolute() {
        return Err(error("navigation paths must be absolute"));
    }
    let project_root = fs::canonicalize(
        project
            .parent()
            .ok_or_else(|| error("missing project parent"))?,
    )?;
    // Check existing ancestors before creating any directory. Do not follow
    // a local-state symlink into an ECU checkout.
    let mut existing = dir;
    while !existing.exists() {
        existing = existing
            .parent()
            .ok_or_else(|| error("invalid navigation directory"))?;
    }
    let metadata = fs::symlink_metadata(existing)?;
    if linked(&metadata) || !metadata.is_dir() {
        return Err(error("navigation directory must not be linked"));
    }
    let canonical = fs::canonicalize(existing)?;
    if canonical.starts_with(&project_root) {
        return Err(error("navigation state must be outside the project"));
    }
    let key = project
        .to_str()
        .ok_or_else(|| error("non-UTF-8 project path"))?
        .to_owned();
    let mut hash = 0xcbf29ce484222325u64;
    for byte in key.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Ok((dir.join(format!("{hash:016x}.json")), key))
}

pub(crate) fn load(dir: &Path, project: &Path) -> io::Result<Option<Navigation>> {
    let (path, key) = location(dir, project)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if linked(&metadata) || !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(error("invalid navigation state file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(error("navigation state exceeds byte limit"));
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if record.schema_version != 1 || record.project != key {
        return Err(error(
            "navigation state belongs to another project or schema",
        ));
    }
    Ok(Some(record.navigation))
}

pub(crate) fn save(dir: &Path, project: &Path, navigation: &Navigation) -> io::Result<()> {
    let (path, key) = location(dir, project)?;
    // Refuse to overwrite foreign, corrupt or incompatible local state.
    load(dir, project)?;
    let bytes = serde_json::to_vec(&Record {
        schema_version: 1,
        project: key,
        navigation: navigation.clone(),
    })
    .map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(error("navigation state exceeds byte limit"));
    }
    fs::create_dir_all(dir)?;
    location(dir, project)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_project::WorkspacePage;

    fn page(id: &str) -> WorkspacePage {
        WorkspacePage {
            id: id.into(),
            name: id.into(),
            floating: false,
            root: None,
            widgets: vec![],
            nodes: vec![],
            floating_groups: vec![],
            minimized: Vec::new(),
            anchors: Vec::new(),
        }
    }

    #[test]
    fn selected_tab_is_found_when_the_saved_page_names_its_nodes_otherwise() {
        let model = |node: &str, active: usize| {
            let mut page = page("one");
            page.root = Some(node.into());
            page.widgets = ["left", "right"]
                .map(|id| canexus_project::WidgetInstance {
                    id: id.into(),
                    kind: "builtin.trace".into(),
                    title: id.into(),
                    configuration_version: 1,
                    configuration: String::new(),
                })
                .into();
            page.nodes = vec![DockNode::Tabs {
                id: node.into(),
                widgets: vec!["left".into(), "right".into()],
                active,
            }];
            WorkspaceDefinition::new("one".into(), vec![page]).unwrap()
        };
        let navigation = Navigation::from_workspace(&model("node-0", 1));
        assert_eq!(
            navigation.apply(&model("tabs-left", 0)),
            model("tabs-left", 1)
        );
    }

    #[test]
    fn navigation_is_local_and_isolated_between_project_copies() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        let local = root.path().join("local");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let pa = a.join("canexus.toml");
        let pb = b.join("canexus.toml");
        fs::write(&pa, "project A").unwrap();
        fs::write(&pb, "project B").unwrap();
        let model = WorkspaceDefinition::new("one".into(), vec![page("one"), page("two")]).unwrap();
        let selected = WorkspaceDefinition::new("two".into(), model.pages().to_vec()).unwrap();
        let navigation = Navigation::from_workspace(&selected);
        save(&local, &pa, &navigation).unwrap();
        assert_eq!(
            load(&local, &pa)
                .unwrap()
                .unwrap()
                .apply(&model)
                .active_page(),
            "two"
        );
        assert!(load(&local, &pb).unwrap().is_none());
        assert_eq!(fs::read_dir(&a).unwrap().count(), 1);
        assert!(save(&a.join("local"), &pa, &navigation).is_err());
    }
}
