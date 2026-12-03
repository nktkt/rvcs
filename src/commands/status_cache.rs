use std::{collections::BTreeMap, fs, path::Path};

use serde::{Deserialize, Serialize};

use crate::{
    index::{Index, IndexEntry},
    object::{FileMode, ObjectId},
    repo::{Repository, atomic_write},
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
        if !meta.is_file()
            || meta.ino() == 0
            || !(0..1_000_000_000).contains(&meta.ctime_nsec())
            || !(0..1_000_000_000).contains(&meta.mtime_nsec())
        {
            return None;
        }
        Some(Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        })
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

    fn candidate(&self, entry: &IndexEntry, meta: &fs::Metadata) -> Option<Verified> {
        let published = self.index_stamp?.mtime;
        let file = FileStamp::from_metadata(meta)?;
        // A whole-second ctime may come from a coarse/emulated clock. Also
        // avoid the scan's current tick and the index's publication tick.
        if file.ctime <= 0
            || file.ctime_nsec == 0
            || file.ctime >= self.scan_second
            || file.mtime >= published
            || file.size != entry.size
            || FileMode::from_metadata(meta) != entry.mode
        {
            return None;
        }
        Some(Verified {
            id: entry.id,
            mode: entry.mode,
            file,
        })
    }

    pub(super) fn matches(&self, key: &str, entry: &IndexEntry, meta: &fs::Metadata) -> bool {
        self.entries
            .get(key)
            .is_some_and(|cached| self.candidate(entry, meta).as_ref() == Some(cached))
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
        let Some(verified) = self.candidate(entry, before) else {
            return;
        };
        if self.candidate(entry, after) == Some(verified)
            && self.entries.get(key) != Some(&verified)
        {
            self.entries.insert(key.to_owned(), verified);
            self.changed = true;
        }
    }

    pub(super) fn finish(mut self, repo: &Repository, index: &Index) {
        if self.index_stamp.is_none() {
            return;
        }
        let old_len = self.entries.len();
        self.entries.retain(|key, value| {
            index.entries.get(key).is_some_and(|entry| {
                value.id == entry.id && value.mode == entry.mode && value.file.size == entry.size
            })
        });
        if !self.changed && self.entries.len() == old_len {
            return;
        }
        // An overlapping status can publish another verified map; every hit is
        // checked against the current index entry and file stamp independently.
        if Self::index_stamp(repo) != self.index_stamp {
            return;
        }
        let path = repo.metadata_dir().join(FILE_NAME);
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !meta.is_file()
        {
            return;
        }
        let Ok(payload) = postcard::to_stdvec(&self.entries) else {
            return;
        };
        let mut bytes = Vec::with_capacity(MAGIC.len() + blake3::OUT_LEN + payload.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(blake3::hash(&payload).as_bytes());
        bytes.extend_from_slice(&payload);
        // This file is an optimization. A read-only repository still has a status.
        let _ = atomic_write(&path, &bytes);
    }
}

fn load_entries(path: &Path) -> Option<Entries> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let (digest, payload) = bytes
        .strip_prefix(MAGIC)?
        .split_at_checked(blake3::OUT_LEN)?;
    if blake3::hash(payload).as_bytes() != digest {
        return None;
    }
    let (entries, trailing) = postcard::take_from_bytes(payload).ok()?;
    trailing.is_empty().then_some(entries)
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
        Ok(())
    }
}
