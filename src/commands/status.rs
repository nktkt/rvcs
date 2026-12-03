use std::{borrow::Cow, collections::BTreeSet};

use crate::{
    Result,
    diff::head_files,
    index::{Index, IndexEntry},
    repo::Repository,
};

use super::merge_state::{MergeState, in_scopes};

pub fn run(repo: &Repository) -> Result<String> {
    run_observed(repo, || {})
}

/// Return the status output and the number of successful tracked worktree
/// content reads used to compare files with the index during this invocation.
pub fn run_measured(repo: &Repository) -> Result<(String, usize)> {
    let mut reads = 0;
    let output = run_observed(repo, || reads += 1)?;
    Ok((output, reads))
}

fn run_observed(repo: &Repository, mut on_content_read: impl FnMut()) -> Result<String> {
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
            && let Some(change) = working_change(repo, path, entry, &mut on_content_read)?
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
    on_content_read: impl FnOnce(),
) -> Result<Option<&'static str>> {
    let Some(meta) = repo.working_file(path)? else {
        return Ok(Some("deleted"));
    };
    Ok(
        (!entry.matches_file_observed(&repo.root().join(path), &meta, on_content_read)?)
            .then_some("modified"),
    )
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

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::commands::{add, commit, init};

    #[test]
    fn measured_status_counts_only_tracked_file_contents_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = init::run(dir.path())?;
        let root = repo.root();
        for name in ["clean", "same-size", "resized", "missing"] {
            fs::write(root.join(name), "one")?;
        }
        fs::write(root.join("empty"), [])?;
        #[cfg(unix)]
        fs::write(root.join("mode-change"), "data")?;
        add::run(&repo, root, &[".".into()])?;
        commit::run(&repo, "base")?;

        let same_size = root.join("same-size");
        let mtime = fs::metadata(&same_size)?.modified()?;
        fs::write(&same_size, "two")?;
        fs::File::options()
            .write(true)
            .open(same_size)?
            .set_modified(mtime)?;
        fs::write(root.join("resized"), "longer data")?;
        fs::remove_file(root.join("missing"))?;
        fs::write(root.join("untracked"), "new")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.join("mode-change"), fs::Permissions::from_mode(0o755))?;
        }
        let (output, reads) = run_measured(&repo)?;
        assert_eq!(reads, 3); // clean, same-size, empty
        assert!(output.contains("modified: same-size"));
        assert_eq!(output, run(&repo)?);
        assert_eq!(run_measured(&repo)?.1, reads);
        Ok(())
    }
}
