//! In-memory overlay for files that exist locally but not yet in the cloud.
//!
//! This is the fix for "only folders work, files never upload".
//!
//! Why it is needed: a folder is created in the cloud *immediately* by
//! `create_remote_directory`, so every later lookup finds it. A file is
//! different: `WinFsp create()` only makes a local staged file, and the
//! cloud upload happens later, on `flush`/`close`. Between `create()` and
//! that upload, `lookup()` and `list_directory()` only asked the cloud,
//! so they answered "file does not exist" for a file Explorer had just
//! created. Explorer (and antivirus, thumbnailers, anything that opens
//! the file a second time) then failed the copy, and the folder listing
//! never showed the new file until after the upload — if it got that far.
//!
//! The overlay keeps those not-yet-uploaded entries in memory, keyed by
//! their cloud-relative path, together with the staged file on disk.
//! `lookup()` checks it first, `list_directory()` merges it into the
//! cloud listing, and `open()` reuses the same staged file instead of
//! trying to download a cloud object that does not exist yet. Once the
//! upload is confirmed, the entry is removed and the cloud listing
//! takes over.
//!
//! This module is deliberately platform-independent (no WinFsp, no
//! network), so its behaviour — including a simulated Explorer copy —
//! is covered by unit tests that run on Linux as well as Windows.

use crate::provider::RemoteEntry;
use std::{collections::HashMap, path::PathBuf};

/// One entry that lives in the overlay.
#[derive(Clone, Debug)]
pub struct LocalEntry {
    pub entry: RemoteEntry,
    /// The staged file on disk, if this entry has one. A cloud file
    /// opened for editing also gets one (shared between handles).
    pub staged: Option<PathBuf>,
    /// True when the file has never been uploaded (no cloud object yet).
    pub is_new: bool,
}

#[derive(Default, Debug)]
pub struct LocalOverlay {
    entries: HashMap<String, LocalEntry>,
}

fn parent_of(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((parent, _)) => parent,
        None => "",
    }
}

fn basename_of(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((_, name)) => name,
        None => path,
    }
}

