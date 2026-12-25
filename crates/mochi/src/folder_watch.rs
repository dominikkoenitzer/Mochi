//! Where a watch on a folder points while that folder is not there yet.
//!
//! The hotkey file lives in a folder the user may make long after the daemon
//! started. Until then the nearest folder above it that exists is watched, and
//! the watch steps down as the missing ones appear.

use std::path::{Path, PathBuf};

use anyhow::Result;

/// What can point a watch at a folder. The watcher of `notify` in the daemon.
pub trait Watches {
    /// Starts watching a folder, without the ones in it.
    fn watch(&mut self, folder: &Path) -> Result<()>;
    /// Stops watching it. One that is gone is not an error.
    fn unwatch(&mut self, folder: &Path);
}

/// A watch on its way to one folder.
pub struct Aim {
    folder: PathBuf,
    at: Option<PathBuf>,
}

impl Aim {
    /// Points nowhere until the first [`Aim::step`].
    pub fn new(folder: PathBuf) -> Self {
        Self { folder, at: None }
    }

    /// Whether the folder itself is being watched.
    pub fn has_arrived(&self) -> bool {
        self.at.as_ref() == Some(&self.folder)
    }

    /// Points the watch at the nearest folder that exists now.
    pub fn step(&mut self, watches: &mut impl Watches) -> Result<()> {
        // Again after every move: the next folder can have appeared between
        // the look and the watch, and nothing reports it then.
        loop {
            let nearest = self.folder.ancestors().find(|folder| folder.is_dir());
            if nearest == self.at.as_deref() {
                return Ok(());
            }
            if let Some(old) = self.at.take() {
                watches.unwatch(&old);
            }
            let Some(nearest) = nearest else {
                return Ok(());
            };
            watches.watch(nearest)?;
            self.at = Some(nearest.to_path_buf());
        }
    }
}

/// Whether `changed` is `folder` or one of the folders above it. Everything
/// else that changes in a folder on the way is nobody's business.
pub fn leads_to(folder: &Path, changed: &Path) -> bool {
    let mut way = folder.components();
    changed.components().next().is_some()
        && changed.components().all(|part| {
            way.next()
                .is_some_and(|step| step.as_os_str().eq_ignore_ascii_case(part.as_os_str()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        on: Vec<PathBuf>,
        /// Made as soon as something is watched, right after the look.
        appears: Option<PathBuf>,
    }

    impl Watches for Fake {
        fn watch(&mut self, folder: &Path) -> Result<()> {
            self.on.push(folder.to_path_buf());
            if let Some(folder) = self.appears.take() {
                std::fs::create_dir_all(folder).unwrap();
            }
            Ok(())
        }
        fn unwatch(&mut self, folder: &Path) {
            self.on.retain(|other| other != folder);
        }
    }

    fn empty_folder(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("mochi-aim-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn the_watch_steps_down_as_the_folders_appear() {
        let root = empty_folder("steps");
        let (config, folder) = (root.join(".config"), root.join(".config").join("mochi"));
        let (mut aim, mut fake) = (Aim::new(folder.clone()), Fake::default());

        aim.step(&mut fake).unwrap();
        assert_eq!(fake.on, std::slice::from_ref(&root));
        assert!(!aim.has_arrived());

        std::fs::create_dir(&config).unwrap();
        aim.step(&mut fake).unwrap();
        assert_eq!(fake.on, [config]);

        std::fs::create_dir(&folder).unwrap();
        aim.step(&mut fake).unwrap();
        assert_eq!(fake.on, [folder]);
        assert!(aim.has_arrived());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_made_between_the_look_and_the_watch_is_not_missed() {
        let root = empty_folder("race");
        let folder = root.join("mochi");
        let mut fake = Fake {
            appears: Some(folder.clone()),
            ..Fake::default()
        };
        let mut aim = Aim::new(folder.clone());
        aim.step(&mut fake).unwrap();
        assert_eq!(fake.on, [folder]);
        assert!(aim.has_arrived());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_the_way_to_the_folder_counts() {
        let folder = Path::new("/home/a/.config/mochi");
        for (changed, expected) in [
            ("/home/a/.config", true),
            ("/home/a/.CONFIG/mochi", true),
            ("/home/a/.configs", false),
            ("/home/a/notes.txt", false),
            ("/home/a/.config/mochi/hotkeys", false),
            ("", false),
        ] {
            assert_eq!(leads_to(folder, Path::new(changed)), expected, "{changed}");
        }
    }
}
