use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::cache_file;
use crate::{
    index::{Index, validate_key},
    repo::Repository,
};

const FILE_NAME: &str = "untracked-cache";
const MAGIC: &[u8] = b"rvcs-untracked\x01";
type Leaves = BTreeMap<String, DirStamp>;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl DirStamp {
    #[cfg(unix)]
    fn read(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let info = fs::symlink_metadata(path).ok()?;
        if !info.is_dir() || info.ino() == 0 || info.dev() == 0 {
            return None;
        }
        Some(Self {
            dev: info.dev(),
            ino: info.ino(),
            mtime: info.mtime(),
            mtime_nsec: info.mtime_nsec(),
            ctime: info.ctime(),
            ctime_nsec: info.ctime_nsec(),
        })
    }

    #[cfg(not(unix))]
    fn read(_: &Path) -> Option<Self> {
        None
    }

    fn is_stable(self, scan_second: i64) -> bool {
        self.ctime > 0
            && self.ctime < scan_second
            && self.mtime < scan_second
            && (1..1_000_000_000).contains(&self.ctime_nsec)
            && (0..1_000_000_000).contains(&self.mtime_nsec)
    }
}

pub(super) struct UntrackedCache {
    root: PathBuf,
    index_hash: blake3::Hash,
    leaves: Leaves,
    scan_second: i64,
    writable: bool,
    changed: bool,
}

impl UntrackedCache {
    /// The hash belongs to the exact index bytes decoded for this invocation.
    pub(super) fn load(repo: &Repository, index_hash: &blake3::Hash) -> Self {
        let scan_second = jiff::Timestamp::now().as_second();
        let path = repo.metadata_dir().join(FILE_NAME);
        let leaves = if cfg!(unix) {
            cache_file::read(&path, MAGIC, index_hash.as_bytes()).unwrap_or_default()
        } else {
            Leaves::new()
        };
        let writable = cfg!(unix)
            && fs::metadata(repo.metadata_dir()).is_ok_and(|m| !m.permissions().readonly())
            && writable_cache_path(&path);
        Self {
            root: repo.root().into(),
            index_hash: *index_hash,
            leaves,
            scan_second,
            writable,
            changed: false,
        }
    }

    /// Collect identity and times from the root down, without accepting any
    /// symlink. Comparing the whole chain around read_dir also detects an
    /// ancestor replacement during a proof, even if the leaf path moves back.
    fn chain(&self, relative: &str, path: &Path) -> Option<Vec<DirStamp>> {
        validate_key(relative).ok()?;
        if relative.is_empty() || self.root.join(relative) != path {
            return None;
        }
        let mut cursor = self.root.clone();
        let mut chain = vec![DirStamp::read(&cursor)?];
        for name in relative.split('/') {
            cursor.push(name);
            chain.push(DirStamp::read(&cursor)?);
        }
        Some(chain)
    }

    pub(super) fn matches(&self, relative: &str, path: &Path) -> bool {
        let Some(saved) = self.leaves.get(relative) else {
            return false;
        };
        if !saved.is_stable(self.scan_second) {
            return false;
        }
        // Opening the directory preserves the walker's read-permission check
        // without enumerating its children, even across a change of user.
        self.chain(relative, path)
            .is_some_and(|chain| chain.last() == Some(saved))
            && fs::read_dir(path).is_ok()
    }

    pub(super) fn verify_leaf(&mut self, relative: &str, path: &Path, index: &Index) -> bool {
        if !self.writable {
            return false;
        }
        if let Some(stamp) = self.prove(relative, path, index) {
            if self.leaves.get(relative) != Some(&stamp) {
                self.leaves.insert(relative.to_owned(), stamp);
                self.changed = true;
            }
            true
        } else {
            self.changed |= self.leaves.remove(relative).is_some();
            false
        }
    }

    fn prove(&self, relative: &str, path: &Path, index: &Index) -> Option<DirStamp> {
        let mut key = format!("{relative}/");
        let prefix_len = key.len();
        if !index
            .entries
            .range(key.clone()..)
            .next()
            .is_some_and(|(first, _)| first.starts_with(&key))
        {
            return None;
        }
        let before = self.chain(relative, path)?;
        if !before.iter().all(|stamp| stamp.is_stable(self.scan_second)) {
            return None;
        }
        // Include ignored and hidden entries in the proof. A directory with
        // any untracked entry must stay sensitive to future ignore-rule edits.
        let mut nonempty = false;
        for child in fs::read_dir(path).ok()? {
            let child = child.ok()?;
            let raw_name = child.file_name();
            let name = raw_name.to_str()?;
            if !child.file_type().ok()?.is_file()
                || name.contains(['/', '\\'])
                || name.eq_ignore_ascii_case(".gitignore")
                || name.eq_ignore_ascii_case(".rvcsignore")
                || validate_key(name).is_err()
            {
                return None;
            }
            key.truncate(prefix_len);
            key.push_str(name);
            if !index.entries.contains_key(&key) {
                return None;
            }
            nonempty = true;
        }
        if !nonempty || self.chain(relative, path)? != before {
            return None;
        }
        before.last().copied()
    }

