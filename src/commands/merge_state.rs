use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Error, Result,
    index::{Index, validate_key},
    object::ObjectId,
    refs,
    repo::{Repository, atomic_write},
};

use super::{merge, merge_backup};

const SESSION: &str = "merge-in-progress";
const ORIGINAL_CONFLICTS: &str = "original-conflicts";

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

pub(super) fn overlaps_scopes(scopes: &BTreeSet<String>, path: &str) -> bool {
    let path = Path::new(path);
    scopes
        .iter()
        .any(|scope| path.starts_with(scope) || Path::new(scope).starts_with(path))
}

pub(super) fn require_idle(repo: &Repository) -> Result<()> {
    if MergeState::load(repo)?.is_some() {
        return Err(Error::InvalidData(
            "merge in progress; use rvcs merge --continue or --abort".into(),
        ));
    }
    Ok(())
}

/// Called with the repository lock held. A conflict staged as a deletion can
/// still match a pathspec even when neither HEAD nor the index has that file.
pub(super) fn write_unstaged(
    repo: &Repository,
    index: &Index,
    scopes: &BTreeSet<String>,
    unmatched: &BTreeSet<String>,
    index_changed: bool,
) -> Result<()> {
    let merge = MergeState::load(repo)?;
    let roots = match &merge {
        Some(state) => {
            state.ensure_editable(repo)?;
            state.original_conflicts(repo)?
        }
        None => BTreeSet::new(),
    };
    if let Some(path) = unmatched
        .iter()
        .find(|p| !p.is_empty() && !roots.iter().any(|root| Path::new(root).starts_with(p)))
    {
        return Err(Error::InvalidData(format!(
            "path does not match a tracked file: {path}"
        )));
    }
    let write_index = || {
        if index_changed {
            index.write(repo)
        } else {
            Ok(())
        }
    };
    let Some(mut state) = merge else {
        return write_index();
    };
    let previous = state.unresolved.clone();
    for root in roots {
        if overlaps_scopes(scopes, &root) {
            state.unresolved.insert(root);
        }
    }
    if previous == state.unresolved {
        return write_index();
    }
    // Block --continue before undoing a resolution. If interrupted between
    // the two atomic writes, retrying restore finishes resetting the index.
    state.save(repo)?;
    if let Err(error) = write_index() {
        state.unresolved = previous;
        state.save(repo).map_err(|rollback| {
            Error::InvalidData(format!(
                "{error}; failed to restore merge state: {rollback}"
            ))
        })?;
        return Err(error);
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

    fn original_conflicts(&self, repo: &Repository) -> Result<BTreeSet<String>> {
        let path = repo.metadata_dir().join(SESSION).join(ORIGINAL_CONFLICTS);
        let roots = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let bytes = fs::read(&path)?;
                let (roots, tail) = postcard::take_from_bytes::<BTreeSet<String>>(&bytes)?;
                if !tail.is_empty() {
                    return Err(Error::InvalidData(
                        "trailing data in original merge conflicts".into(),
                    ));
                }
                roots
            }
            Ok(_) => {
                return Err(Error::InvalidData(
                    "invalid original merge conflicts file".into(),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                merge::recompute_conflicts(repo, self)?
            }
            Err(e) => return Err(e.into()),
        };
        if roots.is_empty()
            || !roots.is_subset(&self.affected)
            || !self.unresolved.is_subset(&roots)
        {
            return Err(Error::InvalidData(
                "invalid original merge conflict scopes".into(),
            ));
        }
        Ok(roots)
    }

    pub fn backup(repo: &Repository) -> PathBuf {
        repo.metadata_dir().join(SESSION).join("backup")
    }

    pub fn begin(&self, repo: &Repository) -> Result<()> {
        let tmp = tempfile::tempdir_in(repo.metadata_dir())?;
        let backup = tmp.path().join("backup");
        fs::create_dir(&backup)?;
        merge_backup::capture(repo, &backup, &self.affected)?;
        atomic_write(
            &tmp.path().join(ORIGINAL_CONFLICTS),
            &postcard::to_stdvec(&self.unresolved)?,
        )?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{add, branch, checkout, commit, init};

    #[test]
    fn unstaging_deleted_resolution_matches_legacy_conflict_and_preserves_worktree() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let root = repo.root();
        let file = root.join("file");
        fs::write(&file, "base")?;
        add::run(&repo, root, &["file".into()])?;
        commit::run(&repo, "base")?;
        branch::run(&repo, Some("topic"))?;
        checkout::run(&repo, "topic")?;
        fs::write(&file, "changed on topic")?;
        add::run(&repo, root, &["file".into()])?;
        commit::run(&repo, "topic")?;
        checkout::run(&repo, "main")?;
        fs::remove_file(&file)?;
        add::run(&repo, root, &["file".into()])?;
        commit::run(&repo, "main")?;
        assert!(matches!(
            merge::run(&repo, "topic"),
            Err(Error::MergeConflict(_))
        ));
        fs::remove_file(&file)?;
        add::run(&repo, root, &["file".into()])?;
        assert!(MergeState::active(&repo)?.unresolved.is_empty());
        // Sessions from before restore was implemented only contained `state`.
        fs::remove_file(repo.metadata_dir().join(SESSION).join(ORIGINAL_CONFLICTS))?;
        let index = Index::read(&repo)?;
        assert!(!index.entries.contains_key("file"));
        let mixed = BTreeSet::from(["file".into(), "missing".into()]);
        assert!(write_unstaged(&repo, &index, &mixed, &mixed, false).is_err());
        assert!(MergeState::active(&repo)?.unresolved.is_empty());
        let scopes = BTreeSet::from(["file".into()]);
        write_unstaged(&repo, &index, &scopes, &scopes, false)?;
        assert_eq!(MergeState::active(&repo)?.unresolved, scopes);
        assert_eq!(Index::read(&repo)?, index);
        assert!(!file.exists());
        Ok(())
    }

    #[test]
    fn restoring_unchanged_child_reopens_its_structural_scope_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let root = repo.root();
        fs::create_dir(root.join("dir"))?;
        fs::write(root.join("dir/child"), b"unchanged")?;
        add::run(&repo, root, &["dir".into()])?;
        let ours = commit::run(&repo, "main")?;
        let mut state = MergeState {
            ours,
            theirs: ours,
            destination: "main".into(),
            source: "topic".into(),
            unresolved: BTreeSet::from(["dir".into(), "other".into()]),
            affected: BTreeSet::from(["dir".into(), "other".into(), "auto".into()]),
            preserve_staged: BTreeSet::new(),
            starting: false,
            finished_commit: None,
        };
        state.begin(&repo)?;
        state.unresolved.clear();
        state.save(&repo)?;
        let index = Index::read(&repo)?;
        let scopes = BTreeSet::from(["dir/child".into(), "auto".into()]);
        write_unstaged(&repo, &index, &scopes, &BTreeSet::new(), false)?;
        assert_eq!(
            MergeState::active(&repo)?.unresolved,
            BTreeSet::from(["dir".into()])
        );
        assert_eq!(Index::read(&repo)?, index);
        Ok(())
    }
}
