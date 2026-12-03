use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Error, Result,
    diff::commit_files,
    index::Index,
    object::{ObjectId, ObjectStore, TreeEntry},
    refs,
    repo::Repository,
};

use super::{
    checkout::update_snapshot,
    commit, merge_backup,
    merge_base::{best_bases, best_bases_for_tips},
    merge_state::{self, MergeState, in_scopes},
    merge_tree::{MergePlan, plan_with_base},
};

type Files = BTreeMap<String, TreeEntry>;

pub fn run(repo: &Repository, branch: &str) -> Result<String> {
    let _lock = repo.lock()?;
    merge_state::require_idle(repo)?;
    let store = repo.store();
    let ours = refs::head(repo)?;
    let theirs = refs::branch_tip(repo, branch)?;
    let bases = match ours {
        Some(tip) if tip == theirs => vec![tip],
        Some(tip) => best_bases(&store, tip, theirs)?,
        None => Vec::new(),
    };
    if bases.contains(&theirs) {
        return Ok("Already up to date.".to_owned());
    }

    let current = match ours {
        Some(tip) => commit_files(&store, tip)?,
        None => Files::new(),
    };
    let incoming = commit_files(&store, theirs)?;
    let Some(first_parent) = ours.filter(|id| !bases.contains(id)) else {
        update_snapshot(repo, &current, &incoming, || {
            refs::update_head(repo, theirs)
        })
        .map_err(merge_error)?;
        return Ok(format!("Fast-forward to {theirs}"));
    };

    if bases.is_empty() {
        return Err(Error::InvalidData(
            "cannot merge histories without a common ancestor".into(),
        ));
    }
    let merged = if current == incoming {
        incoming
    } else {
        let base = combined_base(&store, &bases)?;
        let plan = plan_with_base(&store, &base, &current, &incoming, branch)?;
        if !plan.conflicts.is_empty() {
            return start_resolution(repo, [first_parent, theirs], branch, &current, plan);
        }
        plan.files
    };
    let message = format!(
        "Merge branch '{branch}' into '{}'",
        refs::current_branch(repo)?
    );
    let id = update_snapshot(repo, &current, &merged, || {
        // The merged tree comes exclusively from the two histories. Unrelated
        // staged changes remain in the index for a later commit.
        let files = merged.iter().map(|(path, entry)| (path.as_str(), *entry));
        let tree = commit::write_tree(&store, files)?;
        let id = commit::write_commit(&store, tree, vec![first_parent, theirs], &message)?;
        refs::update_head(repo, id)?;
        Ok(id)
    })
    .map_err(merge_error)?;
    Ok(format!("Merge commit {id}"))
}

/// Synthesize the base tree for a criss-cross history. After combining the
/// first i bases, its ancestry is the union of those i commits' ancestors.
fn combined_base(store: &ObjectStore, bases: &[ObjectId]) -> Result<MergePlan> {
    let mut combined = MergePlan {
        files: match bases.first() {
            Some(first) => commit_files(store, *first)?,
            None => Files::new(),
        },
        conflicts: BTreeSet::new(),
    };
    for (i, &next) in bases.iter().enumerate().skip(1) {
        let ancestors = best_bases_for_tips(store, &bases[..i], next)?;
        let mut base = combined_base(store, &ancestors)?;
        let ambiguous = combined.conflicts;
        base.conflicts.extend(ambiguous.iter().cloned());
        combined = plan_with_base(
            store,
            &base,
            &combined.files,
            &commit_files(store, next)?,
            "merge base",
        )?;
        // A virtual tip that needed a human resolution cannot supply an
        // authoritative version of that path to a subsequent merge.
        combined.conflicts.extend(ambiguous);
    }
    Ok(combined)
}

/// Older merge sessions only persisted the still-unresolved set. Recover the
/// original set from the two immutable tips, independent of today's refs/index.
pub(super) fn recompute_conflicts(
    repo: &Repository,
    state: &MergeState,
) -> Result<BTreeSet<String>> {
    let store = repo.store();
    let bases = best_bases(&store, state.ours, state.theirs)?;
    let base = combined_base(&store, &bases)?;
    let ours = commit_files(&store, state.ours)?;
    let theirs = commit_files(&store, state.theirs)?;
    Ok(plan_with_base(&store, &base, &ours, &theirs, &state.source)?.conflicts)
}

fn merge_error(error: Error) -> Error {
    match error {
        Error::CheckoutConflict(path) => Error::MergeWouldOverwrite(path),
        other => other,
    }
}

