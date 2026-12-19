//! Filesystem show-folder and temporary SQLite store helpers for integration tests.

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use notflix::storage::NotflixStore;

/// Create `dir` (and any intermediate subdirectories) populated with dummy video files.
pub fn create_show_folder(dir: &Path, files: &[&str]) {
    fs::create_dir_all(dir).expect("create show folder");
    for rel in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create show subfolder");
        }
        fs::write(&path, b"video").expect("write dummy video file");
    }
}

/// Create `root/<name>` populated with zero-filled files of the requested sizes.
pub fn create_sized_video_folder(root: &Path, name: &str, files: &[(&str, usize)]) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    for (rel, size) in files {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, vec![0u8; *size]).unwrap();
    }
    dir
}

/// Open a fresh temporary `NotflixStore` backed by `test.db` inside a `TempDir`.
pub fn open_temp_store() -> (TempDir, NotflixStore) {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("test.db");
    let store = NotflixStore::new(Some(db)).unwrap();
    (tmp, store)
}
