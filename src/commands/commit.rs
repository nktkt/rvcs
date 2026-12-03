use std::collections::BTreeMap;
use std::env;

use jiff::Timestamp;

use crate::index::{Index, validate_key};
use crate::object::{Commit, FileMode, Object, ObjectId, ObjectStore, Signature, Tree, TreeEntry};
use crate::repo::Repository;
use crate::{Error, Result, refs};

pub fn run(repo: &Repository, message: &str) -> Result<ObjectId> {
    let _lock = repo.lock()?;
    super::merge_state::require_idle(repo)?;
    let store = repo.store();
    let parent = refs::head(repo)?;
    let tree = build_tree(&store, &Index::read(repo)?)?;
    if let Some(parent_id) = parent
        && store.read_commit(parent_id)?.tree == tree
    {
        return Err(Error::NoChanges);
    }

    let id = write_commit(&store, tree, parent.into_iter().collect(), message)?;
    refs::update_head(repo, id)?;
    Ok(id)
}

pub(super) fn write_commit(
    store: &ObjectStore,
    tree: ObjectId,
    parents: Vec<ObjectId>,
    message: &str,
) -> Result<ObjectId> {
    store.write(&Object::Commit(Commit {
        tree,
        parents,
        author: Signature {
            name: env::var("RVCS_AUTHOR_NAME").unwrap_or_else(|_| "Unknown".to_owned()),
            email: env::var("RVCS_AUTHOR_EMAIL")
                .unwrap_or_else(|_| "unknown@example.com".to_owned()),
        },
        timestamp: Timestamp::now().as_second(),
        message: message.to_owned(),
    }))
}

/// Write each directory after its children, returning the root tree's ID.
pub fn build_tree(store: &ObjectStore, index: &Index) -> Result<ObjectId> {
    let files = index.entries.iter().map(|(path, entry)| {
        (
            path.as_str(),
            TreeEntry {
                id: entry.id,
                mode: entry.mode,
            },
        )
    });
    write_tree(store, files)
}

pub(super) fn write_tree<'a>(
    store: &ObjectStore,
    files: impl Iterator<Item = (&'a str, TreeEntry)>,
) -> Result<ObjectId> {
    let mut directories = BTreeMap::<String, Tree>::new();
    directories.insert(String::new(), Tree::default());
    for (path, entry) in files {
        validate_key(path)?;
        if entry.mode == FileMode::Tree {
            return Err(Error::InvalidData(format!("directory in index: {path}")));
        }
        let (parent, name) = split_path(path);
        directories
            .entry(parent.to_owned())
            .or_default()
            .entries
            .insert(name.to_owned(), entry);
    }

    // A child path sorts after its parent prefix. Popping the last directory
    // therefore resolves every child ID before the parent is serialized.
    while let Some((path, tree)) = directories.pop_last() {
        let id = store.write(&Object::Tree(tree))?;
        if path.is_empty() {
            return Ok(id);
        }
        let (parent, name) = split_path(&path);
        let entries = &mut directories.entry(parent.to_owned()).or_default().entries;
        if entries
            .insert(
                name.to_owned(),
                TreeEntry {
                    id,
                    mode: FileMode::Tree,
                },
            )
            .is_some()
        {
            return Err(Error::InvalidData(format!(
                "file and directory share path: {path}"
            )));
        }
    }
    unreachable!("the root directory is inserted before building the tree")
}

fn split_path(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::flatten_tree;
    use crate::index::IndexEntry;

    #[test]
    fn nested_index_round_trips_through_hierarchical_trees() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path().to_owned());
        let mut index = Index::default();
        let mut expected = BTreeMap::new();
        for (path, mode) in [
            ("README", FileMode::Regular),
            ("src/bin/app", FileMode::Executable),
            ("src/lib.rs", FileMode::Regular),
            ("src/nested/deeper/data", FileMode::Regular),
            ("src-tools/sample", FileMode::Regular),
            ("tests/app", FileMode::Regular),
        ] {
            let id = store.write(&Object::Blob(path.as_bytes().to_owned()))?;
            index.entries.insert(
                path.to_owned(),
                IndexEntry {
                    id,
                    mode,
                    mtime_secs: 10,
                    size: path.len() as u64,
                },
            );
            expected.insert(path.to_owned(), TreeEntry { id, mode });
        }
        let root = build_tree(&store, &index)?;
        let root_tree = store.read_tree(root)?;
        assert_eq!(
            root_tree
                .entries
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["README", "src", "src-tools", "tests"]
        );
        assert_eq!(root_tree.entries["src"].mode, FileMode::Tree);
        assert_eq!(flatten_tree(&store, root)?, expected);
        Ok(())
    }
}
