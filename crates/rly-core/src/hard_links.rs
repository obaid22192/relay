//! Files with more than one name (hard links), `KNOWN-LIMITS.md` 6.14 (a).
//!
//! A hard link needs no privilege and can name any file of the same volume that the user may
//! open. Git stores such a file like any other, so a checkpoint of a workspace would carry the
//! content of a file outside it into the object store, and from there to every agent.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::git::to_fs_path;

/// A file as the file system knows it, whatever it is called, and how many names it has.
struct Names {
    file: (u64, u64),
    count: u64,
}

/// `None` for anything that is not a plain file, and for one that cannot be asked.
#[cfg(unix)]
fn names_of(path: &Path) -> Option<Names> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_file().then(|| Names {
        file: (meta.dev(), meta.ino()),
        count: meta.nlink(),
    })
}

#[cfg(windows)]
fn names_of(path: &Path) -> Option<Names> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: all zeroes is a valid value of this plain structure.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for as long as `file` lives, and `info` is ours.
    let asked = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    (asked != 0).then(|| Names {
        file: (
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        ),
        count: u64::from(info.nNumberOfLinks),
    })
}

#[cfg(not(any(unix, windows)))]
fn names_of(_path: &Path) -> Option<Names> {
    None
}

/// Of `candidates` (relative to `work_tree`, `/`-separated), the files that have a name outside
/// `work_tree`. Two names inside the workspace for one file are the workspace's own business.
pub(crate) fn with_a_name_outside<'a>(
    work_tree: &Path,
    candidates: impl Iterator<Item = &'a str>,
) -> BTreeSet<String> {
    let mut linked: BTreeMap<(u64, u64), (u64, Vec<String>)> = BTreeMap::new();
    for rel in candidates.filter(|rel| !rel.is_empty()) {
        let Some(names) = names_of(&to_fs_path(&work_tree.join(rel))) else {
            continue;
        };
        if names.count > 1 {
            let entry = linked
                .entry(names.file)
                .or_insert((names.count, Vec::new()));
            entry.1.push(rel.to_string());
        }
    }
    if linked.is_empty() {
        return BTreeSet::new();
    }
    // How many of the names are inside the workspace, ignored files too. Links to folders are
    // not followed: what is behind one is not inside.
    let mut inside: BTreeMap<(u64, u64), u64> = BTreeMap::new();
    let walk = walkdir::WalkDir::new(to_fs_path(work_tree)).follow_links(false);
    for item in walk.into_iter().filter_map(|item| item.ok()) {
        if !item.file_type().is_file() {
            continue;
        }
        if let Some(names) = names_of(item.path()) {
            if linked.contains_key(&names.file) {
                *inside.entry(names.file).or_default() += 1;
            }
        }
    }
    let outside = linked
        .into_iter()
        .filter(|(file, (count, _))| inside.get(file).copied().unwrap_or(0) < *count);
    outside.flat_map(|(_, (_, rels))| rels).collect()
}
