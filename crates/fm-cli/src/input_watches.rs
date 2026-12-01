//! Native watch subscriptions for the pathname supplied on the command line.
//! Each link in that pathname can be replaced independently of the file it points to.

use anyhow::Result;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};

pub(super) struct InputWatches {
    _watcher: RecommendedWatcher,
    pub(super) events: Receiver<notify::Result<Event>>,
    pub(super) paths: Vec<PathBuf>,
}

impl InputWatches {
    pub(super) fn bind(input: &Path) -> Result<Self> {
        let paths = input_paths(input);
        let (tx, events) = channel();
        let mut watcher = RecommendedWatcher::new(tx.clone(), Config::default())?;
        let parents: BTreeSet<_> = paths.iter().filter_map(|path| path.parent()).collect();
        let mut watching = false;
        for parent in parents {
            match watcher.watch(parent, RecursiveMode::NonRecursive) {
                Ok(()) => watching = true,
                // A link or directory may disappear while the watches are being installed.
                Err(error) => eprintln!("Watch error for {}: {error}", parent.display()),
            }
        }
        anyhow::ensure!(watching, "Could not watch any parent of {}", input.display());

        // kqueue needs a file watch for writes in place. Parent-directory watches
        // continue to observe replacements while the file is temporarily absent.
        if let Some(file) = paths.last().filter(|file| file.is_file())
            && let Err(error) = watcher.watch(file, RecursiveMode::NonRecursive)
        {
            eprintln!("Watch error for {}: {error}", file.display());
        }
        // A previously unknown target may have changed before its parent was bound.
        // Re-resolve after registration and queue one debounced retry if it moved.
        if input_paths(input) != paths {
            let _ = tx.send(Ok(Event::new(EventKind::Any)));
        }
        Ok(Self {
            _watcher: watcher,
            events,
            paths,
        })
    }
}

/// Inspect each physical component in resolution order, including relative targets
/// containing "..". The first missing component's existing parent can report its
/// recreation. A loop in a temporarily broken deployment remains recoverable.
fn input_paths(input: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut remaining = input.to_owned();
    for _ in 0..64 {
        let mut current = PathBuf::new();
        let mut components = remaining.components();
        let mut replacement = None;
        while let Some(component) = components.next() {
            match component {
                Component::ParentDir => {
                    current.pop();
                }
                Component::CurDir => {}
                Component::Prefix(_) | Component::RootDir => current.push(component),
                Component::Normal(name) => {
                    current.push(name);
                    let Ok(metadata) = std::fs::symlink_metadata(&current) else {
                        paths.push(current);
                        return paths;
                    };
                    if metadata.file_type().is_symlink() {
                        paths.push(current.clone());
                        let Ok(target) = std::fs::read_link(&current) else {
                            return paths;
                        };
                        current.pop();
                        replacement = Some(current.join(target).join(components.as_path()));
                        break;
                    }
                }
            }
        }
        let Some(next) = replacement else {
            paths.push(current);
            return paths;
        };
        remaining = next;
    }
    paths
}
