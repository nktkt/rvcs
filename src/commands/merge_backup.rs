use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::{
    Error, Result,
    index::{is_metadata_name, validate_key},
    repo::{Repository, atomic_write},
};

#[derive(Deserialize, Serialize)]
struct Manifest {
    // A false value records an originally absent path.
    roots: BTreeMap<String, bool>,
    parents: BTreeMap<String, bool>,
}

fn parents(key: &str) -> impl Iterator<Item = &str> {
    key.match_indices('/').map(|(offset, _)| &key[..offset])
}

fn scopes(paths: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let mut roots = BTreeSet::new();
    for key in paths {
        validate_key(key)?;
        if !parents(key).any(|parent| paths.contains(parent)) {
            roots.insert(key.clone());
        }
    }
    Ok(roots)
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// Validate ancestors one at a time. A symlink at a root may be safely moved
// aside during abort, but following one to reach a child is never permitted.
fn reachable(repo: &Repository, key: &str) -> Result<bool> {
    for parent in parents(key) {
        match metadata(&repo.root().join(parent))? {
            Some(meta) if meta.is_dir() => {}
            None => return Ok(false),
            Some(_) => return Err(Error::MergeWouldOverwrite(parent.into())),
        }
    }
    Ok(true)
}

fn check_backup(repo: &Repository, path: &Path) -> Result<()> {
    let rel = path.strip_prefix(repo.metadata_dir()).map_err(|_| {
        Error::InvalidData("merge backup is outside the repository metadata".into())
    })?;
    if rel.as_os_str().is_empty() || !fs::symlink_metadata(repo.metadata_dir())?.is_dir() {
        return Err(Error::InvalidData("invalid merge backup directory".into()));
    }
    let mut checked = repo.metadata_dir().to_owned();
    for part in rel.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(Error::InvalidData("invalid merge backup path".into()));
        };
        checked.push(name);
        if !fs::symlink_metadata(&checked)?.is_dir() {
            return Err(Error::InvalidData("invalid merge backup directory".into()));
        }
    }
    Ok(())
}

fn read_regular(path: &Path) -> Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(Error::InvalidData(format!(
            "expected regular file at {}",
            path.display()
        )));
    }
    Ok(fs::read(path)?)
}

fn directory_attributes(path: &Path, meta: &fs::Metadata) -> Result<()> {
    #[cfg(windows)]
    let dir = {
        use std::os::windows::fs::OpenOptionsExt;
        // Open a directory with FILE_WRITE_ATTRIBUTES and FILE_FLAG_BACKUP_SEMANTICS.
        fs::OpenOptions::new()
            .access_mode(0x100)
            .custom_flags(0x0200_0000)
            .open(path)?
    };
    #[cfg(not(windows))]
    let dir = fs::File::open(path)?;
    dir.set_modified(meta.modified()?)?;
    dir.set_permissions(meta.permissions())?;
    Ok(())
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    let mut pending = vec![(source.to_owned(), destination.to_owned())];
    let mut directories = Vec::new();
    while let Some((source, destination)) = pending.pop() {
        let meta = fs::symlink_metadata(&source)?;
        if meta.is_dir() {
            fs::create_dir(&destination)?;
            for child in fs::read_dir(&source)? {
                let child = child?;
                let name = child.file_name();
                if name.to_str().is_some_and(is_metadata_name) {
                    return Err(Error::InvalidData(format!(
                        "nested repository in merge scope at {}",
                        child.path().display()
                    )));
                }
                pending.push((child.path(), destination.join(name)));
            }
            directories.push((destination, meta));
        } else if meta.is_file() {
            let mut from = fs::File::open(source)?;
            let mut to = fs::File::create_new(destination)?;
            io::copy(&mut from, &mut to)?;
            to.set_modified(meta.modified()?)?;
            to.set_permissions(meta.permissions())?;
        } else {
            return Err(Error::InvalidData(format!(
                "cannot back up symlink or special file at {}",
                source.display()
            )));
        }
    }
    // Child creation changes a directory's mtime. Restore it last.
    for (path, meta) in directories.into_iter().rev() {
        directory_attributes(&path, &meta)?;
    }
    Ok(())
}

pub(super) fn capture(repo: &Repository, backup: &Path, paths: &BTreeSet<String>) -> Result<()> {
    check_backup(repo, backup)?;
    let mut manifest = Manifest {
        roots: BTreeMap::new(),
        parents: BTreeMap::new(),
    };
    let roots = scopes(paths)?;
    let ancestors: BTreeSet<_> = roots.iter().flat_map(|key| parents(key)).collect();
    for (i, key) in ancestors.into_iter().enumerate() {
        let meta = if reachable(repo, key)? {
            metadata(&repo.root().join(key))?
        } else {
            None
        };
        if let Some(dir) = &meta {
            if !dir.is_dir() {
                return Err(Error::MergeWouldOverwrite(key.into()));
            }
            let saved = backup.join(format!("parent-{i}"));
            fs::create_dir(&saved)?;
            directory_attributes(&saved, dir)?;
        }
        manifest.parents.insert(key.into(), meta.is_some());
    }
    for (i, key) in roots.into_iter().enumerate() {
        let source = repo.root().join(&key);
        let exists = reachable(repo, &key)? && metadata(&source)?.is_some();
        if exists {
            copy_tree(&source, &backup.join(format!("root-{i}")))?;
        }
        manifest.roots.insert(key, exists);
    }
    atomic_write(
        &backup.join("original-index"),
        &read_regular(&repo.metadata_dir().join("index"))?,
    )?;
    atomic_write(&backup.join("snapshot"), &postcard::to_stdvec(&manifest)?)
}

