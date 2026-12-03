use std::{
    borrow::Cow,
    collections::BTreeSet,
    fs::{self, File, Metadata},
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

use ignore::WalkBuilder;
use tempfile::NamedTempFile;

use crate::{
    Error, Result,
    index::{is_metadata_name, validate_key},
    object::ObjectStore,
};

#[derive(Clone, Debug)]
pub struct Repository {
    root: PathBuf,
    metadata: PathBuf,
}

impl Repository {
    pub fn discover(start: &Path) -> Result<Self> {
        let start = start.canonicalize()?;
        for root in start.ancestors() {
            let metadata = root.join(".rvcs");
            match fs::symlink_metadata(&metadata) {
                Ok(info) if info.is_dir() => {
                    return Ok(Self {
                        root: root.into(),
                        metadata,
                    });
                }
                Ok(_) => {
                    return Err(Error::InvalidData(format!(
                        "not a repository directory: {}",
                        metadata.display()
                    )));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(Error::NotRepository(start))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn metadata_dir(&self) -> &Path {
        &self.metadata
    }

    pub fn store(&self) -> ObjectStore {
        ObjectStore::new(self.metadata.join("objects"))
    }

    /// Serialize index/ref transactions on a stable inode. The OS releases the
    /// lock when the handle is dropped, including when a process exits.
    pub(crate) fn lock(&self) -> Result<File> {
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.metadata.join("lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    /// Resolve a command-line path against its caller, retaining a key for a
    /// tracked file even after the file or an enclosing directory was removed.
    pub fn relative_path(&self, cwd: &Path, path: &Path) -> Result<String> {
        let absolute = cwd.canonicalize()?.join(path);
        // Keep in-tree symlinks recognizable to the walker. For '..' use
        // filesystem semantics, since the preceding component may be a link.
        let lexical = absolute
            .strip_prefix(&self.root)
            .ok()
            .filter(|rel| !rel.components().any(|c| c == Component::ParentDir))
            .map(slash_key)
            .transpose()?;
        if let Some(key) = &lexical
            && key.split('/').any(is_metadata_name)
        {
            return Ok(key.clone());
        }
        let physical = resolve_missing(&absolute)?;
        let resolved = physical
            .strip_prefix(&self.root)
            .map_err(|_| Error::OutsideRepository(path.into()))?;
        match lexical {
            Some(key) => Ok(key),
            None => slash_key(resolved),
        }
    }

    /// Resolve an index path lexically. A working file or directory may have
    /// been deleted or replaced with a symlink since it was staged.
    pub(crate) fn index_path(&self, cwd: &Path, path: &Path) -> Result<String> {
        if path.as_os_str().is_empty() {
            return Err(Error::InvalidData("empty restore path".into()));
        }
        let absolute = cwd.canonicalize()?.join(path);
        let relative = match absolute.strip_prefix(&self.root) {
            Ok(relative) => relative,
            Err(_) => {
                // Find the outermost spelling of the root (e.g. /var on macOS).
                // A symlink inside it must still name its own index entry.
                let alias = absolute
                    .ancestors()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .find(|ancestor| ancestor.canonicalize().is_ok_and(|p| p == self.root))
                    .ok_or_else(|| Error::OutsideRepository(path.into()))?;
                absolute.strip_prefix(alias).expect("ancestor is a prefix")
            }
        };
        let mut normalized = PathBuf::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => normalized.push(name),
                Component::CurDir => {}
                Component::ParentDir if normalized.pop() => {}
                _ => return Err(Error::OutsideRepository(path.into())),
            }
        }
        let key = slash_key(&normalized)?;
        if !key.is_empty() {
            validate_key(&key)?;
        }
        Ok(key)
    }

    pub(crate) fn collect_files(
        &self,
        directories: BTreeSet<PathBuf>,
        files: &mut BTreeSet<String>,
    ) -> Result<()> {
        let walk = self.worktree_walk(move |entry| {
            directories
                .iter()
                .any(|dir| entry.path().starts_with(dir) || dir.starts_with(entry.path()))
        });
        for entry in walk {
            let entry = entry?;
            if let Some(error) = entry.error() {
                return Err(error.clone().into());
            }
            if entry.file_type().is_some_and(|ty| ty.is_file()) {
                files.insert(self.relative_path(self.root(), entry.path())?);
            }
        }
        Ok(())
    }

    /// Start at the repository root so ignore rules above a selected directory are honored.
    pub(crate) fn worktree_walk(
        &self,
        include: impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static,
    ) -> ignore::Walk {
        WalkBuilder::new(self.root())
            .standard_filters(false)
            .git_ignore(true)
            .require_git(false)
            .add_custom_ignore_filename(".rvcsignore")
            .follow_links(false)
            .filter_entry(move |entry| {
                entry.depth() == 0
                    || (!entry.file_name().to_str().is_some_and(is_metadata_name) && include(entry))
            })
            .build()
    }

    /// The no-follow walker already supplies rooted paths. A status lookup
    /// needs only the index key, so it can avoid resolving each file on disk.
    pub(crate) fn walked_key<'a>(&self, path: &'a Path) -> Result<Cow<'a, str>> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| Error::OutsideRepository(path.into()))?;
        #[cfg(unix)]
        {
            relative.to_str().map(Cow::Borrowed).ok_or_else(|| {
                Error::InvalidData(format!("path is not UTF-8: {}", relative.display()))
            })
        }
        #[cfg(not(unix))]
        {
            slash_key(relative).map(Cow::Owned)
        }
    }

    /// Inspect each component without traversing symlinks. A directory or a
    /// symlink replacing a tracked ancestor can hide an entire tracked subtree.
    pub(crate) fn working_metadata(&self, key: &str) -> Result<Option<Metadata>> {
        match self.inspect_working_path(key) {
            Err(Error::WorktreeObstruction(_)) => Ok(None),
            result => result,
        }
    }

    /// For worktree writes, distinguish a missing path from a symlink or a
    /// non-directory ancestor that would have to be overwritten.
    pub(crate) fn inspect_working_path(&self, key: &str) -> Result<Option<Metadata>> {
        if key.is_empty() {
            return Ok(Some(fs::metadata(&self.root)?));
        }
        validate_key(key)?;
        let mut path = self.root.clone();
        let mut components = key.split('/').peekable();
        while let Some(component) = components.next() {
            path.push(component);
            match fs::symlink_metadata(&path) {
                Ok(info) if info.is_symlink() => return Err(Error::WorktreeObstruction(path)),
                Ok(info) if components.peek().is_none() => return Ok(Some(info)),
                Ok(info) if !info.is_dir() => return Err(Error::WorktreeObstruction(path)),
                Ok(_) => {}
                Err(e) if missing(&e) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
        unreachable!("nonempty validated path has a component")
    }

    pub(crate) fn working_file(&self, key: &str) -> Result<Option<Metadata>> {
        Ok(self.working_metadata(key)?.filter(Metadata::is_file))
    }
}

fn missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn resolve_missing(path: &Path) -> Result<PathBuf> {
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(mut resolved) => {
                for part in path
                    .strip_prefix(ancestor)
                    .expect("ancestor is a prefix")
                    .components()
                {
                    match part {
                        Component::Normal(name) => resolved.push(name),
                        Component::ParentDir => {
                            resolved.pop();
                        }
                        _ => {}
                    }
                }
                return Ok(resolved);
            }
            Err(e) if missing(&e) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::InvalidData(format!(
        "cannot resolve {}",
        path.display()
    )))
}

fn slash_key(relative: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(Error::InvalidData(format!(
                "invalid relative path: {}",
                relative.display()
            )));
        };
        parts.push(name.to_str().ok_or_else(|| {
            Error::InvalidData(format!("path is not UTF-8: {}", relative.display()))
        })?);
    }
    Ok(parts.join("/"))
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().expect("repository file has a parent"))?;
    temp.write_all(bytes)?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}
