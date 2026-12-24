//! Folder listings, and finding a configured folder again after it was renamed or moved nearby.

use crate::node_compat::{bigint_identity, dirname, join, resolve, stat};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

const MAXIMUM_SEARCHED: usize = 500;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_file: bool,
    pub is_directory: bool,
}

fn read(directory: &str) -> io::Result<Vec<Entry>> {
    std::fs::read_dir(directory)?
        .map(|entry| {
            let entry = entry?;
            let kind = entry.file_type()?;
            Ok(Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_file: kind.is_file(),
                is_directory: kind.is_dir(),
            })
        })
        .collect()
}

/// Keeps folder listings in memory until something in the folder changes.
#[derive(Default)]
pub struct DirectoryCatalog {
    entries: Mutex<HashMap<String, Arc<Vec<Entry>>>>,
}

impl DirectoryCatalog {
    pub fn list(&self, directory: &str) -> io::Result<Arc<Vec<Entry>>> {
        let key = resolve(directory);
        if let Some(entries) = self.entries.lock().unwrap().get(&key) {
            return Ok(entries.clone());
        }
        let entries = Arc::new(read(&key)?);
        self.entries.lock().unwrap().insert(key, entries.clone());
        Ok(entries)
    }

    /// Forgets the changed path and every folder above it.
    pub fn invalidate(&self, changed: &str) {
        let target = resolve(changed);
        self.entries.lock().unwrap().retain(|key, _| {
            !target
                .strip_prefix(key.trim_end_matches('\\'))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
        });
    }

    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }
}

/// The volume and file number of a folder, which stay the same when it is renamed.
pub fn folder_identity(path: &str) -> io::Result<String> {
    let stats = stat(Path::new(path))?;
    if !stats.is_directory {
        return Err(io::Error::other("Configured path is not a folder"));
    }
    Ok(bigint_identity(&stats))
}

/// Looks for the folder with this identity around the place it used to be.
pub fn find_moved_folder(original: &str, identity: &str) -> Option<String> {
    let parent = dirname(&resolve(original));
    let mut queue = VecDeque::from([(parent.clone(), 0), (dirname(&parent), 0)]);
    let mut visited = HashSet::new();
    while let Some((directory, depth)) = queue.pop_front() {
        if visited.len() >= MAXIMUM_SEARCHED {
            break;
        }
        if !visited.insert(directory.clone()) {
            continue;
        }
        for entry in read(&directory).unwrap_or_default() {
            if !entry.is_directory {
                continue;
            }
            let candidate = join(&directory, &entry.name);
            if folder_identity(&candidate).is_ok_and(|found| found == identity) {
                return Some(candidate);
            }
            if depth < 1 {
                queue.push_back((candidate, depth + 1));
            }
            if visited.len() + queue.len() >= MAXIMUM_SEARCHED {
                break;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn listings_stay_cached_until_the_changed_folder_is_invalidated() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let catalog = DirectoryCatalog::default();
        assert_eq!(catalog.list(&root).unwrap().len(), 0);
        fs::write(directory.path().join("new.png"), "x").unwrap();
        fs::create_dir(directory.path().join("sub")).unwrap();
        assert_eq!(catalog.list(&root).unwrap().len(), 0);
        catalog.invalidate(&format!("{root}-other/new.png"));
        assert_eq!(catalog.list(&root).unwrap().len(), 0);
        catalog.invalidate(&join(&root, "new.png"));
        let entries = catalog.list(&root).unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.name == "new.png" && entry.is_file));
        assert!(entries
            .iter()
            .any(|entry| entry.name == "sub" && entry.is_directory));
        // A change deeper down also clears the folders above it.
        fs::write(directory.path().join("sub/deep.png"), "x").unwrap();
        fs::write(directory.path().join("second.png"), "x").unwrap();
        catalog.invalidate(&join(&root, r"sub\deep.png"));
        assert_eq!(catalog.list(&root).unwrap().len(), 3);
    }

    #[test]
    fn finds_a_configured_folder_that_was_renamed_or_moved_nearby() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("screenshots");
        fs::create_dir(&original).unwrap();
        fs::create_dir(directory.path().join("archive")).unwrap();
        let original = original.to_string_lossy().into_owned();
        let identity = folder_identity(&original).unwrap();
        for moved in ["renamed-screenshots", r"archive\screenshots"] {
            let moved = directory.path().join(moved);
            let current = find_moved_folder(&original, &identity).unwrap_or(original.clone());
            fs::rename(current, &moved).unwrap();
            let found = find_moved_folder(&original, &identity);
            assert_eq!(found.as_deref(), Some(moved.to_string_lossy().as_ref()));
        }
        assert_eq!(find_moved_folder(&original, "1:2"), None);
    }

    #[test]
    fn a_file_has_no_folder_identity() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("a.txt");
        fs::write(&file, "x").unwrap();
        assert!(folder_identity(&file.to_string_lossy()).is_err());
    }
}
