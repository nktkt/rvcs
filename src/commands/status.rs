use std::{borrow::Cow, collections::BTreeSet};

use crate::{
    Result,
    diff::head_files,
    index::{Index, IndexEntry},
    repo::Repository,
};

use super::merge_state::{MergeState, in_scopes};

pub fn run(repo: &Repository) -> Result<String> {
    let head = head_files(repo)?;
    let index = Index::read(repo)?;
    let merge = MergeState::load(repo)?;
    let is_unresolved = |path: &str| {
        merge
            .as_ref()
            .is_some_and(|state| in_scopes(&state.unresolved, path))
    };

    let mut staged = Vec::new();
    let paths: BTreeSet<_> = head.keys().chain(index.entries.keys()).collect();
    for path in paths {
        if is_unresolved(path) {
            continue;
        }
        let change = match (head.get(path), index.entries.get(path)) {
            (None, Some(_)) => "added",
            (Some(_), None) => "deleted",
            (Some(old), Some(new)) if (old.id, old.mode) != (new.id, new.mode) => "modified",
            _ => continue,
        };
        staged.push(format!("  {change}: {}", display_path(path)));
    }

    let mut unstaged = Vec::new();
    for (path, entry) in &index.entries {
        if !is_unresolved(path)
            && let Some(change) = working_change(repo, path, entry)?
        {
            unstaged.push(format!("  {change}: {}", display_path(path)));
        }
    }

    let mut visible = BTreeSet::new();
    repo.collect_files([repo.root().to_owned()].into(), &mut visible)?;
    let untracked = visible
        .into_iter()
        .filter(|path| !index.entries.contains_key(path) && !is_unresolved(path))
        .map(|path| format!("  {}", display_path(&path)))
        .collect();

    let mut sections = Vec::new();
    let mut unmerged = Vec::new();
    if let Some(state) = merge {
        if state.starting {
            sections.push(
                "Merge setup is incomplete. If it was interrupted, run `rvcs merge --abort`.\n"
                    .into(),
            );
        } else if state.unresolved.is_empty() {
            sections.push(
                "Merge in progress. All conflicts resolved. Run `rvcs merge --continue` to finish.\n"
                    .to_owned(),
            );
        } else {
            unmerged.extend(
                state
                    .unresolved
                    .iter()
                    .map(|path| format!("  {}", display_path(path))),
            );
        }
    }
    for (heading, lines) in [
        ("Changes to be committed:", staged),
        ("Unmerged paths:", unmerged),
        ("Changes not staged for commit:", unstaged),
        ("Untracked files:", untracked),
    ] {
        if !lines.is_empty() {
            sections.push(format!("{heading}\n{}\n", lines.join("\n")));
        }
    }
    if sections.is_empty() {
        return Ok("Working tree clean.\n".to_owned());
    }
    Ok(sections.join("\n"))
}

fn working_change(
    repo: &Repository,
    path: &str,
    entry: &IndexEntry,
) -> Result<Option<&'static str>> {
    let Some(meta) = repo.working_file(path)? else {
        return Ok(Some("deleted"));
    };
    Ok((!entry.matches_file(&repo.root().join(path), &meta)?).then_some("modified"))
}

fn display_path(path: &str) -> Cow<'_, str> {
    if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\\'))
    {
        Cow::Owned(format!("{path:?}"))
    } else {
        Cow::Borrowed(path)
    }
}
