use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::*;

/// A scratch directory under the system temp dir, removed on drop.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ecashapp-storage-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is after the Unix epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).expect("temp dir is writable");
        Self(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        // Reported, not panicked on: a panic in `drop` while a failing test is
        // already unwinding aborts the run and hides the real failure. A
        // leftover directory under the temp dir is harmless to other tests,
        // since every scratch path is unique per process and timestamp.
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            eprintln!(
                "could not remove scratch directory {}: {e}",
                self.0.display()
            );
        }
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .expect("test path exists")
        .permissions()
        .mode()
        & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .expect("test owns the path it chmods");
}

#[test]
fn restricts_data_dir_and_database_tree_to_owner() {
    let scratch = ScratchDir::new("tree");
    let data_dir = scratch.0.join("ecash-app");
    let db_dir = data_dir.join("client.db");
    let nested = db_dir.join("archive");
    std::fs::create_dir_all(&nested).unwrap();
    let sst = db_dir.join("000001.sst");
    let nested_file = nested.join("old.log");
    std::fs::write(&sst, b"notes").unwrap();
    std::fs::write(&nested_file, b"notes").unwrap();
    for dir in [&data_dir, &db_dir, &nested] {
        set_mode(dir, 0o755);
    }
    for file in [&sst, &nested_file] {
        set_mode(file, 0o644);
    }

    let failures = restrict_to_owner(&data_dir, "client.db");

    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(mode(&data_dir), 0o700);
    assert_eq!(mode(&db_dir), 0o700);
    assert_eq!(mode(&nested), 0o700);
    assert_eq!(mode(&sst), 0o600);
    assert_eq!(mode(&nested_file), 0o600);
}

#[test]
fn never_adds_owner_permissions() {
    let scratch = ScratchDir::new("readonly");
    let data_dir = scratch.0.join("ecash-app");
    let db_dir = data_dir.join("client.db");
    std::fs::create_dir_all(&db_dir).unwrap();
    let lock = db_dir.join("IDENTITY");
    std::fs::write(&lock, b"id").unwrap();
    set_mode(&lock, 0o444);

    let failures = restrict_to_owner(&data_dir, "client.db");

    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(mode(&lock), 0o400);
}

#[test]
fn missing_database_only_locks_the_data_dir() {
    let scratch = ScratchDir::new("fresh");
    let data_dir = scratch.0.join("ecash-app");
    std::fs::create_dir_all(&data_dir).unwrap();
    set_mode(&data_dir, 0o755);

    let failures = restrict_to_owner(&data_dir, "client.db");

    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(mode(&data_dir), 0o700);
    assert!(!data_dir.join("client.db").exists());
}

#[test]
fn does_not_follow_symlinks_out_of_the_wallet() {
    let scratch = ScratchDir::new("symlink");
    let outside = scratch.0.join("outside.txt");
    std::fs::write(&outside, b"not ours").unwrap();
    set_mode(&outside, 0o644);
    let data_dir = scratch.0.join("ecash-app");
    let db_dir = data_dir.join("client.db");
    std::fs::create_dir_all(&db_dir).unwrap();
    std::os::unix::fs::symlink(&outside, db_dir.join("link")).unwrap();

    let failures = restrict_to_owner(&data_dir, "client.db");

    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(mode(&outside), 0o644);
}
