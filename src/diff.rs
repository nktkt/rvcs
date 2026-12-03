use std::collections::{BTreeMap, BTreeSet};
use std::{fs, str};

use similar::TextDiff;

use crate::index::{Index, validate_key};
use crate::object::{FileMode, Object, ObjectId, ObjectStore, TreeEntry};
use crate::repo::Repository;
use crate::{Error, Result, refs};

pub(crate) fn head_files(repo: &Repository) -> Result<BTreeMap<String, TreeEntry>> {
    let Some(head) = refs::head(repo)? else {
        return Ok(BTreeMap::new());
    };
    commit_files(&repo.store(), head)
}

pub(crate) fn commit_files(
    store: &ObjectStore,
    head: ObjectId,
) -> Result<BTreeMap<String, TreeEntry>> {
    let commit = store.read_commit(head)?;
    flatten_tree(store, commit.tree)
}

/// Expand directory objects without loading any blobs.
pub fn flatten_tree(store: &ObjectStore, root: ObjectId) -> Result<BTreeMap<String, TreeEntry>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![(String::new(), root)];
    while let Some((prefix, id)) = pending.pop() {
        for (name, entry) in store.read_tree(id)?.entries {
            if name.contains('/') {
                return Err(Error::InvalidData(format!(
                    "invalid entry name in tree {id}: {name}"
                )));
            }
            validate_key(&name)?;
            let path = format!("{prefix}{name}");
            if entry.mode == FileMode::Tree {
                pending.push((format!("{path}/"), entry.id));
            } else {
                files.insert(path, entry);
            }
        }
    }
    Ok(files)
}

pub fn staged_diff(
    store: &ObjectStore,
    base: &BTreeMap<String, TreeEntry>,
    index: &Index,
) -> Result<String> {
    let mut output = String::new();
    let paths: BTreeSet<_> = base.keys().chain(index.entries.keys()).collect();
    for path in paths {
        let old_id = base.get(path).map(|entry| entry.id);
        let new_id = index.entries.get(path).map(|entry| entry.id);
        if old_id == new_id {
            continue;
        }
        let old = old_id.map(|id| store.read_blob(id)).transpose()?;
        let new = new_id.map(|id| store.read_blob(id)).transpose()?;
        append_change(&mut output, path, old.as_deref(), new.as_deref());
    }
    Ok(output)
}

pub fn working_diff(repo: &Repository, index: &Index) -> Result<String> {
    let store = repo.store();
    let mut output = String::new();
    for (path, entry) in &index.entries {
        let new = if repo.working_file(path)?.is_some() {
            let blob = Object::Blob(fs::read(repo.root().join(path))?);
            if ObjectStore::id_for(&blob)? == entry.id {
                continue;
            }
            Some(blob.into_blob()?)
        } else {
            None
        };
        let old = store.read_blob(entry.id)?;
        append_change(&mut output, path, Some(&old), new.as_deref());
    }
    Ok(output)
}

fn append_change(output: &mut String, path: &str, old: Option<&[u8]>, new: Option<&[u8]>) {
    output.push_str(&format!("diff --rvcs a/{path} b/{path}\n"));
    if old.is_none() {
        output.push_str("new file\n");
    } else if new.is_none() {
        output.push_str("deleted file\n");
    }
    let old = str::from_utf8(old.unwrap_or_default());
    let new = str::from_utf8(new.unwrap_or_default());
    match (old, new) {
        (Ok(a), Ok(b)) => {
            output.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
            output.push_str(&TextDiff::from_lines(a, b).unified_diff().to_string());
        }
        _ => output.push_str(&format!("Binary files differ: a/{path} and b/{path}\n")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexEntry;

    #[test]
    fn equal_blob_ids_skip_content_reads_even_when_modes_differ() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let id = ObjectStore::id_for(&Object::Blob(vec![]))?;
        let base = BTreeMap::from([(
            "script".to_owned(),
            TreeEntry {
                id,
                mode: FileMode::Regular,
            },
        )]);
        let mut index = Index::default();
        index.entries.insert(
            "script".to_owned(),
            IndexEntry {
                id,
                mode: FileMode::Executable,
                mtime_secs: 0,
                size: 0,
            },
        );
        assert!(staged_diff(&store, &base, &index)?.is_empty());
        Ok(())
    }
}
