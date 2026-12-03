use std::{collections::BTreeSet, fs, io, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    Error, Result,
    index::validate_key,
    object::ObjectId,
    refs,
    repo::{Repository, atomic_write},
};

use super::merge_backup;

const SESSION: &str = "merge-in-progress";

#[derive(Deserialize, Serialize)]
pub(super) struct MergeState {
    pub ours: ObjectId,
    pub theirs: ObjectId,
    pub destination: String,
    pub source: String,
    pub unresolved: BTreeSet<String>,
    // Scopes to restore on abort and unrelated pre-merge staging to retain on continue.
    pub affected: BTreeSet<String>,
    pub preserve_staged: BTreeSet<String>,
    pub starting: bool,
    pub finished_commit: Option<ObjectId>,
}

pub(super) fn in_scopes(scopes: &BTreeSet<String>, path: &str) -> bool {
    scopes.contains(path)
        || path
            .match_indices('/')
            .any(|(end, _)| scopes.contains(&path[..end]))
}

pub(super) fn require_idle(repo: &Repository) -> Result<()> {
    if MergeState::load(repo)?.is_some() {
        return Err(Error::InvalidData(
            "merge in progress; use rvcs merge --continue or --abort".into(),
        ));
    }
    Ok(())
}

impl MergeState {
    pub fn load(repo: &Repository) -> Result<Option<Self>> {
        let dir = repo.metadata_dir().join(SESSION);
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(Error::InvalidData("invalid merge state directory".into())),
        }
        let path = dir.join("state");
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(Error::InvalidData("invalid merge state file".into()));
        }
        let data = fs::read(path)?;
        let (state, tail) = postcard::take_from_bytes::<Self>(&data)?;
        if !tail.is_empty() || !state.unresolved.is_subset(&state.affected) {
            return Err(Error::InvalidData("invalid merge state".into()));
        }
        for key in state.affected.iter().chain(&state.preserve_staged) {
            validate_key(key)?;
        }
        Ok(Some(state))
    }

    pub fn active(repo: &Repository) -> Result<Self> {
        Self::load(repo)?.ok_or_else(|| Error::InvalidData("no merge in progress".into()))
    }

    pub fn ensure_original_head(&self, repo: &Repository) -> Result<()> {
        if refs::current_branch(repo)? != self.destination || refs::head(repo)? != Some(self.ours) {
            return Err(Error::InvalidData("HEAD changed during the merge".into()));
        }
        Ok(())
    }

    pub fn ensure_editable(&self, repo: &Repository) -> Result<()> {
        self.ensure_original_head(repo)?;
        if self.starting {
            return Err(Error::InvalidData(
                "merge setup was interrupted; run rvcs merge --abort".into(),
            ));
        }
        Ok(())
    }

    pub fn save(&self, repo: &Repository) -> Result<()> {
        atomic_write(
            &repo.metadata_dir().join(SESSION).join("state"),
            &postcard::to_stdvec(self)?,
        )
    }

    pub fn backup(repo: &Repository) -> PathBuf {
        repo.metadata_dir().join(SESSION).join("backup")
    }

    pub fn begin(&self, repo: &Repository) -> Result<()> {
        let tmp = tempfile::tempdir_in(repo.metadata_dir())?;
        let backup = tmp.path().join("backup");
        fs::create_dir(&backup)?;
        merge_backup::capture(repo, &backup, &self.affected)?;
        atomic_write(&tmp.path().join("state"), &postcard::to_stdvec(self)?)?;
        // Publish the recovery data before touching the worktree.
        fs::rename(tmp.path(), repo.metadata_dir().join(SESSION))?;
        let _ = tmp.keep();
        Ok(())
    }

    pub fn clear(repo: &Repository) -> Result<()> {
        let trash = tempfile::tempdir_in(repo.metadata_dir())?;
        fs::rename(
            repo.metadata_dir().join(SESSION),
            trash.path().join("completed"),
        )?;
        Ok(())
    }
}