    pub(super) fn finish(self, repo: &Repository) {
        if !self.changed {
            return;
        }
        let path = repo.metadata_dir().join(FILE_NAME);
        if !writable_cache_path(&path) {
            return;
        }
        cache_file::write(&path, MAGIC, self.index_hash.as_bytes(), &self.leaves);
    }
}

fn writable_cache_path(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.is_file() && !meta.permissions().readonly(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        Result,
        commands::{add, init},
    };
    use std::os::unix::{ffi::OsStrExt, fs::symlink};

    #[test]
    fn proof_is_bound_to_directory_index_and_non_symlink_ancestors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = init::run(temp.path())?;
        let outer = repo.root().join("outer");
        let leaf = outer.join("leaf");
        let key = "outer/leaf";
        fs::create_dir_all(&leaf)?;
        fs::write(leaf.join("tracked"), b"contents")?;
        add::run(&repo, repo.root(), &["outer".into()])?;
        let index = Index::read(&repo)?;
        let digest = blake3::hash(&fs::read(repo.metadata_dir().join("index"))?);
        let mut cache = UntrackedCache::load(&repo, &digest);
        cache.scan_second = i64::MAX;
        if !cache
            .chain(key, &leaf)
            .is_some_and(|v| v.iter().all(|s| s.is_stable(i64::MAX)))
        {
            assert!(!cache.verify_leaf(key, &leaf, &index));
            return Ok(());
        }
        assert!(cache.verify_leaf(key, &leaf, &index));
        assert!(!cache.verify_leaf("", repo.root(), &index));
        cache.finish(&repo);
        let mut warm = UntrackedCache::load(&repo, &digest);
        warm.scan_second = i64::MAX;
        assert!(warm.matches(key, &leaf));
        let foreign = UntrackedCache::load(&repo, &blake3::hash(b"other index"));
        assert!(!foreign.matches(key, &leaf));

        // The same leaf inode is still reachable under the old name through
        // a replaced ancestor. It must be left to the normal walker.
        let moved = repo.root().join("moved");
        fs::rename(&outer, &moved)?;
        symlink(&moved, &outer)?;
        assert!(!warm.matches(key, &leaf));
        assert!(!warm.verify_leaf(key, &leaf, &index));
        Ok(())
    }

    #[test]
    fn raw_proof_rejects_ignored_names_rule_files_and_nonregular_entries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = init::run(temp.path())?;
        let leaf = repo.root().join("leaf");
        fs::create_dir(&leaf)?;
        fs::write(repo.root().join(".gitignore"), "*.tmp\n")?;
        fs::write(leaf.join("tracked"), b"contents")?;
        add::run(&repo, repo.root(), &["leaf".into()])?;
        let mut index = Index::read(&repo)?;
        let mut cache = UntrackedCache::load(&repo, &blake3::hash(b"snapshot"));
        cache.scan_second = i64::MAX;
        let tracked = index.entries["leaf/tracked"].clone();
        for name in ["hidden.tmp", ".GITIGNORE", ".rvcsignore"] {
            let path = leaf.join(name);
            fs::write(&path, "ignored or rule")?;
            if name.starts_with('.') {
                index
                    .entries
                    .insert(format!("leaf/{name}"), tracked.clone());
            }
            assert!(!cache.verify_leaf("leaf", &leaf, &index));
            fs::remove_file(path)?;
        }
        let other = leaf.join("directory");
        fs::create_dir(&other)?;
        assert!(!cache.verify_leaf("leaf", &leaf, &index));
        fs::remove_dir(other)?;
        let link = leaf.join("link");
        symlink(leaf.join("tracked"), &link)?;
        assert!(!cache.verify_leaf("leaf", &leaf, &index));
        fs::remove_file(link)?;
        // Some Unix filesystems, including APFS, reject an invalid UTF-8 name.
        if fs::write(leaf.join(std::ffi::OsStr::from_bytes(b"\xff")), "untracked").is_ok() {
            assert!(!cache.verify_leaf("leaf", &leaf, &index));
        }
        Ok(())
    }
}
