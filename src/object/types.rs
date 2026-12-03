use std::{collections::BTreeMap, fs::Metadata};

use serde::{Deserialize, Serialize};

use super::ObjectId;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Object {
    Blob(Vec<u8>),
    Tree(Tree),
    Commit(Commit),
}

impl Object {
    pub fn into_blob(self) -> Result<Vec<u8>> {
        match self {
            Self::Blob(bytes) => Ok(bytes),
            _ => Err(Error::InvalidData("expected a blob".into())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileMode {
    Regular,
    Executable,
    Tree,
}

impl FileMode {
    #[cfg(unix)]
    pub fn from_metadata(metadata: &Metadata) -> Self {
        use std::os::unix::fs::PermissionsExt;
        Self::from_unix_mode(metadata.permissions().mode())
    }

    #[cfg(unix)]
    pub(crate) fn from_unix_mode(mode: impl Into<u32>) -> Self {
        if mode.into() & 0o111 != 0 {
            Self::Executable
        } else {
            Self::Regular
        }
    }

    #[cfg(not(unix))]
    pub fn from_metadata(_metadata: &Metadata) -> Self {
        Self::Regular
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub mode: FileMode,
    pub id: ObjectId,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    pub entries: BTreeMap<String, TreeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: Signature,
    pub timestamp: i64,
    pub message: String,
}
