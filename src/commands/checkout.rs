use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
};

use crate::{
    Error, Result,
    diff::{commit_files, head_files},
    index::{Index, IndexEntry},
    object::TreeEntry,
    refs,
    repo::Repository,
};

use super::checkout_worktree;

pub fn run(repo: &Repository, branch: &str) -> Result<()> {
    let _lock = repo.lock()?;
    super::merge_state::require_idle(repo)?;
    if refs::current_branch(repo)? == branch {
        return Ok(());
    }
    let store = repo.store();
    let tip = refs::branch_tip(repo, branch)?;
    let target = commit_files(&store, tip)?;
    let head = head_files(repo)?;
    update_snapshot(repo, &head, &target, || refs::switch_head(repo, branch))
}

/// Called under the repository lock. Publish the new reference only after
/// applying the snapshot to the index and worktree, retaining local edits.
pub(super) fn update_snapshot<T>(
    repo: &Repository,
    head: &BTreeMap<String, TreeEntry>,
    target: &BTreeMap<String, TreeEntry>,
    publish: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if head == target {
        return publish();
    }

    let store = repo.store();
    let mut index = Index::read(repo)?;
    let mut removals = BTreeMap::new();
    let mut writes = BTreeMap::new();
    let paths: BTreeSet<_> = head.keys().chain(target.keys()).collect();
    for path in paths {
        let old = head.get(path);
        let new = target.get(path);
        if old == new {
            continue;
        }
        let staged = index.entries.get(path);
        let staged_file = staged.map(|e| TreeEntry {
            mode: e.mode,
            id: e.id,
        });
        // An already staged target version needs no worktree update. Any
        // subsequent edits to it stay in the working tree.
        if staged_file.as_ref() == new {
            continue;
        }
        if staged_file.as_ref() != old {
            return Err(Error::CheckoutConflict(path.clone()));
        }
        if let Some(entry) = staged {
            match repo.working_file(path)? {
                Some(meta) if entry.matches_file(&repo.root().join(path), &meta)? => {
                    removals.insert(path.clone(), entry.clone());
                }
                None if new.is_none() => {} // Local deletion agrees with the target.
                _ => return Err(Error::CheckoutConflict(path.clone())),
            }
        }
        index.entries.remove(path);
        if let Some(entry) = new {
            writes.insert(path.clone(), (*entry, store.read_blob(entry.id)?));
        }
    }

    let removable_dirs: BTreeSet<&str> = removals.keys().flat_map(|p| parents(p)).collect();
    for path in writes.keys() {
        // A staged file can obstruct a new directory, or vice versa, even if
        // that staged file was subsequently removed from the working tree.
        let prefix = format!("{path}/");
        if parents(path).any(|p| index.entries.contains_key(p))
            || index
                .entries
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(p, _)| p.starts_with(&prefix))
        {
            return Err(Error::CheckoutConflict(path.clone()));
        }
        check_destination(repo, path, &removals, &removable_dirs)?;
    }
    checkout_worktree::apply(repo, &removals, &writes, &mut index, publish)
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(end, _)| &path[..end])
}

fn check_destination(
    repo: &Repository,
    path: &str,
    removals: &BTreeMap<String, IndexEntry>,
    removable_dirs: &BTreeSet<&str>,
) -> Result<()> {
    for part in parents(path).chain(std::iter::once(path)) {
        match fs::symlink_metadata(repo.root().join(part)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(meta) if meta.is_file() && removals.contains_key(part) => return Ok(()),
            Ok(meta) if meta.is_dir() && part != path => continue,
            Ok(meta) if meta.is_dir() && removable_dirs.contains(part) => {
                return check_removed_directory(repo, part, removals, removable_dirs);
            }
            _ => return Err(Error::CheckoutConflict(part.to_owned())),
        }
    }
    Ok(())
}

// A directory being replaced by a file may also contain ignored files,
// symlinks, or empty directories that the index knows nothing about.
fn check_removed_directory(
    repo: &Repository,
    directory: &str,
    removals: &BTreeMap<String, IndexEntry>,
    removable_dirs: &BTreeSet<&str>,
) -> Result<()> {
    let mut pending = vec![directory.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(repo.root().join(&dir))? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| Error::CheckoutConflict(dir.clone()))?;
            let child = format!("{dir}/{name}");
            let ty = entry.file_type()?;
            if ty.is_dir() && removable_dirs.contains(child.as_str()) {
                pending.push(child);
            } else if !ty.is_file() || !removals.contains_key(&child) {
                return Err(Error::CheckoutConflict(child));
            }
        }
    }
    Ok(())
}
