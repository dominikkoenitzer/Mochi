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
///
/// A watch tells what happens inside a folder and nothing about the folder
/// itself: one that is deleted ends its watch without a word. So the folder
/// above is watched as well.
pub struct Aim {
    folder: PathBuf,
    at: Option<PathBuf>,
    above: Option<PathBuf>,
}

impl Aim {
    /// Points nowhere until the first [`Aim::step`].
    pub fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            at: None,
            above: None,
        }
    }

    /// Whether the folder itself is being watched.
    pub fn has_arrived(&self) -> bool {
        self.at.as_ref() == Some(&self.folder)
    }

    /// Whether anything is being watched.
    pub fn is_somewhere(&self) -> bool {
        self.at.is_some()
    }

    /// Points the watch at the nearest folder that exists now, also when it is
    /// the one from before: it can have been deleted and made again. One that
    /// cannot be watched leaves the old watch as it was.
    pub fn step(&mut self, watches: &mut impl Watches) -> Result<()> {
        // Again after every move: the next folder can have appeared between
        // the look and the watch, and nothing reports it then.
        loop {
            let Some(nearest) = self.nearest() else {
                return Ok(());
            };
            if self.at.as_ref() == Some(&nearest) || self.above.as_ref() == Some(&nearest) {
                watches.unwatch(&nearest);
            }
            if let Err(e) = watches.watch(&nearest) {
                // Deleted since the look. The folder above it is next, or
                // nothing would be watched from here on.
                if self.nearest().as_ref() != Some(&nearest) {
                    continue;
                }
                return Err(e);
            }
            let above = nearest.parent().map(Path::to_path_buf);
            if let Some(above) = &above
                && self.above.as_ref() != Some(above)
                && self.at.as_ref() != Some(above)
                && let Err(e) = watches.watch(above)
            {
                tracing::debug!(error = %e, "a folder that goes away will not be noticed");
            }
            for old in [self.at.take(), self.above.take()].into_iter().flatten() {
                if old != nearest && Some(&old) != above.as_ref() {
                    watches.unwatch(&old);
                }
            }
            self.at = Some(nearest);
            self.above = above;
            if self.nearest() == self.at {
                return Ok(());
            }
        }
    }

    fn nearest(&self) -> Option<PathBuf> {
        self.folder
            .ancestors()
            .find(|folder| folder.is_dir())
            .map(Path::to_path_buf)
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
        refuses: Option<PathBuf>,
        /// Deleted as soon as it is to be watched, right after the look.
        goes: Option<PathBuf>,
        /// Every folder in the order it was watched.
        all: Vec<PathBuf>,
    }

    impl Fake {
        fn is_on(&self, folder: &Path) -> bool {
            self.on.iter().any(|other| other == folder)
        }
    }

    impl Watches for Fake {
        fn watch(&mut self, folder: &Path) -> Result<()> {
            if self.goes.as_deref() == Some(folder) {
                self.goes = None;
                std::fs::remove_dir(folder).unwrap();
                anyhow::bail!("gone");
            }
            if self.refuses.as_deref() == Some(folder) {
                anyhow::bail!("not this one");
            }
            assert!(!self.is_on(folder), "{} twice", folder.display());
            self.all.push(folder.to_path_buf());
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
        assert!(fake.is_on(&root));
        assert!(!aim.has_arrived());

        std::fs::create_dir(&config).unwrap();
        aim.step(&mut fake).unwrap();
        assert_eq!(fake.on, [root.clone(), config.clone()]);

        std::fs::create_dir(&folder).unwrap();
        aim.step(&mut fake).unwrap();
        assert_eq!(fake.on, [config, folder]);
        assert!(aim.has_arrived());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_that_goes_right_after_the_look_leaves_the_one_above() {
        let root = empty_folder("goes");
        let (config, folder) = (root.join(".config"), root.join(".config").join("mochi"));
        std::fs::create_dir_all(&folder).unwrap();
        let (mut aim, mut fake) = (Aim::new(folder.clone()), Fake::default());
        aim.step(&mut fake).unwrap();

        std::fs::remove_dir(&folder).unwrap();
        fake.goes = Some(config.clone());
        aim.step(&mut fake).unwrap();
        assert!(fake.is_on(&root), "nothing is watched any more");

        std::fs::create_dir_all(&folder).unwrap();
        aim.step(&mut fake).unwrap();
        assert!(aim.has_arrived() && fake.is_on(&folder));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_that_was_made_again_is_watched_again() {
        let root = empty_folder("again");
        let folder = root.join("mochi");
        std::fs::create_dir(&folder).unwrap();
        let (mut aim, mut fake) = (Aim::new(folder.clone()), Fake::default());
        aim.step(&mut fake).unwrap();
        assert!(fake.is_on(&root), "nobody would hear that it goes");

        std::fs::remove_dir(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        fake.all.clear();
        aim.step(&mut fake).unwrap();
        assert_eq!(fake.all, std::slice::from_ref(&folder));

        std::fs::remove_dir(&folder).unwrap();
        aim.step(&mut fake).unwrap();
        assert!(!aim.has_arrived() && fake.is_on(&root) && !fake.is_on(&folder));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_that_cannot_be_watched_leaves_the_watch_above_it() {
        let root = empty_folder("refused");
        let folder = root.join("mochi");
        let mut fake = Fake {
            refuses: Some(folder.clone()),
            ..Fake::default()
        };
        let mut aim = Aim::new(folder.clone());
        aim.step(&mut fake).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert!(aim.step(&mut fake).is_err());
        assert!(fake.is_on(&root) && !aim.has_arrived());

        fake.refuses = None;
        aim.step(&mut fake).unwrap();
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
        assert!(fake.is_on(&folder));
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
