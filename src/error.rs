use std::{io, path::PathBuf};

use crate::object::ObjectId;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no .rvcs repository found above {0}")]
    NotRepository(PathBuf),
    #[error("repository metadata already exists at {0}")]
    AlreadyInitialized(PathBuf),
    #[error("path is outside the repository: {0}")]
    OutsideRepository(PathBuf),
    #[error("working path is obstructed at {0:?}")]
    WorktreeObstruction(PathBuf),
    #[error("invalid object ID: {0:?}")]
    InvalidObjectId(String),
    #[error("corrupt object: {0}")]
    CorruptObject(ObjectId),
    #[error("no changes to commit")]
    NoChanges,
    #[error("checkout would overwrite local changes at {0:?}")]
    CheckoutConflict(String),
    #[error(
        "merge conflict at {0:?}. See rvcs status for all unmerged paths. Resolve them with rvcs add, then run rvcs merge --continue or rvcs merge --abort."
    )]
    MergeConflict(String),
    #[error("merge would overwrite local changes at {0:?}")]
    MergeWouldOverwrite(String),
    #[error("{0}")]
    RecoveryRequired(String),
    #[error("{0}")]
    InvalidData(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("invalid postcard data: {0}")]
    Codec(#[from] postcard::Error),
    #[error(transparent)]
    Walk(#[from] ignore::Error),
}
