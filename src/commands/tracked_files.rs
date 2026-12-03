use std::fs::File;

use super::status_cache::StatusCache;
use crate::{Result, index::IndexEntry, repo::Repository};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    rustix::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        fs::{AtFlags, CWD, FileType, Mode, OFlags, openat, statat},
        io::Errno,
    },
    std::{io, path::Path},
};

/// A scan visits sorted, validated index keys. Reuse a directory descriptor for
/// consecutive siblings, and drop it when the scan moves to another parent.
pub(super) struct TrackedFiles<'a> {
    repo: &'a Repository,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    cursor: Option<DirectoryCursor>,
    pub(super) parent_opens: usize,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct DirectoryCursor {
    root: OwnedFd,
    parent_key: String,
    parent: Option<OwnedFd>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_directory(parent: impl AsFd, path: &Path) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    #[cfg(target_os = "linux")]
    let search = OFlags::PATH;
    #[cfg(target_os = "macos")]
    let search = OFlags::from_bits_retain(libc::O_SEARCH as _);
    openat(parent, path, flags | search, Mode::empty())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unsupported_search(err: Errno) -> bool {
    [Errno::INVAL, Errno::OPNOTSUPP, Errno::NOTSUP].contains(&err)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn missing_or_obstructed(err: Errno) -> bool {
    matches!(err, Errno::NOENT | Errno::NOTDIR | Errno::LOOP)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl DirectoryCursor {
    fn directory(
        &mut self,
        key: &str,
        attempts: &mut usize,
    ) -> rustix::io::Result<Option<BorrowedFd<'_>>> {
        if key.is_empty() {
            self.parent_key.clear();
            self.parent = None;
            return Ok(Some(self.root.as_fd()));
        }
        if self.parent_key != key {
            let mut current = None;
            for component in key.split('/') {
                let previous = current.as_ref().unwrap_or(&self.root);
                *attempts += 1;
                match open_directory(previous, Path::new(component)) {
                    Ok(dir) => current = Some(dir),
                    Err(err) if missing_or_obstructed(err) => {
                        current = None;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
            self.parent_key.clear();
            self.parent_key.push_str(key);
            self.parent = current;
        }
        Ok(self.parent.as_ref().map(AsFd::as_fd))
    }
}

impl<'a> TrackedFiles<'a> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn new(repo: &'a Repository) -> Result<Self> {
        Self::from_root(repo, open_directory(CWD, repo.root()))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn from_root(repo: &'a Repository, root: rustix::io::Result<OwnedFd>) -> Result<Self> {
        let cursor = match root {
            Ok(root) => Some(DirectoryCursor {
                root,
                parent_key: String::new(),
                parent: None,
            }),
            Err(err) if unsupported_search(err) => None,
            Err(err) => return Err(io::Error::from(err).into()),
        };
        Ok(Self {
            repo,
            parent_opens: usize::from(cursor.is_some()),
            cursor,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn new(repo: &'a Repository) -> Result<Self> {
        Ok(Self {
            repo,
            parent_opens: 0,
        })
    }

    pub(super) fn change(
        &mut self,
        path: &str,
        entry: &IndexEntry,
        cache: &mut StatusCache,
        content_reads: &mut usize,
    ) -> Result<Option<&'static str>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(cursor) = &mut self.cursor {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            match cursor.directory(parent, &mut self.parent_opens) {
                Ok(Some(dir)) => {
                    return anchored_change(dir, name, path, entry, cache, content_reads);
                }
                Ok(None) => return Ok(Some("deleted")),
                // A directory can live on a different filesystem from the root.
                // Switch once, including for the current file, and preserve access
                // through directories on which the caller has only search permission.
                Err(err) if unsupported_search(err) => {
                    self.cursor = None;
                    self.parent_opens = 0;
                }
                Err(err) => return Err(io::Error::from(err).into()),
            }
        }
        let Some(meta) = self.repo.working_file(path)? else {
            return Ok(Some("deleted"));
        };
        if !entry.matches_size_and_mode(&meta) {
            return Ok(Some("modified"));
        }
        if cache.matches(path, entry, &meta) {
            return Ok(None);
        }
        compare_open_file(
            File::open(self.repo.root().join(path))?,
            path,
            entry,
            cache,
            content_reads,
        )
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn anchored_change(
    dir: BorrowedFd<'_>,
    name: &str,
    path: &str,
    entry: &IndexEntry,
    cache: &mut StatusCache,
    content_reads: &mut usize,
) -> Result<Option<&'static str>> {
    let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(err) if missing_or_obstructed(err) => return Ok(Some("deleted")),
        Err(err) => return Err(io::Error::from(err).into()),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Ok(Some("deleted"));
    }
    if stat.st_size as u64 != entry.size
        || crate::object::FileMode::from_unix_mode(stat.st_mode) != entry.mode
    {
        return Ok(Some("modified"));
    }
    if cache.matches_stat(path, entry, &stat) {
        return Ok(None);
    }
    // A replacement between stat and open cannot redirect a read through a
    // symlink or block status by substituting a FIFO.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(err) if missing_or_obstructed(err) => return Ok(Some("deleted")),
        Err(err) => return Err(io::Error::from(err).into()),
    };
    compare_open_file(File::from(fd), path, entry, cache, content_reads)
}

fn compare_open_file(
    file: File,
    path: &str,
    entry: &IndexEntry,
    cache: &mut StatusCache,
    content_reads: &mut usize,
) -> Result<Option<&'static str>> {
    let before = file.metadata()?;
    if !before.is_file() {
        return Ok(Some("deleted"));
    }
    if !entry.matches_size_and_mode(&before) {
        return Ok(Some("modified"));
    }
    let same = entry.matches_contents(&file)?;
    *content_reads += 1;
    if same {
        cache.record(path, entry, &before, &file.metadata()?);
    }
    Ok((!same).then_some("modified"))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::{
        commands::init,
        object::{Object, ObjectStore},
    };
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn siblings_share_a_pinned_parent_and_a_new_scan_observes_its_replacement() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = init::run(tmp.path())?;
        let parent = repo.root().join("deep/dir");
        fs::create_dir_all(&parent)?;
        fs::write(parent.join("a"), "base")?;
        fs::write(parent.join("b"), "base")?;
        let id = ObjectStore::id_for(&Object::Blob(b"base".to_vec()))?;
        let entry = IndexEntry::from_metadata(id, &fs::metadata(parent.join("a"))?)?;
        let mut cache = StatusCache::load(&repo);
        let mut reads = 0;
        let mut scan = TrackedFiles::new(&repo)?;
        assert_eq!(
            scan.change("deep/dir/a", &entry, &mut cache, &mut reads)?,
            None
        );
        let opens = scan.parent_opens;
        if opens == 0 {
            return Ok(()); // This filesystem uses the portable scan.
        }

        let other = tempfile::tempdir()?;
        fs::create_dir(other.path().join("dir"))?;
        fs::write(other.path().join("dir/b"), "diff")?;
        fs::rename(repo.root().join("deep"), repo.root().join("saved"))?;
        symlink(other.path(), repo.root().join("deep"))?;
        assert_eq!(
            scan.change("deep/dir/b", &entry, &mut cache, &mut reads)?,
            None
        );
        assert_eq!(scan.parent_opens, opens);
        assert_eq!(reads, 2);

        let mut fresh = TrackedFiles::new(&repo)?;
        assert_eq!(
            fresh.change("deep/dir/b", &entry, &mut cache, &mut reads)?,
            Some("deleted")
        );
        assert_eq!(reads, 2);
        Ok(())
    }

    #[test]
    fn search_only_parent_allows_regular_files_and_rejects_leaf_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = init::run(tmp.path())?;
        let parent = repo.root().join("search");
        fs::create_dir(&parent)?;
        fs::write(parent.join("file"), b"test")?;
        symlink("file", parent.join("link"))?;
        let entry = IndexEntry::from_metadata(
            ObjectStore::id_for(&Object::Blob(b"test".to_vec()))?,
            &fs::metadata(parent.join("file"))?,
        )?;
        let mut cache = StatusCache::load(&repo);
        let mut scan = TrackedFiles::new(&repo)?;
        let mut fallback = TrackedFiles::from_root(&repo, Err(Errno::OPNOTSUPP))?;
        let mut fallback_cache = StatusCache::load(&repo);
        let mut reads = 0;
        let mut fallback_reads = 0;
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o111))?;
        let file = scan.change("search/file", &entry, &mut cache, &mut reads);
        let link = scan.change("search/link", &entry, &mut cache, &mut reads);
        let fallback_file = fallback.change(
            "search/file",
            &entry,
            &mut fallback_cache,
            &mut fallback_reads,
        );
        let fallback_link = fallback.change(
            "search/link",
            &entry,
            &mut fallback_cache,
            &mut fallback_reads,
        );
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
        assert_eq!(fallback_file?, None);
        assert_eq!(fallback_link?, Some("deleted"));
        assert_eq!(fallback.parent_opens, 0);
        assert_eq!(fallback_reads, 1);
        assert_eq!(file?, None);
        assert_eq!(link?, Some("deleted"));
        assert_eq!(reads, 1);
        Ok(())
    }
}
