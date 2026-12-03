use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    io::Write,
    path::PathBuf,
};

use tempfile::{TempDir, TempPath};

use crate::{
    Error, Result,
    index::{Index, IndexEntry, validate_key},
    object::TreeEntry,
    repo::{Repository, atomic_write},
};

pub(super) fn apply<T>(
    repo: &Repository,
    removals: &BTreeMap<String, IndexEntry>,
    writes: &BTreeMap<String, (TreeEntry, Vec<u8>)>,
    index: &mut Index,
    publish: impl FnOnce() -> Result<T>,
) -> Result<T> {
    edit_worktree(repo, |edit| {
        let index_backup = edit.backup.path().join("index");
        fs::copy(repo.metadata_dir().join("index"), index_backup)?;
        edit.replace_files(removals, writes, Some(index))?;
        index.write(repo)?;
        edit.undo.push(Undo::RestoreIndex);
        publish()
    })
}

/// Install index versions in the worktree. Every backed-up file is replaced
/// at its existing path; none of its parent directories may be pruned.
pub(super) fn restore_files(
    repo: &Repository,
    removals: &BTreeMap<String, IndexEntry>,
    writes: &BTreeMap<String, (TreeEntry, Vec<u8>)>,
) -> Result<()> {
    if let Some(key) = removals.keys().find(|key| !writes.contains_key(*key)) {
        return Err(Error::InvalidData(format!(
            "missing restore contents for {key}"
        )));
    }
    if writes.is_empty() {
        return Ok(());
    }
    edit_worktree(repo, |edit| {
        edit.replace_files(removals, writes, None)
            .map_err(|error| match error {
                Error::CheckoutConflict(path) => {
                    Error::InvalidData(format!("file changed during restore at {path:?}"))
                }
                other => other,
            })
    })
}

fn edit_worktree<T>(
    repo: &Repository,
    apply: impl FnOnce(&mut WorktreeEdit<'_>) -> Result<T>,
) -> Result<T> {
    let mut edit = WorktreeEdit {
        repo,
        backup: tempfile::Builder::new()
            .prefix("worktree-")
            .tempdir_in(repo.metadata_dir())?,
        undo: Vec::new(),
    };
    apply(&mut edit).map_err(|error| edit.rollback(error))
}

fn parent_directories<'a>(keys: impl Iterator<Item = &'a String>) -> BTreeSet<&'a str> {
    keys.flat_map(|key| key.match_indices('/').map(|(pos, _)| &key[..pos]))
        .collect()
}

struct WorktreeEdit<'a> {
    repo: &'a Repository,
    backup: TempDir,
    undo: Vec<Undo>,
}

enum Undo {
    RestoreFile {
        key: String,
        backup: PathBuf,
    },
    RecreateDir {
        key: String,
        permissions: fs::Permissions,
    },
    RemoveDir(String),
    RemoveFile {
        key: String,
        installed: fs::Metadata,
    },
    RestoreIndex,
}

