use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use crate::{
    Error, Result,
    diff::head_files,
    index::{Index, IndexEntry},
    object::{Object, ObjectStore, TreeEntry},
    repo::Repository,
};

use super::{checkout_worktree, merge_state};

/// Reset the selected index entries to HEAD, or remove them for an unborn branch.
pub fn run(repo: &Repository, cwd: &Path, paths: &[PathBuf]) -> Result<()> {
    let _lock = repo.lock()?;
    let scopes = path_scopes(repo, cwd, paths)?;
    let mut index = Index::read(repo)?;
    let head = head_files(repo)?;
    let (selected, unmatched) = select_paths(&scopes, index.entries.keys().chain(head.keys()));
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

/// Discard unstaged changes at the selected paths using the index as the source.
pub fn worktree(repo: &Repository, cwd: &Path, paths: &[PathBuf]) -> Result<()> {
    let _lock = repo.lock()?;
    let scopes = path_scopes(repo, cwd, paths)?;
    if let Some(state) = merge_state::MergeState::load(repo)? {
        state.ensure_editable(repo)?;
        if let Some(conflict) = state
            .unresolved
            .iter()
            .find(|p| merge_state::overlaps_scopes(&scopes, p))
        {
            return Err(Error::InvalidData(format!(
                "unresolved merge path: {conflict:?}"
            )));
        }
    }

    let index = Index::read(repo)?;
    let (selected, unmatched) = select_paths(&scopes, index.entries.keys());
    if let Some(key) = unmatched.first() {
        return Err(Error::InvalidData(format!(
            "path does not match a file in the index: {key:?}"
        )));
    }
    let store = repo.store();
    let mut removals = BTreeMap::new();
    let mut writes = BTreeMap::new();
    for key in selected {
        let staged = &index.entries[&key];
        if let Some(meta) = repo.inspect_working_path(&key)? {
            let path = repo.root().join(&key);
            if !meta.is_file() {
                return Err(Error::WorktreeObstruction(path));
            }
            let id = ObjectStore::id_for(&Object::Blob(fs::read(path)?))?;
            let current = IndexEntry::from_metadata(id, &meta)?;
            if id == staged.id && (!cfg!(unix) || current.mode == staged.mode) {
                continue;
            }
            // The transaction checks these working bytes again before replacing them.
            removals.insert(key.clone(), current);
        }
        let target = TreeEntry {
            id: staged.id,
            mode: staged.mode,
        };
        writes.insert(key, (target, store.read_blob(staged.id)?));
    }
    checkout_worktree::restore_files(repo, &removals, &writes)
}

fn path_scopes(repo: &Repository, cwd: &Path, paths: &[PathBuf]) -> Result<BTreeSet<String>> {
    if paths.is_empty() {
        return Err(Error::InvalidData(
            "restore requires at least one path".into(),
        ));
    }
    paths.iter().map(|p| repo.index_path(cwd, p)).collect()
}

fn select_paths<'a>(
    scopes: &BTreeSet<String>,
    keys: impl Iterator<Item = &'a String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut unmatched = scopes.clone();
    unmatched.remove("");
    let mut selected = BTreeSet::new();
    for key in keys {
        // Compare whole path components so selecting "note" leaves "notes" alone.
        for ancestor in Path::new(key).ancestors() {
            if let Some(scope) = ancestor.to_str().and_then(|p| scopes.get(p)) {
                unmatched.remove(scope);
                selected.insert(key.clone());
            }
        }
    }

    (selected, unmatched)
}
