use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use crate::{
    Error, Result,
    index::{Index, IndexEntry, is_metadata_name, validate_key},
    object::Object,
    repo::{Repository, atomic_write},
};

use super::merge_state::{MergeState, in_scopes};

pub fn run(repo: &Repository, cwd: &Path, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Err(Error::InvalidData("add requires a path".into()));
    }
    let _lock = repo.lock()?;
    let mut index = Index::read(repo)?;
    let merge = MergeState::load(repo)?;
    if let Some(state) = &merge {
        state.ensure_editable(repo)?;
    }
    let empty = BTreeSet::new();
    let unresolved = merge.as_ref().map_or(&empty, |state| &state.unresolved);
    let mut scopes = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let mut candidates = BTreeSet::new();

    for path in paths {
        let key = repo.relative_path(cwd, path)?;
        if key.split('/').any(is_metadata_name) {
            continue;
        }
        if !key.is_empty() {
            validate_key(&key)?;
        }
        match repo.working_metadata(&key)? {
            Some(meta) if meta.is_dir() => {
                directories.insert(repo.root().join(&key));
            }
            Some(meta) if meta.is_file() => {
                candidates.insert(key.clone());
            }
            None if !index
                .entries
                .keys()
                .chain(unresolved)
                .any(|tracked| in_scope(tracked, &key)) =>
            {
                return Err(Error::InvalidData(format!(
                    "path does not match a tracked file: {key}"
                )));
            }
            _ => {}
        }
        scopes.insert(key);
    }

    if !directories.is_empty() {
        repo.collect_files(directories, &mut candidates)?;
    }
    // Tracked files still participate if a later ignore rule hides them or if they disappeared.
    candidates.extend(
        index
            .entries
            .keys()
            .chain(unresolved)
            .filter(|key| scopes.iter().any(|scope| in_scope(key, scope)))
            .cloned(),
    );
    for key in candidates {
        if let Some(meta) = repo.working_file(&key)? {
            // A resolution may be edited and staged several times before continue.
            let resolving = merge
                .as_ref()
                .is_some_and(|state| in_scopes(&state.affected, &key));
            stage_file(repo, &mut index, key, meta, resolving)?;
        } else {
            index.entries.remove(&key);
        }
    }
    let Some(mut state) = merge else {
        return index.write(repo);
    };
    let before = state.unresolved.len();
    state
        .unresolved
        .retain(|key| !scopes.iter().any(|scope| in_scope(key, scope)));
    if state.unresolved.len() == before {
        return index.write(repo);
    }

    // Publish a resolution only after the corresponding index bytes are in
    // place. Retaining the original bytes also preserves an empty initial index.
    let path = repo.metadata_dir().join("index");
    let original = fs::read(&path)?;
    index.write(repo)?;
    if let Err(err) = state.save(repo) {
        atomic_write(&path, &original).map_err(|rollback| {
            Error::InvalidData(format!("{err}; failed to restore index: {rollback}"))
        })?;
        return Err(err);
    }
    Ok(())
}

fn in_scope(key: &str, scope: &str) -> bool {
    Path::new(key).starts_with(scope)
}

fn stage_file(
    repo: &Repository,
    index: &mut Index,
    key: String,
    meta: fs::Metadata,
    resolving: bool,
) -> Result<()> {
    if !resolving
        && let Some(old) = index.entries.get(&key)
        && *old == IndexEntry::from_metadata(old.id, &meta)?
    {
        return Ok(());
    }
    let id = repo
        .store()
        .write(&Object::Blob(fs::read(repo.root().join(&key))?))?;
    // Explicitly adding a child replaces any formerly tracked file at an ancestor.
    for (separator, _) in key.match_indices('/') {
        index.entries.remove(&key[..separator]);
    }
    index
        .entries
        .insert(key, IndexEntry::from_metadata(id, &meta)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::init;

    #[test]
    fn adding_children_and_replacements_clears_obsolete_index_entries() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init::run(dir.path()).unwrap();
        let root = repo.root();
        let replaced = root.join("docs");
        fs::write(&replaced, "a file").unwrap();
        run(&repo, root, &["docs".into()]).unwrap();

        fs::remove_file(&replaced).unwrap();
        fs::create_dir(&replaced).unwrap();
        fs::write(replaced.join("entry"), "a child").unwrap();
        run(&repo, root, &["docs/entry".into()]).unwrap();
        let files: Vec<_> = Index::read(&repo).unwrap().entries.into_keys().collect();
        assert_eq!(files, ["docs/entry"]);

        fs::remove_dir_all(&replaced).unwrap();
        fs::write(&replaced, "a single file again").unwrap();
        run(&repo, root, &["docs".into()]).unwrap();
        let files: Vec<_> = Index::read(&repo).unwrap().entries.into_keys().collect();
        assert_eq!(files, ["docs"]);
    }

    #[test]
    fn scoped_walk_respects_parent_and_nested_ignore_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = init::run(dir.path()).unwrap();
        let root = repo.root();
        fs::create_dir_all(root.join("sub/nested/.rvcs")).unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
        fs::write(root.join("sub/.rvcsignore"), "local.*\n").unwrap();
        for key in ["keep", "omit.tmp", "local.log", ".rvcs/secret", ".visible"] {
            fs::write(root.join("sub/nested").join(key), key).unwrap();
        }
        run(
            &repo,
            &root.join("sub"),
            &["nested".into(), "../.rvcs/HEAD".into()],
        )
        .unwrap();
        let files: Vec<_> = Index::read(&repo).unwrap().entries.into_keys().collect();
        assert_eq!(files, ["sub/nested/.visible", "sub/nested/keep"]);
    }

    #[test]
    fn staging_conflicted_children_rehashes_but_only_the_full_scope_resolves() -> Result<()> {
        use crate::commands::{branch, checkout, commit, merge, status};

        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let root = repo.root();
        let shape = root.join("shape");
        commit::run(&repo, "base")?;
        branch::run(&repo, Some("topic"))?;
        checkout::run(&repo, "topic")?;
        fs::write(&shape, b"regular file")?;
        run(&repo, root, &["shape".into()])?;
        commit::run(&repo, "theirs")?;
        checkout::run(&repo, "main")?;
        fs::create_dir(&shape)?;
        let child = shape.join("child");
        fs::write(&child, b"one")?;
        run(&repo, root, &["shape".into()])?;
        commit::run(&repo, "ours")?;
        assert!(merge::run(&repo, "topic").is_err());

        let modified = fs::metadata(&child)?.modified()?;
        fs::write(&child, b"two")?;
        fs::File::options()
            .write(true)
            .open(&child)?
            .set_modified(modified)?;
        assert_eq!(status::run(&repo)?, "Unmerged paths:\n  shape\n");
        run(&repo, root, &["shape/child".into()])?;
        let id = Index::read(&repo)?.entries["shape/child"].id;
        assert_eq!(repo.store().read_blob(id)?, b"two");
        assert_eq!(status::run(&repo)?, "Unmerged paths:\n  shape\n");
        run(&repo, root, &[".".into()])?;
        let output = status::run(&repo)?;
        assert!(output.contains("rvcs merge --continue"));
        assert!(!output.contains("Unmerged paths"));
        fs::write(&child, b"six")?;
        fs::File::options()
            .write(true)
            .open(&child)?
            .set_modified(modified)?;
        run(&repo, root, &["shape/child".into()])?;
        let id = Index::read(&repo)?.entries["shape/child"].id;
        assert_eq!(repo.store().read_blob(id)?, b"six");
        Ok(())
    }
}