fn start_resolution(
    repo: &Repository,
    parents: [ObjectId; 2],
    source: &str,
    current: &Files,
    plan: MergePlan,
) -> Result<String> {
    let original = Index::read(repo)?;
    let mut affected = plan.conflicts.clone();
    for key in current.keys().chain(plan.files.keys()) {
        if current.get(key) != plan.files.get(key) {
            affected.insert(key.clone());
        }
    }
    let mut preserve_staged = BTreeSet::new();
    for path in current
        .keys()
        .chain(original.entries.keys())
        .collect::<BTreeSet<_>>()
    {
        let indexed = original.entries.get(path);
        let staged = indexed.map(|e| TreeEntry {
            id: e.id,
            mode: e.mode,
        });
        let old = current.get(path);
        let dirty_index = staged.as_ref() != old;
        if in_scopes(&plan.conflicts, path) {
            // Binary and structural conflicts can keep our version on disk.
            // Even when no write is necessary, don't enlist a dirty file in resolution.
            if dirty_index {
                return Err(Error::MergeWouldOverwrite(path.clone()));
            }
            if let Some(entry) = indexed {
                let clean = match repo.working_file(path)? {
                    Some(meta) => entry.matches_file(&repo.root().join(path), &meta)?,
                    None => false,
                };
                if !clean {
                    return Err(Error::MergeWouldOverwrite(path.clone()));
                }
            }
        } else if dirty_index && plan.files.get(path) == old {
            preserve_staged.insert(path.clone());
        }
    }

    let mut state = MergeState {
        ours: parents[0],
        theirs: parents[1],
        destination: refs::current_branch(repo)?,
        source: source.to_owned(),
        unresolved: plan.conflicts,
        affected,
        preserve_staged,
        starting: true,
        finished_commit: None,
    };
    state.begin(repo)?;
    let result = update_snapshot(repo, current, &plan.files, || {
        // Markers belong to the working file. Keep the old index entry until
        // add explicitly stages the user's resolution.
        let mut staged = Index::read(repo)?;
        staged
            .entries
            .retain(|path, _| !in_scopes(&state.unresolved, path));
        staged.entries.extend(
            original
                .entries
                .into_iter()
                .filter(|(path, _)| in_scopes(&state.unresolved, path)),
        );
        staged.write(repo)?;
        state.starting = false;
        state.save(repo)
    });
    if let Err(error) = result {
        if !matches!(error, Error::RecoveryRequired(_)) {
            MergeState::clear(repo)?;
        }
        return Err(merge_error(error));
    }
    Err(Error::MergeConflict(
        state
            .unresolved
            .into_iter()
            .next()
            .expect("conflicted plan"),
    ))
}

fn path_list(paths: &BTreeSet<String>) -> String {
    paths
        .iter()
        .map(|p| format!("{p:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn continue_merge(repo: &Repository) -> Result<String> {
    let _lock = repo.lock()?;
    let mut state = MergeState::active(repo)?;
    // The ref and session live in different files. A retry after publication
    // completes cleanup without creating a second merge commit.
    if let Some(id) = state.finished_commit
        && refs::current_branch(repo)? == state.destination
        && refs::head(repo)? == Some(id)
    {
        MergeState::clear(repo)?;
        return Ok(format!("Merge commit {id}"));
    }
    state.ensure_editable(repo)?;
    if !state.unresolved.is_empty() {
        return Err(Error::InvalidData(format!(
            "unresolved merge paths: {}",
            path_list(&state.unresolved)
        )));
    }
    let store = repo.store();
    let mut files = Files::new();
    for (path, entry) in Index::read(repo)?.entries {
        if !in_scopes(&state.preserve_staged, &path) {
            files.insert(
                path,
                TreeEntry {
                    id: entry.id,
                    mode: entry.mode,
                },
            );
        }
    }
    if !state.preserve_staged.is_empty() {
        files.extend(
            commit_files(&store, state.ours)?
                .into_iter()
                .filter(|(path, _)| in_scopes(&state.preserve_staged, path)),
        );
    }
    let tree = commit::write_tree(&store, files.iter().map(|(p, e)| (p.as_str(), *e)))?;
    let message = format!(
        "Merge branch '{}' into '{}'",
        state.source, state.destination
    );
    let id = commit::write_commit(&store, tree, vec![state.ours, state.theirs], &message)?;
    state.finished_commit = Some(id);
    state.save(repo)?;
    refs::update_head(repo, id)?;
    MergeState::clear(repo)?;
    Ok(format!("Merge commit {id}"))
}

pub fn abort(repo: &Repository) -> Result<String> {
    let _lock = repo.lock()?;
    let state = MergeState::active(repo)?;
    state.ensure_original_head(repo)?;
    merge_backup::restore(repo, &MergeState::backup(repo), &state.affected, || {
        MergeState::clear(repo)
    })?;
    Ok("Merge aborted.".into())
}