impl LocalOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, path: &str) -> Option<LocalEntry> {
        self.entries.get(path).cloned()
    }

    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }

    /// True when the path exists only locally (never uploaded).
    pub fn is_local_only(&self, path: &str) -> bool {
        self.entries.get(path).map(|e| e.is_new).unwrap_or(false)
    }

    pub fn staged_path(&self, path: &str) -> Option<PathBuf> {
        self.entries.get(path).and_then(|e| e.staged.clone())
    }

    pub fn insert(&mut self, path: String, entry: LocalEntry) {
        self.entries.insert(path, entry);
    }

    pub fn remove(&mut self, path: &str) -> Option<LocalEntry> {
        self.entries.remove(path)
    }

    pub fn update_size(&mut self, path: &str, size: u64) {
        if let Some(local) = self.entries.get_mut(path) {
            local.entry.size = size;
        }
    }

    /// Move an entry to a new path (rename / cross-folder move). The
    /// staged file on disk does not move; only its cloud path changes.
    /// Returns false when there was nothing at `old_path`.
    pub fn rename(&mut self, old_path: &str, new_path: &str) -> bool {
        let Some(mut local) = self.entries.remove(old_path) else {
            return false;
        };
        local.entry.name = basename_of(new_path).to_string();
        self.entries.insert(new_path.to_string(), local);
        true
    }

    /// Entries directly inside `parent` ("" is the drive root).
    pub fn list_for_parent(&self, parent: &str) -> Vec<LocalEntry> {
        self.entries
            .iter()
            .filter(|(path, _)| parent_of(path) == parent)
            .map(|(_, entry)| entry.clone())
            .collect()
    }

    /// Merge overlay entries into a cloud listing for the same folder.
    /// An overlay entry wins over a cloud entry with the same name
    /// (case-insensitive): the local staged content is newer than the
    /// cloud object it is about to replace. Overlay-only entries are
    /// appended, so a just-created file shows up immediately.
    pub fn merge_into(&self, parent: &str, cloud: Vec<RemoteEntry>) -> Vec<RemoteEntry> {
        let mut merged = cloud;
        for local in self.list_for_parent(parent) {
            if let Some(existing) = merged
                .iter_mut()
                .find(|item| item.name.eq_ignore_ascii_case(&local.entry.name))
            {
                *existing = local.entry.clone();
            } else {
                merged.push(local.entry.clone());
            }
        }
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_entry(name: &str, size: u64) -> RemoteEntry {
        RemoteEntry {
            name: name.to_string(),
            fs_id: None,
            is_dir: false,
            size,
            modified_unix: 1700000000,
            md5: None,
        }
    }

    fn cloud_entry(name: &str, size: u64) -> RemoteEntry {
        RemoteEntry {
            name: name.to_string(),
            fs_id: Some(42),
            is_dir: false,
            size,
            modified_unix: 1700000000,
            md5: Some("abc".to_string()),
        }
    }

    #[test]
    fn new_file_is_visible_before_any_upload() {
        // Simulated Explorer copy: create() inserts the overlay entry,
        // then a second lookup / directory listing must find it even
        // though the cloud listing is still empty.
        let mut overlay = LocalOverlay::new();
        assert!(overlay.get("report.txt").is_none());
        overlay.insert(
            "report.txt".to_string(),
            LocalEntry {
                entry: file_entry("report.txt", 0),
                staged: Some(PathBuf::from("/tmp/pending-1.upload")),
                is_new: true,
            },
        );
        assert!(overlay.get("report.txt").is_some());
        assert!(overlay.is_local_only("report.txt"));
        assert_eq!(
            overlay.staged_path("report.txt"),
            Some(PathBuf::from("/tmp/pending-1.upload"))
        );
        let merged = overlay.merge_into("", vec![]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "report.txt");
    }

    #[test]
    fn listing_merges_local_files_with_cloud_files() {
        let mut overlay = LocalOverlay::new();
        overlay.insert(
            "docs/new.txt".to_string(),
            LocalEntry { entry: file_entry("new.txt", 5), staged: None, is_new: true },
        );
        overlay.insert(
            "docs/old.txt".to_string(),
            LocalEntry { entry: file_entry("old.txt", 99), staged: Some(PathBuf::from("/tmp/staged")), is_new: false },
        );
        let cloud = vec![cloud_entry("old.txt", 10), cloud_entry("other.txt", 3)];
        let merged = overlay.merge_into("docs", cloud);
        assert_eq!(merged.len(), 3);
        // The edited local copy wins over the stale cloud copy.
        let old = merged.iter().find(|e| e.name == "old.txt").unwrap();
        assert_eq!(old.size, 99);
        assert!(merged.iter().any(|e| e.name == "new.txt"));
        // Entries in another folder do not leak into this listing.
        assert!(overlay.merge_into("", vec![]).is_empty());
    }

    #[test]
    fn rename_moves_the_overlay_entry_and_its_staged_file() {
        let mut overlay = LocalOverlay::new();
        overlay.insert(
            "a/report.txt".to_string(),
            LocalEntry {
                entry: file_entry("report.txt", 7),
                staged: Some(PathBuf::from("/tmp/pending-9.upload")),
                is_new: true,
            },
        );
        assert!(overlay.rename("a/report.txt", "b/renamed.txt"));
        assert!(overlay.get("a/report.txt").is_none());
        let moved = overlay.get("b/renamed.txt").unwrap();
        assert_eq!(moved.entry.name, "renamed.txt");
        assert_eq!(moved.staged, Some(PathBuf::from("/tmp/pending-9.upload")));
        assert!(!overlay.rename("missing.txt", "x.txt"));
    }

    #[test]
    fn write_updates_the_listed_size_and_upload_removes_the_entry() {
        let mut overlay = LocalOverlay::new();
        overlay.insert(
            "report.txt".to_string(),
            LocalEntry { entry: file_entry("report.txt", 0), staged: None, is_new: true },
        );
        overlay.update_size("report.txt", 1234);
        assert_eq!(overlay.get("report.txt").unwrap().entry.size, 1234);
        assert_eq!(overlay.merge_into("", vec![])[0].size, 1234);
        // Upload confirmed: the cloud listing takes over from here.
        overlay.remove("report.txt");
        assert!(overlay.get("report.txt").is_none());
        assert!(overlay.merge_into("", vec![cloud_entry("report.txt", 1234)]).len() == 1);
    }

    #[test]
    fn simulated_explorer_copy_with_real_staged_file() {
        // Full Explorer copy, minus WinFsp and the network:
        // create -> write bytes -> second open reads the same staged
        // file -> directory listing shows it -> "upload" confirmed ->
        // overlay gone and the cloud listing shows the file.
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("overlay-sim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join("pending-1.upload");
        let mut overlay = LocalOverlay::new();
        overlay.insert(
            "report.txt".to_string(),
            LocalEntry { entry: file_entry("report.txt", 0), staged: Some(staged.clone()), is_new: true },
        );
        // Explorer writes the copied bytes into the staged file.
        {
            let mut f = std::fs::File::create(&staged).unwrap();
            f.write_all(b"hello terabox").unwrap();
        }
        overlay.update_size("report.txt", 13);
        // A second open (thumbnailer / antivirus / Explorer re-open)
        // must read the SAME staged file, not fail as "not in cloud".
        let second_open = overlay.staged_path("report.txt").unwrap();
        assert_eq!(std::fs::read(&second_open).unwrap(), b"hello terabox");
        assert_eq!(overlay.merge_into("", vec![])[0].size, 13);
        // Flush confirms the upload; the cloud listing takes over.
        overlay.remove("report.txt");
        let cloud = vec![cloud_entry("report.txt", 13)];
        assert_eq!(overlay.merge_into("", cloud).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleting_a_local_only_file_needs_no_cloud_call() {
        let mut overlay = LocalOverlay::new();
        overlay.insert(
            "draft.txt".to_string(),
            LocalEntry { entry: file_entry("draft.txt", 0), staged: None, is_new: true },
        );
        assert!(overlay.is_local_only("draft.txt"));
        overlay.remove("draft.txt");
        assert!(!overlay.contains("draft.txt"));
    }
}