enum Undo {
    Moved { key: String, saved: PathBuf },
    Installed { key: String, scratch: PathBuf },
    CreatedDirectory(String),
    DirectoryPermissions(String, fs::Permissions),
    RemovedDirectory(String, fs::Metadata),
    Index(Vec<u8>),
}

struct Restore<'a> {
    repo: &'a Repository,
    scratch: TempDir,
    undo: Vec<Undo>,
}

impl Restore<'_> {
    fn path(&self, key: &str) -> Result<PathBuf> {
        if !reachable(self.repo, key)? {
            return Err(Error::InvalidData(format!(
                "missing parent directory of {key}"
            )));
        }
        Ok(self.repo.root().join(key))
    }

    fn revert(&self, action: Undo) -> Result<()> {
        match action {
            Undo::Moved { key, saved } => {
                let path = self.path(&key)?;
                if metadata(&path)?.is_some() {
                    return Err(Error::MergeWouldOverwrite(key));
                }
                fs::rename(saved, path)?;
            }
            Undo::Installed { key, scratch } => fs::rename(self.path(&key)?, scratch)?,
            Undo::CreatedDirectory(key) => fs::remove_dir(self.path(&key)?)?,
            Undo::DirectoryPermissions(key, original) => {
                let path = self.path(&key)?;
                if !fs::symlink_metadata(&path)?.is_dir() {
                    return Err(Error::MergeWouldOverwrite(key));
                }
                fs::set_permissions(path, original)?;
            }
            Undo::RemovedDirectory(key, meta) => {
                let path = self.path(&key)?;
                fs::create_dir(&path)?;
                directory_attributes(&path, &meta)?;
            }
            Undo::Index(bytes) => atomic_write(&self.repo.metadata_dir().join("index"), &bytes)?,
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
            original
        } else {
            let retained = self.scratch.keep();
            Error::InvalidData(format!(
                "{original}; abort rollback failed ({}); recovery files at {}",
                errors.join(", "),
                retained.display()
            ))
        }
    }
}

