use std::{collections::BTreeMap, fs, path::Path};

use serde::{Deserialize, Serialize};

use super::cache_file;
use crate::{
    index::{Index, IndexEntry},
    object::{FileMode, ObjectId},
    repo::Repository,
};

const FILE_NAME: &str = "status-cache";
const MAGIC: &[u8] = b"rvcs-status\x01";
type Entries = BTreeMap<String, Verified>;

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
struct FileStamp {
    device: u64,
    inode: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    #[cfg(unix)]
    fn from_metadata(meta: &fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        if !meta.is_file() {
            return None;
        }
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
        .validated()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[allow(
        clippy::unnecessary_cast,
        reason = "stat field widths and signedness vary across Unix ABIs"
    )]
    fn from_stat(stat: &rustix::fs::Stat) -> Option<Self> {
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile
            || stat.st_size < 0
        {
            return None;
        }
        Self {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            size: stat.st_size as u64,
            mtime: stat.st_mtime as i64,
            mtime_nsec: stat.st_mtime_nsec as i64,
            ctime: stat.st_ctime as i64,
            ctime_nsec: stat.st_ctime_nsec as i64,
        }
        .validated()
    }

    #[cfg(unix)]
    fn validated(self) -> Option<Self> {
        (self.inode != 0
            && (0..1_000_000_000).contains(&self.ctime_nsec)
            && (0..1_000_000_000).contains(&self.mtime_nsec))
        .then_some(self)
    }

    #[cfg(not(unix))]
    fn from_metadata(_: &fs::Metadata) -> Option<Self> {
        None
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
struct Verified {
    id: ObjectId,
    mode: FileMode,
    file: FileStamp,
}

pub(super) struct StatusCache {
    entries: Entries,
    index_stamp: Option<FileStamp>,
    scan_second: i64,
    changed: bool,
}

impl StatusCache {
    pub(super) fn load(repo: &Repository) -> Self {
        let scan_second = jiff::Timestamp::now().as_second();
        let index_stamp = Self::index_stamp(repo);
        let entries = index_stamp
            .and_then(|_| load_entries(&repo.metadata_dir().join(FILE_NAME)))
            .unwrap_or_default();
        Self {
            entries,
            index_stamp,
            scan_second,
            changed: false,
        }
    }

    fn index_stamp(repo: &Repository) -> Option<FileStamp> {
        FileStamp::from_metadata(&fs::symlink_metadata(repo.metadata_dir().join("index")).ok()?)
    }

    fn candidate(&self, entry: &IndexEntry, file: FileStamp, mode: FileMode) -> Option<Verified> {
        let published = self.index_stamp?.mtime;
        // A whole-second ctime may come from a coarse/emulated clock. Also
        // avoid the scan's current tick and the index's publication tick.
        if file.ctime <= 0
            || file.ctime_nsec == 0
            || file.ctime >= self.scan_second
            || file.mtime >= published
            || file.size != entry.size
            || mode != entry.mode
        {
            return None;
        }
        Some(Verified {
            id: entry.id,
            mode: entry.mode,
            file,
        })
    }

    fn candidate_from_metadata(&self, entry: &IndexEntry, meta: &fs::Metadata) -> Option<Verified> {
        self.candidate(
            entry,
            FileStamp::from_metadata(meta)?,
            FileMode::from_metadata(meta),
        )
    }

    pub(super) fn matches(&self, key: &str, entry: &IndexEntry, meta: &fs::Metadata) -> bool {
        self.entries.get(key).is_some_and(|cached| {
            self.candidate_from_metadata(entry, meta).as_ref() == Some(cached)
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn matches_stat(
        &self,
        key: &str,
        entry: &IndexEntry,
        stat: &rustix::fs::Stat,
    ) -> bool {
        let Some(cached) = self.entries.get(key) else {
            return false;
        };
        let Some(file) = FileStamp::from_stat(stat) else {
            return false;
        };
        let mode = FileMode::from_unix_mode(stat.st_mode);
        self.candidate(entry, file, mode).as_ref() == Some(cached)
    }

    /// Called only after the bytes read from this same open file matched the
    /// indexed blob. Never infer the verified ID from the add stat cache.
    pub(super) fn record(
        &mut self,
        key: &str,
        entry: &IndexEntry,
        before: &fs::Metadata,
        after: &fs::Metadata,
    ) {
        let Some(verified) = self.candidate_from_metadata(entry, before) else {
            return;
        };
        if self.candidate_from_metadata(entry, after) == Some(verified)
            && self.entries.get(key) != Some(&verified)
        {
            self.entries.insert(key.to_owned(), verified);
            self.changed = true;
        }
    }

    pub(super) fn finish(mut self, repo: &Repository, index: &Index) {
        // Hits are always checked against the current ID, mode and file stat.
        // Defer stale-key cleanup until a save, or until the cache outgrows
        // the index. An unchanged warm scan needs no second walk of the maps.
        if self.index_stamp.is_none()
            || (!self.changed && self.entries.len() <= index.entries.len())
        {
            return;
        }
        let mut indexed = index.entries.iter().peekable();
        self.entries.retain(|key, value| {
            // BTreeMap::retain visits keys in order, so each index key is
            // advanced over at most once during pruning.
            while indexed.next_if(|(path, _)| *path < key).is_some() {}
            indexed
                .next_if(|(path, _)| *path == key)
                .is_some_and(|(_, entry)| {
                    value.id == entry.id
                        && value.mode == entry.mode
                        && value.file.size == entry.size
                })
        });
        // An overlapping status can publish another verified map; every hit is
        // checked against the current index entry and file stamp independently.
        if Self::index_stamp(repo) != self.index_stamp {
            return;
        }
        let path = repo.metadata_dir().join(FILE_NAME);
        cache_file::write(&path, MAGIC, &[], &self.entries);
    }
}

fn load_entries(path: &Path) -> Option<Entries> {
    cache_file::read(path, MAGIC, &[])
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{Result, commands::init, object::Object};

    #[test]
    fn saves_only_stable_verified_entries_and_rejects_corrupt_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let work = repo.root().join("tracked");
        fs::write(&work, "data")?;
        fs::File::options()
            .write(true)
            .open(&work)?
            .set_modified(std::time::UNIX_EPOCH)?;
        let meta = fs::metadata(&work)?;
        let id = repo.store().write(&Object::Blob(fs::read(&work)?))?;
        let entry = IndexEntry::from_metadata(id, &meta)?;
        let index = Index {
            entries: BTreeMap::from([("tracked".into(), entry.clone())]),
        };
        index.write(&repo)?;
        let mut cache = StatusCache::load(&repo);
        let stamp = FileStamp::from_metadata(&meta).expect("regular Unix file");
        // Supply fixed scan times to exercise both sides of the clock boundary.
        cache.scan_second = stamp.ctime;
        cache.record("tracked", &entry, &meta, &meta);
        assert!(!cache.matches("tracked", &entry, &meta));
        cache.scan_second = stamp.ctime + 1;
        let publication = cache.index_stamp;
        cache.index_stamp.as_mut().unwrap().mtime = stamp.mtime;
        cache.record("tracked", &entry, &meta, &meta);
        assert!(!cache.matches("tracked", &entry, &meta));
        cache.index_stamp = publication;
        let other = fs::metadata(repo.metadata_dir().join("index"))?;
        cache.record("tracked", &entry, &meta, &other);
        assert!(!cache.matches("tracked", &entry, &meta));
        cache.record("tracked", &entry, &meta, &meta);
        if stamp.ctime_nsec == 0 {
            assert!(!cache.matches("tracked", &entry, &meta));
            return Ok(());
        }
        assert!(cache.matches("tracked", &entry, &meta));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use rustix::fs::{AtFlags, CWD, statat};
            let mut stat =
                statat(CWD, &work, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
            assert!(cache.matches_stat("tracked", &entry, &stat));
            stat.st_mode ^= 0o111;
            assert!(!cache.matches_stat("tracked", &entry, &stat));
            stat.st_mode ^= 0o111;
            stat.st_ctime_nsec ^= 1;
            assert!(!cache.matches_stat("tracked", &entry, &stat));
            let directory = statat(CWD, repo.root(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(std::io::Error::from)?;
            assert!(!cache.matches_stat("tracked", &entry, &directory));
        }
        let revised = IndexEntry {
            id: ObjectId([1; 32]),
            ..entry.clone()
        };
        assert!(!cache.matches("tracked", &revised, &meta));
        cache.finish(&repo, &index);
        let path = repo.metadata_dir().join(FILE_NAME);
        let saved = FileStamp::from_metadata(&fs::metadata(&path)?);
        let mut warm = StatusCache::load(&repo);
        warm.scan_second = stamp.ctime + 1;
        assert!(warm.matches("tracked", &entry, &meta));
        warm.finish(&repo, &index);
        assert!(saved == FileStamp::from_metadata(&fs::metadata(&path)?));

        let mut bytes = fs::read(&path)?;
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, bytes)?;
        let mut rebuilt = StatusCache::load(&repo);
        rebuilt.scan_second = stamp.ctime + 1;
        assert!(!rebuilt.matches("tracked", &entry, &meta));
        rebuilt.record("tracked", &entry, &meta, &meta);
        // A competing index publication supersedes this scan's writeback.
        index.write(&repo)?;
        rebuilt.finish(&repo, &index);
        assert!(load_entries(&path).is_none());
        let mut rebuilt = StatusCache::load(&repo);
        rebuilt.scan_second = stamp.ctime + 1;
        rebuilt.record("tracked", &entry, &meta, &meta);
        rebuilt.finish(&repo, &index);
        assert!(load_entries(&path).is_some());

        // A cache left over from a larger index still drops deleted paths.
        let mut oversized = StatusCache::load(&repo);
        let verified = oversized.entries["tracked"];
        oversized.entries.insert("removed-before".into(), verified);
        oversized.entries.insert("z-removed-after".into(), verified);
        oversized.finish(&repo, &index);
        let pruned = load_entries(&path).unwrap();
        assert_eq!(
            pruned.keys().map(String::as_str).collect::<Vec<_>>(),
            ["tracked"]
        );
        Ok(())
    }
}
