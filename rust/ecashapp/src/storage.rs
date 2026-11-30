//! Filesystem hardening for the wallet's data directory.
//!
//! `client.db` holds the raw BIP-39 entropy, every ecash note, NWC keys and
//! Lightning Address tokens, none of it encrypted at rest. On Linux the data
//! directory lives under `~/.local/share` and is created with the process umask
//! (typically 0755/0644), and RocksDB creates its files 0644 as well. On a
//! machine whose home directory is traversable by others (still the default on
//! several distributions), any other local account could copy the wallet.
//!
//! Owner-only permissions on the data directory are the actual barrier: once it
//! is 0700, nothing under it is reachable by anyone else, whatever mode RocksDB
//! gives the files it creates later. The files inside `client.db` are tightened
//! as well so that the wallet stays private if it is ever copied or moved out
//! from under the directory with its modes preserved.

use std::io;
use std::path::{Path, PathBuf};

/// Restrict `data_dir` and everything under `data_dir/<db_dir_name>` to the
/// owner. Only ever removes permission bits, never adds them.
///
/// Best effort: returns the paths it could not tighten instead of failing, so
/// the caller can log them. A permissions problem must not stop the wallet from
/// opening. On non-Unix platforms this is a no-op.
pub(crate) fn restrict_to_owner(data_dir: &Path, db_dir_name: &str) -> Vec<(PathBuf, io::Error)> {
    let mut failures = Vec::new();
    restrict_entry(data_dir, &mut failures);
    let db_dir = data_dir.join(db_dir_name);
    // A fresh install has no database yet; RocksDB creates it inside the
    // directory that was just locked down.
    if db_dir.exists() {
        restrict_tree(&db_dir, &mut failures);
    }
    failures
}

fn restrict_tree(dir: &Path, failures: &mut Vec<(PathBuf, io::Error)>) {
    if !restrict_entry(dir, failures) {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            failures.push((dir.to_path_buf(), e));
            return;
        }
    };
    for entry in entries {
        match entry {
            Ok(entry) => restrict_tree(&entry.path(), failures),
            Err(e) => failures.push((dir.to_path_buf(), e)),
        }
    }
}

/// Tightens one entry. Returns true when `path` is a real directory whose
/// contents should be visited next.
#[cfg(unix)]
fn restrict_entry(path: &Path, failures: &mut Vec<(PathBuf, io::Error)>) -> bool {
    use std::os::unix::fs::PermissionsExt;

    // `symlink_metadata` rather than `metadata`: chmod follows symlinks, and a
    // link inside the wallet directory must not be used to change the mode of
    // whatever it points at.
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) => {
            failures.push((path.to_path_buf(), e));
            return false;
        }
    };
    if metadata.file_type().is_symlink() {
        return false;
    }

    let mode = metadata.permissions().mode();
    // Keep the owner's bits as they are, so a read-only file stays read-only,
    // and drop everything for group and others (plus setuid/setgid/sticky).
    let restricted = mode & OWNER_BITS;
    if mode & PERMISSION_BITS != restricted {
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(restricted))
        {
            failures.push((path.to_path_buf(), e));
        }
    }
    metadata.is_dir()
}

#[cfg(not(unix))]
fn restrict_entry(_path: &Path, _failures: &mut Vec<(PathBuf, io::Error)>) -> bool {
    false
}

/// rwx for the owner.
#[cfg(unix)]
const OWNER_BITS: u32 = 0o700;
/// Every permission bit chmod can set, including setuid/setgid/sticky.
#[cfg(unix)]
const PERMISSION_BITS: u32 = 0o7777;

#[cfg(all(test, unix))]
mod tests;