pub(super) fn restore<T>(
    repo: &Repository,
    backup: &Path,
    paths: &BTreeSet<String>,
    publish: impl FnOnce() -> Result<T>,
) -> Result<T> {
    check_backup(repo, backup)?;
    let manifest: Manifest = postcard::from_bytes(&read_regular(&backup.join("snapshot"))?)?;
    let roots = scopes(paths)?;
    let ancestors: BTreeSet<_> = roots.iter().flat_map(|key| parents(key)).collect();
    if !manifest.roots.keys().eq(roots.iter())
        || !manifest
            .parents
            .keys()
            .map(String::as_str)
            .eq(ancestors.iter().copied())
    {
        return Err(Error::InvalidData(
            "merge backup paths do not match merge state".into(),
        ));
    }
    let index_path = repo.metadata_dir().join("index");
    let index_before_abort = read_regular(&index_path)?;
    let original_index = read_regular(&backup.join("original-index"))?;
    let mut edit = Restore {
        repo,
        scratch: tempfile::Builder::new()
            .prefix("abort-")
            .tempdir_in(repo.metadata_dir())?,
        undo: Vec::new(),
    };
    // Prepare independent copies before touching the working tree. The
    // persistent backup stays intact even if installation or publication fails.
    for (i, (key, exists)) in manifest.roots.iter().enumerate() {
        reachable(repo, key)?;
        if *exists {
            copy_tree(
                &backup.join(format!("root-{i}")),
                &edit.scratch.path().join(format!("new-{i}")),
            )?;
        }
    }

    let result = (|| {
        let mut recreated = Vec::new();
        for (i, (key, existed)) in manifest.parents.iter().enumerate() {
            if *existed {
                let path = edit.path(key)?;
                if metadata(&path)?.is_none() {
                    let attr = fs::symlink_metadata(backup.join(format!("parent-{i}")))?;
                    if !attr.is_dir() {
                        return Err(Error::InvalidData(
                            "invalid saved directory attributes".into(),
                        ));
                    }
                    fs::create_dir(&path)?;
                    edit.undo.push(Undo::CreatedDirectory(key.clone()));
                    recreated.push((key.clone(), attr));
                }
            }
        }

        for (i, (key, exists)) in manifest.roots.iter().enumerate() {
            if !reachable(repo, key)? && !exists {
                continue;
            }
            let path = edit.path(key)?;
            if metadata(&path)?.is_some() {
                let saved = edit.scratch.path().join(format!("old-{i}"));
                fs::rename(&path, &saved)?;
                edit.undo.push(Undo::Moved {
                    key: key.clone(),
                    saved,
                });
            }
            if *exists {
                let scratch = edit.scratch.path().join(format!("new-{i}"));
                fs::rename(&scratch, &path)?;
                edit.undo.push(Undo::Installed {
                    key: key.clone(),
                    scratch,
                });
            }
        }
        for (key, attr) in recreated.into_iter().rev() {
            let path = edit.path(&key)?;
            let current = fs::symlink_metadata(&path)?;
            if !current.is_dir() {
                return Err(Error::MergeWouldOverwrite(key));
            }
            // Rollback must be able to remove children even if the original
            // directory was read-only.
            edit.undo
                .push(Undo::DirectoryPermissions(key, current.permissions()));
            directory_attributes(&path, &attr)?;
        }
        // A shared parent may now contain unrelated files added during the
        // merge. remove_dir is atomic and only removes an empty directory.
        for (key, existed) in manifest.parents.iter().rev() {
            if *existed || !reachable(repo, key)? {
                continue;
            }
            let path = repo.root().join(key);
            if let Some(meta) = metadata(&path)?
                && meta.is_dir()
            {
                match fs::remove_dir(&path) {
                    Ok(()) => edit.undo.push(Undo::RemovedDirectory(key.clone(), meta)),
                    Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        atomic_write(&index_path, &original_index)?;
        edit.undo.push(Undo::Index(index_before_abort));
        publish()
    })();
    result.map_err(|err| edit.rollback(err))
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::commands::init;

    #[test]
    fn failed_publication_restores_resolution_and_permits_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let root = repo.root();
        fs::create_dir(root.join("tracked"))?;
        fs::write(root.join("tracked/child"), b"original")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                root.join("tracked/child"),
                fs::Permissions::from_mode(0o751),
            )?;
        }
        fs::File::options()
            .write(true)
            .open(root.join("tracked/child"))?
            .set_modified(UNIX_EPOCH)?;
        let paths = ["tracked", "tracked/child", "added/one", "empty/deep/two"]
            .map(String::from)
            .into();
        let backup = tempfile::tempdir_in(repo.metadata_dir())?;
        capture(&repo, backup.path(), &paths)?;

        fs::remove_dir_all(root.join("tracked"))?;
        fs::write(root.join("tracked"), b"resolution")?;
        fs::create_dir(root.join("added"))?;
        fs::write(root.join("added/one"), b"merged")?;
        fs::write(root.join("added/unrelated"), b"keep")?;
        fs::create_dir_all(root.join("empty/deep"))?;
        fs::write(root.join("empty/deep/two"), b"new")?;
        let index = repo.metadata_dir().join("index");
        fs::write(&index, b"resolved index")?;

        let failed = restore(&repo, backup.path(), &paths, || -> Result<()> {
            Err(Error::InvalidData("publication failed".into()))
        });
        assert!(failed.is_err());
        assert_eq!(fs::read(root.join("tracked"))?, b"resolution");
        assert_eq!(fs::read(root.join("added/one"))?, b"merged");
        assert_eq!(fs::read(root.join("empty/deep/two"))?, b"new");
        assert_eq!(fs::read(&index)?, b"resolved index");

        restore(&repo, backup.path(), &paths, || Ok(()))?;
        assert_eq!(fs::read(root.join("tracked/child"))?, b"original");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(root.join("tracked/child"))?
                    .permissions()
                    .mode()
                    & 0o777,
                0o751
            );
        }
        assert_eq!(
            fs::metadata(root.join("tracked/child"))?.modified()?,
            UNIX_EPOCH
        );
        assert_eq!(fs::read(root.join("added/unrelated"))?, b"keep");
        assert!(!root.join("empty").exists());
        assert!(!root.join("added/one").exists());
        assert!(fs::read(index)?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_ancestor_before_restoring_any_path() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let paths = ["first", "sub/file"].map(String::from).into();
        fs::create_dir(repo.root().join("sub"))?;
        fs::write(repo.root().join("sub/file"), b"initial")?;
        let backup = tempfile::tempdir_in(repo.metadata_dir())?;
        capture(&repo, backup.path(), &paths)?;
        let elsewhere = tempfile::tempdir()?;
        fs::write(repo.root().join("first"), "resolution")?;
        fs::remove_dir_all(repo.root().join("sub"))?;
        symlink(elsewhere.path(), repo.root().join("sub"))?;
        assert!(restore(&repo, backup.path(), &paths, || Ok(())).is_err());
        assert_eq!(fs::read(repo.root().join("first"))?, b"resolution");
        assert!(!elsewhere.path().join("file").exists());
        Ok(())
    }
}
