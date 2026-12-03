use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Component, Path},
};

use serde::{Deserialize, Serialize};

use crate::{
    Error, Result,
    object::{FileMode, Object, ObjectId, ObjectStore},
    repo::{Repository, atomic_write},
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub id: ObjectId,
    pub mode: FileMode,
    pub mtime_secs: i64,
    pub size: u64,
}

impl IndexEntry {
    pub(crate) fn from_metadata(id: ObjectId, meta: &fs::Metadata) -> Result<Self> {
        let modified = jiff::Timestamp::try_from(meta.modified()?)
            .map_err(|e| Error::InvalidData(format!("invalid modification time: {e}")))?;
        Ok(Self {
            id,
            mode: FileMode::from_metadata(meta),
            mtime_secs: modified.as_nanosecond().div_euclid(1_000_000_000) as i64,
            size: meta.len(),
        })
    }

    pub(crate) fn matches_file(&self, path: &Path, meta: &fs::Metadata) -> Result<bool> {
        if !self.matches_size_and_mode(meta) {
            return Ok(false);
        }
        self.matches_contents(&fs::File::open(path)?)
    }

    pub(crate) fn matches_size_and_mode(&self, meta: &fs::Metadata) -> bool {
        self.size == meta.len() && (!cfg!(unix) || self.mode == FileMode::from_metadata(meta))
    }

    pub(crate) fn matches_contents(&self, mut file: &fs::File) -> Result<bool> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(ObjectStore::id_for(&Object::Blob(bytes))? == self.id)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Index {
    pub entries: BTreeMap<String, IndexEntry>,
}

pub(crate) fn is_metadata_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(".rvcs")
}

/// Check each component before using a stored key as a filesystem path.
pub(crate) fn validate_key(key: &str) -> Result<()> {
    for name in key.split('/') {
        let mut components = Path::new(name).components();
        if is_metadata_name(name)
            || name.contains('\0')
            || !matches!(components.next(), Some(Component::Normal(part)) if part == name)
            || components.next().is_some()
        {
            return Err(Error::InvalidData(format!(
                "invalid repository path: {key:?}"
            )));
        }
    }
    Ok(())
}

impl Index {
    pub fn read(repo: &Repository) -> Result<Self> {
        let bytes = fs::read(repo.metadata_dir().join("index"))?;
        Self::decode(&bytes)
    }

    /// Bind derived scan results to the very index snapshot used by status.
    pub(crate) fn read_with_checksum(repo: &Repository) -> Result<(Self, blake3::Hash)> {
        let bytes = fs::read(repo.metadata_dir().join("index"))?;
        Ok((Self::decode(&bytes)?, blake3::hash(&bytes)))
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.is_empty() {
            return Ok(Self::default());
        }
        let (index, trailing) = postcard::take_from_bytes::<Self>(bytes)?;
        if !trailing.is_empty() {
            return Err(Error::InvalidData("trailing data in index".into()));
        }
        index.validate()?;
        Ok(index)
    }

    pub fn write(&self, repo: &Repository) -> Result<()> {
        self.validate()?;
        atomic_write(
            &repo.metadata_dir().join("index"),
            &postcard::to_stdvec(self)?,
        )
    }

    fn validate(&self) -> Result<()> {
        for (key, entry) in &self.entries {
            validate_key(key)?;
            if entry.mode == FileMode::Tree {
                return Err(Error::InvalidData(format!(
                    "directory entry in index: {key}"
                )));
            }
            for (separator, _) in key.match_indices('/') {
                if self.entries.contains_key(&key[..separator]) {
                    return Err(Error::InvalidData(format!(
                        "file/directory conflict at {key}"
                    )));
                }
            }
        }
        Ok(())
    }
}
