//! Native file notifications for live configuration reload.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

pub(crate) struct ConfigWatch {
    watcher: RecommendedWatcher,
    directories: HashSet<PathBuf>,
    targets: Arc<Mutex<Vec<PathBuf>>>,
}

impl ConfigWatch {
    pub(crate) fn new(mut changed: impl FnMut() + Send + 'static) -> notify::Result<Self> {
        let targets = Arc::new(Mutex::new(Vec::new()));
        let watched = Arc::clone(&targets);
        let watcher =
            notify::recommended_watcher(move |event: notify::Result<Event>| match event {
                Ok(event) if affects_config(&event, &watched.lock().unwrap()) => changed(),
                Ok(_) => {}
                Err(error) => eprintln!("mina: config watcher: {error}"),
            })?;
        Ok(Self {
            watcher,
            directories: HashSet::new(),
            targets,
        })
    }

    pub(crate) fn update<'a>(&mut self, sources: impl Iterator<Item = &'a Path>) {
        // Watch directories rather than files to catch atomic replacement.
        // A missing path uses its nearest existing ancestor until it appears.
        let mut targets = Vec::new();
        let mut directories = HashSet::new();
        for source in sources {
            // Follow edits made through a symlink's target as well as updates
            // that replace the link itself.
            let resolved = source.canonicalize().ok();
            for source in std::iter::once(source).chain(resolved.as_deref()) {
                let Some((ancestor, directory)) = source
                    .ancestors()
                    .skip(1)
                    .filter_map(|parent| parent.canonicalize().ok().map(|dir| (parent, dir)))
                    .find(|(_, dir)| dir.is_dir())
                else {
                    continue;
                };
                let suffix = source
                    .strip_prefix(ancestor)
                    .expect("source is below ancestor");
                let target = directory.join(suffix);
                if !targets.contains(&target) {
                    targets.push(target);
                }
                directories.insert(directory);
            }
        }
        *self.targets.lock().unwrap() = targets;

        directories.retain(|directory| {
            if self.directories.contains(directory) {
                return true;
            }
            match self.watcher.watch(directory, RecursiveMode::NonRecursive) {
                Ok(()) => true,
                Err(error) => {
                    eprintln!("mina: cannot watch {}: {error}", directory.display());
                    false
                }
            }
        });
        for directory in self.directories.difference(&directories) {
            let _ = self.watcher.unwatch(directory);
        }
        self.directories = directories;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, ModifyKind, RenameMode};

    #[test]
    fn detects_atomic_replacement_and_missing_parent_creation() {
        let target = PathBuf::from("config-dir")
            .join("themes")
            .join("active-theme");
        let targets = [target.clone()];
        let temporary = target.with_file_name("temp-file");
        let rename = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(temporary.clone())
            .add_path(target.clone());
        assert!(affects_config(&rename, &targets));
        let create = Event::new(EventKind::Create(CreateKind::Folder))
            .add_path(target.parent().unwrap().to_owned());
        assert!(affects_config(&create, &targets));
        let access = Event::new(EventKind::Access(AccessKind::Read)).add_path(target);
        assert!(!affects_config(&access, &targets));
        let unrelated = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(temporary);
        assert!(!affects_config(&unrelated, &targets));
    }
}

fn affects_config(event: &Event, targets: &[PathBuf]) -> bool {
    event.need_rescan()
        || (!matches!(event.kind, EventKind::Access(_))
            && event.paths.iter().any(|changed| {
                targets.iter().any(|target| {
                    target.ancestors().any(|part| {
                        if cfg!(windows) {
                            part.as_os_str().eq_ignore_ascii_case(changed.as_os_str())
                        } else {
                            part == changed
                        }
                    })
                })
            }))
}
