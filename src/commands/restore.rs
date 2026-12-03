use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use crate::{
    Error, Result,
    diff::head_files,
    index::{Index, IndexEntry},
    repo::Repository,
};

use super::merge_state;

/// Reset the selected index entries to HEAD, or remove them for an unborn branch.
pub fn run(repo: &Repository, cwd: &Path, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Err(Error::InvalidData(
            "restore requires at least one path".into(),
        ));
    }
    let _lock = repo.lock()?;
    let scopes: BTreeSet<String> = paths
        .iter()
        .map(|p| repo.index_path(cwd, p))
        .collect::<Result<_>>()?;
    let mut index = Index::read(repo)?;
    let head = head_files(repo)?;
    let mut unmatched = scopes.clone();
    let mut selected = BTreeSet::new();
    for key in index.entries.keys().chain(head.keys()) {
        // Compare whole path components so selecting "note" leaves "notes" alone.
        for ancestor in Path::new(key).ancestors() {
            if let Some(scope) = ancestor.to_str().and_then(|p| scopes.get(p)) {
                unmatched.remove(scope);
                selected.insert(key.clone());
            }
        }
    }

    let store = repo.store();
    let mut changed = false;
    for key in selected {
        if let Some(entry) = head.get(&key) {
            if index
                .entries
                .get(&key)
                .is_some_and(|old| old.id == entry.id && old.mode == entry.mode)
            {
                continue;
            }
            // HEAD has no worktree timestamp. Force the next add to hash this
            // file even if a working edit has the same size as the HEAD blob.
            index.entries.insert(
                key,
                IndexEntry {
                    id: entry.id,
                    mode: entry.mode,
                    size: store.read_blob(entry.id)?.len() as u64,
                    mtime_secs: i64::MIN,
                },
            );
        } else {
            index.entries.remove(&key);
        }
        changed = true;
    }
    merge_state::write_unstaged(repo, &index, &scopes, &unmatched, changed)
}