impl WorktreeEdit<'_> {
    fn replace_files(
        &mut self,
        removals: &BTreeMap<String, IndexEntry>,
        writes: &BTreeMap<String, (TreeEntry, Vec<u8>)>,
        mut index: Option<&mut Index>,
    ) -> Result<()> {
        let new_dirs = parent_directories(writes.keys());
        for (key, expected) in removals {
            self.backup_file(key, expected)?;
        }
        // Checkout can delete files without replacing them. Restore only
        // accepts removals covered by writes, so it has no obsolete directories.
        for dir in parent_directories(removals.keys())
            .iter()
            .rev()
            .filter(|dir| !new_dirs.contains(**dir))
        {
            self.remove_empty_dir(dir)?;
        }
        for dir in new_dirs {
            self.ensure_dir(dir)?;
        }
        for (key, (entry, bytes)) in writes {
            let file = self.install(key, entry, bytes)?;
            if let Some(index) = index.as_mut() {
                let mut installed = IndexEntry::from_metadata(entry.id, &file.metadata()?)?;
                installed.mode = entry.mode;
                index.entries.insert(key.clone(), installed);
            }
        }
        Ok(())
    }

    /// Validate all ancestor components before touching a worktree entry, also
    /// during rollback. The leaf itself may legitimately be absent.
    fn path(&self, key: &str) -> Result<PathBuf> {
        validate_key(key)?;
        if let Some((parent, _)) = key.rsplit_once('/')
            && !self
                .repo
                .working_metadata(parent)?
                .is_some_and(|m| m.is_dir())
        {
            return Err(Error::InvalidData(format!(
                "worktree update requires a directory at {parent}"
            )));
        }
        Ok(self.repo.root().join(key))
    }

    fn backup_file(&mut self, key: &str, expected: &IndexEntry) -> Result<()> {
        let path = self.path(key)?;
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(Error::InvalidData(format!(
                "worktree update expected a regular file at {key}"
            )));
        }
        let backup = self.backup.path().join("files").join(key);
        fs::create_dir_all(backup.parent().expect("validated file has a parent"))?;
        if backup.try_exists()? {
            return Err(Error::InvalidData(format!(
                "worktree backup path collision at {key:?}"
            )));
        }
        fs::rename(self.path(key)?, &backup)?;
        self.undo.push(Undo::RestoreFile {
            key: key.into(),
            backup: backup.clone(),
        });
        // Recheck the very file we moved. A replacement between the initial
        // conflict check and the rename must be restored, including a symlink.
        let meta = fs::symlink_metadata(&backup)?;
        if !meta.is_file() || !expected.matches_file(&backup, &meta)? {
            return Err(Error::CheckoutConflict(key.into()));
        }
        Ok(())
    }

    fn remove_empty_dir(&mut self, key: &str) -> Result<()> {
        let path = self.path(key)?;
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_dir() {
            return Err(Error::InvalidData(format!(
                "worktree update expected a directory at {key}"
            )));
        }
        let permissions = meta.permissions();
        match fs::remove_dir(path) {
            Ok(()) => self.undo.push(Undo::RecreateDir {
                key: key.into(),
                permissions,
            }),
            // Untracked children remain in place. A write at the same path will
            // subsequently fail its no-clobber installation.
            Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    fn ensure_dir(&mut self, key: &str) -> Result<()> {
        let path = self.path(key)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => Ok(()),
            Ok(_) => Err(Error::InvalidData(format!(
                "worktree update would overwrite {key}"
            ))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(path)?;
                self.undo.push(Undo::RemoveDir(key.into()));
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    fn install(&mut self, key: &str, entry: &TreeEntry, bytes: &[u8]) -> Result<fs::File> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let path = self.path(key)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(".rvcs-worktree-");
        #[cfg(unix)]
        builder.permissions({
            let mode = if entry.mode == crate::object::FileMode::Executable {
                0o755
            } else {
                0o644
            };
            fs::Permissions::from_mode(mode)
        });
        let mut temp = builder.tempfile_in(path.parent().expect("validated file has a parent"))?;
        temp.write_all(bytes)?;
        #[cfg(unix)]
        if entry.mode == crate::object::FileMode::Executable {
            // The umask may have removed every execute bit. Restore the
            // recorded executable flag for the owner only in that case.
            let mut perms = temp.as_file().metadata()?.permissions();
            if perms.mode() & 0o111 == 0 {
                perms.set_mode(perms.mode() | 0o100);
                temp.as_file().set_permissions(perms)?;
            }
        }
        let installed = temp.as_file().metadata()?;
        // Writing a large file can take time. Recheck its ancestors immediately
        // before installation and refuse to replace a newly occupied leaf.
        let path = self.path(key)?;
        let file = temp.persist_noclobber(path).map_err(|err| {
            if err.error.kind() == io::ErrorKind::AlreadyExists {
                Error::CheckoutConflict(key.into())
            } else {
                err.error.into()
            }
        })?;
        self.undo.push(Undo::RemoveFile {
            key: key.into(),
            installed,
        });
        Ok(file)
    }

    fn revert(&self, action: Undo) -> Result<()> {
        match action {
            Undo::RestoreFile { key, backup } => {
                let path = self.path(&key)?;
                let mut backup = TempPath::try_from_path(backup)?;
                // Retain the original for recovery if another file blocks restoration.
                backup.disable_cleanup(true);
                backup.persist_noclobber(path).map_err(|err| err.error)?;
            }
            Undo::RecreateDir { key, permissions } => {
                let path = self.path(&key)?;
                fs::create_dir(&path)?;
                fs::set_permissions(path, permissions)?;
            }
            Undo::RemoveDir(key) => {
                let path = self.path(&key)?;
                if !fs::symlink_metadata(&path)?.is_dir() {
                    return Err(Error::InvalidData(format!(
                        "directory changed during worktree update at {key}"
                    )));
                }
                fs::remove_dir(path)?;
            }
            Undo::RemoveFile { key, installed } => {
                let path = self.path(&key)?;
                let current = fs::symlink_metadata(&path)?;
                if !unchanged_file(&current, &installed)? {
                    return Err(Error::InvalidData(format!(
                        "file changed during worktree update at {key}"
                    )));
                }
                fs::remove_file(path)?;
            }
            Undo::RestoreIndex => atomic_write(
                &self.repo.metadata_dir().join("index"),
                &fs::read(self.backup.path().join("index"))?,
            )?,
        }
        Ok(())
    }

    fn rollback(mut self, original: Error) -> Error {
        let mut errors = Vec::new();
        while let Some(action) = self.undo.pop() {
            if let Err(err) = self.revert(action) {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            return original;
        }
        let backups = self.backup.keep();
        Error::RecoveryRequired(format!(
            "{original}; worktree rollback failed ({}); backup at {}",
            errors.join(", "),
            backups.display()
        ))
    }
}

fn unchanged_file(current: &fs::Metadata, installed: &fs::Metadata) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if current.dev() != installed.dev() || current.ino() != installed.ino() {
            return Ok(false);
        }
    }
    Ok(current.is_file()
        && current.len() == installed.len()
        && current.permissions() == installed.permissions()
        && current.modified()? == installed.modified()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::init;
    use crate::object::{FileMode, Object, ObjectStore};

    #[test]
    fn failed_head_update_restores_both_directory_transitions_and_raw_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let root = repo.root();
        fs::create_dir(root.join("folder"))?;
        fs::write(root.join("folder/item"), "old child")?;
        fs::write(root.join("file"), "old parent")?;
        let old_index = fs::read(repo.metadata_dir().join("index"))?;
        let old_head = fs::read(repo.metadata_dir().join("HEAD"))?;
        let id = ObjectStore::id_for(&Object::Blob(vec![1]))?;
        let entry = TreeEntry {
            id,
            mode: FileMode::Regular,
        };
        let writes = BTreeMap::from([
            ("file/child".into(), (entry, vec![1])),
            ("folder".into(), (entry, vec![1])),
        ]);
        let mut removes = BTreeMap::new();
        for key in ["file", "folder/item"] {
            let path = root.join(key);
            let id = ObjectStore::id_for(&Object::Blob(fs::read(&path)?))?;
            removes.insert(
                key.into(),
                IndexEntry::from_metadata(id, &fs::metadata(path)?)?,
            );
        }
        let err = apply(&repo, &removes, &writes, &mut Index::default(), || {
            crate::refs::switch_head(&repo, "missing-branch")
        })
        .unwrap_err();
        assert!(err.to_string().contains("unknown branch"), "{err}");
        assert_eq!(fs::read(root.join("file"))?, b"old parent");
        assert_eq!(fs::read(root.join("folder/item"))?, b"old child");
        assert_eq!(fs::read(repo.metadata_dir().join("index"))?, old_index);
        assert_eq!(fs::read(repo.metadata_dir().join("HEAD"))?, old_head);
        Ok(())
    }

    #[test]
    fn preserves_edits_made_after_checkout_preflight() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let path = repo.root().join("tracked");
        fs::write(&path, "old")?;
        let id = ObjectStore::id_for(&Object::Blob(fs::read(&path)?))?;
        let removals = BTreeMap::from([(
            "tracked".into(),
            IndexEntry::from_metadata(id, &fs::metadata(&path)?)?,
        )]);
        fs::write(&path, "new")?;
        let err = apply(
            &repo,
            &removals,
            &BTreeMap::new(),
            &mut Index::default(),
            || Ok(()),
        )
        .unwrap_err();
        assert!(matches!(err, Error::CheckoutConflict(_)));
        assert_eq!(fs::read(path)?, b"new");
        Ok(())
    }

    #[test]
    fn restore_rolls_back_installed_files_and_keeps_a_late_untracked_destination() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let root = repo.root();
        let dirty = root.join("a");
        fs::write(&dirty, b"my working edit")?;
        fs::write(root.join("z"), b"untracked file appeared")?;
        let original = fs::metadata(&dirty)?;
        let id = ObjectStore::id_for(&Object::Blob(fs::read(&dirty)?))?;
        let removals = BTreeMap::from([("a".into(), IndexEntry::from_metadata(id, &original)?)]);
        let bytes = b"from index".to_vec();
        let entry = TreeEntry {
            id: ObjectStore::id_for(&Object::Blob(bytes.clone()))?,
            mode: FileMode::Regular,
        };
        let writes = ["a", "b/child", "z"]
            .into_iter()
            .map(|path| (path.to_owned(), (entry, bytes.clone())))
            .collect();
        let index_path = repo.metadata_dir().join("index");
        let index_time = fs::metadata(&index_path)?.modified()?;
        let err = restore_files(&repo, &removals, &writes).unwrap_err();
        assert!(err.to_string().contains("changed during restore"), "{err}");
        assert_eq!(fs::read(&dirty)?, b"my working edit");
        assert_eq!(fs::metadata(&dirty)?.modified()?, original.modified()?);
        assert!(!root.join("b").exists());
        assert_eq!(fs::read(root.join("z"))?, b"untracked file appeared");
        assert!(fs::read(&index_path)?.is_empty());
        assert_eq!(fs::metadata(index_path)?.modified()?, index_time);
        Ok(())
    }
}
