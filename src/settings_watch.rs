//! Inotify watch set for the Settings portal appearance sources.
//!
//! Watches the user and system Knave configuration layers and the active
//! theme CSS files. A missing directory is followed by watching its nearest
//! existing ancestor for the next path component, so creating a theme
//! directory later is noticed without polling.

use std::{
    collections::HashMap,
    ffi::OsString,
    os::fd::{AsFd, AsRawFd, RawFd},
    path::{Path, PathBuf},
};

use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};
use tokio::io::unix::AsyncFd;

/// Events that change a watched file in place or by atomic rename.
const FILE_EVENTS: AddWatchFlags = AddWatchFlags::IN_CLOSE_WRITE
    .union(AddWatchFlags::IN_MOVED_TO)
    .union(AddWatchFlags::IN_MOVED_FROM)
    .union(AddWatchFlags::IN_DELETE)
    .union(AddWatchFlags::IN_DELETE_SELF)
    .union(AddWatchFlags::IN_MOVE_SELF);
/// Events that create a missing path component under an existing ancestor.
const ANCESTOR_EVENTS: AddWatchFlags = AddWatchFlags::IN_CREATE
    .union(AddWatchFlags::IN_MOVED_TO)
    .union(AddWatchFlags::IN_DELETE_SELF)
    .union(AddWatchFlags::IN_MOVE_SELF);

struct Watch(Inotify);

impl AsRawFd for Watch {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_fd().as_raw_fd()
    }
}

/// One armed watch set. Dropping it closes the inotify descriptor and
/// removes every watch.
pub(crate) struct SettingsWatcher {
    notify: AsyncFd<Watch>,
    names: HashMap<WatchDescriptor, Vec<OsString>>,
}

impl SettingsWatcher {
    /// Watch the current configuration layers and the selected theme's CSS.
    pub(crate) fn arm() -> anyhow::Result<Self> {
        let user = absolute(knave_config::ConfigDocument::default_path()?)?;
        if let Some(directory) = user.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let mut targets = vec![user];
        targets.extend(knave_config::ConfigDocument::system_paths());
        // An invalid configuration keeps the previous appearance, so only the
        // configuration files matter until it becomes valid again.
        if let Ok(document) = knave_config::ConfigDocument::at_default_path() {
            targets.extend(crate::dbus::theme_watch_paths(
                &document.config().appearance,
            ));
        }
        Self::watch(&plan(&targets))
    }

    fn watch(plan: &HashMap<PathBuf, (AddWatchFlags, Vec<OsString>)>) -> anyhow::Result<Self> {
        let notify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?;
        let mut names: HashMap<WatchDescriptor, Vec<OsString>> = HashMap::new();
        for (directory, (flags, watched)) in plan {
            match notify.add_watch(directory, *flags) {
                Ok(descriptor) => names
                    .entry(descriptor)
                    .or_default()
                    .extend(watched.iter().cloned()),
                Err(error) => {
                    tracing::warn!(%error, path = %directory.display(), "appearance watch unavailable");
                }
            }
        }
        if names.is_empty() {
            anyhow::bail!("no appearance configuration path could be watched");
        }
        // SAFETY: Watch exclusively owns the inotify descriptor. It is never
        // closed or replaced before AsyncFd deregisters and drops its inner value.
        #[expect(
            unsafe_code,
            reason = "Owned inotify descriptor remains valid while registered"
        )]
        let notify = unsafe { AsyncFd::register(Watch(notify))? };
        Ok(Self { notify, names })
    }

    /// Wait for a relevant change. Returns false when the watcher fails.
    pub(crate) async fn changed(&self) -> bool {
        loop {
            let Ok(mut ready) = self.notify.readable().await else {
                return false;
            };
            let events = match ready.try_io(|inner| {
                inner
                    .get_ref()
                    .0
                    .read_events()
                    .map_err(std::io::Error::from)
            }) {
                Ok(Ok(events)) => events,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "appearance watcher failed");
                    return false;
                }
                Err(_) => continue,
            };
            // Nameless events report the watched directory itself moving or
            // disappearing, or a queue overflow; all require re-arming.
            if events.iter().any(|event| match &event.name {
                Some(name) => self
                    .names
                    .get(&event.wd)
                    .is_some_and(|names| names.contains(name)),
                None => true,
            }) {
                return true;
            }
        }
    }
}

fn absolute(path: PathBuf) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Map each nearest existing ancestor to its event mask and watched names.
fn plan(targets: &[PathBuf]) -> HashMap<PathBuf, (AddWatchFlags, Vec<OsString>)> {
    let mut plan: HashMap<PathBuf, (AddWatchFlags, Vec<OsString>)> = HashMap::new();
    for target in targets {
        let mut child: &Path = target;
        let mut flags = FILE_EVENTS;
        while let (Some(parent), Some(name)) = (child.parent(), child.file_name()) {
            if parent.is_dir() {
                let entry = plan
                    .entry(parent.to_path_buf())
                    .or_insert_with(|| (AddWatchFlags::empty(), Vec::new()));
                entry.0 |= flags;
                if !entry.1.iter().any(|existing| existing == name) {
                    entry.1.push(name.to_owned());
                }
                break;
            }
            child = parent;
            flags = ANCESTOR_EVENTS;
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn plan_watches_nearest_existing_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config/knave/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let theme = root.path().join("data/knave/themes/custom/dark.css");
        std::fs::create_dir_all(root.path().join("data")).unwrap();

        let plan = plan(&[config.clone(), theme]);
        let (flags, names) = &plan[config.parent().unwrap()];
        assert_eq!(*flags, FILE_EVENTS);
        assert_eq!(names, &[OsString::from("config.toml")]);
        let (flags, names) = &plan[&root.path().join("data")];
        assert_eq!(*flags, ANCESTOR_EVENTS);
        assert_eq!(names, &[OsString::from("knave")]);
    }

    #[test]
    fn plan_merges_targets_in_one_directory() {
        let root = tempfile::tempdir().unwrap();
        let plan = plan(&[root.path().join("dark.css"), root.path().join("light.css")]);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[root.path()].1.len(), 2);
    }

    #[tokio::test]
    async fn watcher_reports_atomic_replacement_and_ignores_other_files() {
        let root = tempfile::tempdir().unwrap();
        let theme = root.path().join("theme");
        std::fs::create_dir_all(&theme).unwrap();
        let css = theme.join("dark.css");
        let watcher = SettingsWatcher::watch(&plan(std::slice::from_ref(&css))).unwrap();

        std::fs::write(theme.join("unrelated.css"), "x").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), watcher.changed())
                .await
                .is_err()
        );

        let replacement = theme.join(".dark.css.tmp");
        std::fs::write(&replacement, ":root { --accent: #000; }").unwrap();
        std::fs::rename(&replacement, &css).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), watcher.changed())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn watcher_reports_creation_of_missing_directory() {
        let root = tempfile::tempdir().unwrap();
        let css = root.path().join("knave/themes/custom/dark.css");
        let watcher = SettingsWatcher::watch(&plan(std::slice::from_ref(&css))).unwrap();
        std::fs::create_dir(root.path().join("knave")).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), watcher.changed())
                .await
                .unwrap()
        );
    }
}
