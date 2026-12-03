use std::{
    borrow::Cow,
    collections::BTreeSet,
    fs::File,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    Result,
    diff::head_files,
    index::{Index, IndexEntry},
    repo::Repository,
};

use super::merge_state::{MergeState, in_scopes};
use super::status_cache::StatusCache;
use super::untracked_cache::UntrackedCache;

#[derive(Debug, Default)]
pub struct StatusMetrics {
    /// Successful reads of tracked worktree file contents.
    pub content_reads: usize,
    /// Time spent resolving HEAD and expanding its committed tree.
    pub head_tree: Duration,
    /// Time spent walking the worktree and identifying visible untracked paths.
    pub untracked_scan: Duration,
    /// Entries yielded by the ignore-aware untracked walker, including the root.
    pub untracked_entries_visited: usize,
    /// Verified directories whose children the walker skipped.
    pub untracked_dirs_skipped: usize,
}

pub fn run(repo: &Repository) -> Result<String> {
    Ok(run_profiled(repo)?.0)
}

/// Return the status output and the number of successful tracked worktree
/// content reads used to compare files with the index during this invocation.
pub fn run_measured(repo: &Repository) -> Result<(String, usize)> {
    let (output, metrics) = run_profiled(repo)?;
    Ok((output, metrics.content_reads))
}

pub fn run_profiled(repo: &Repository) -> Result<(String, StatusMetrics)> {
    let start = Instant::now();
    let head = head_files(repo)?;
    let mut metrics = StatusMetrics {
        head_tree: start.elapsed(),
        ..Default::default()
    };
    let (index, index_checksum) = Index::read_with_checksum(repo)?;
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
    let mut cache = StatusCache::load(repo);
    for (path, entry) in &index.entries {
        if !is_unresolved(path)
            && let Some(change) =
                working_change(repo, path, entry, &mut cache, &mut metrics.content_reads)?
        {
            unstaged.push(format!("  {change}: {}", display_path(path)));
        }
    }
    cache.finish(repo, &index);

    let start = Instant::now();
    let untracked = untracked_files(repo, &index, &index_checksum, is_unresolved, &mut metrics)?;
    metrics.untracked_scan = start.elapsed();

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
    let output = if sections.is_empty() {
        "Working tree clean.\n".to_owned()
    } else {
        sections.join("\n")
    };
    Ok((output, metrics))
}

fn untracked_files(
    repo: &Repository,
    index: &Index,
    checksum: &blake3::Hash,
    is_unresolved: impl Fn(&str) -> bool,
    metrics: &mut StatusMetrics,
) -> Result<Vec<String>> {
    // WalkBuilder owns its predicate. Share the immutable cache with it
    // until traversal is complete, then learn entries for the next status.
    let state = Arc::new((UntrackedCache::load(repo, checksum), AtomicUsize::new(0)));
    let filter_state = Arc::clone(&state);
    let root = repo.clone();
    let walk = repo.worktree_walk(move |entry| {
        let (cache, skipped) = &*filter_state;
        if entry.file_type().is_some_and(|t| t.is_dir())
            && let Ok(key) = root.walked_key(entry.path())
            && cache.matches(&key, entry.path())
        {
            skipped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    });

    let mut candidates = BTreeSet::<PathBuf>::new();
    let mut untracked = BTreeSet::new();
    for entry in walk {
        let entry = entry?;
        if let Some(error) = entry.error() {
            return Err(error.clone().into());
        }
        metrics.untracked_entries_visited += 1;
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        if entry.file_type().is_some_and(|t| t.is_file()) {
            let key = repo.walked_key(path)?;
            if index.entries.contains_key(key.as_ref()) {
                continue;
            }
            if !is_unresolved(&key) {
                untracked.insert(key.into_owned());
            }
        }
        // A visible subdirectory, special file or untracked name rules its
        // parent out. The raw proof below also checks ignored children.
        if let Some(parent) = path.parent() {
            candidates.remove(parent);
        }
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            candidates.insert(path.to_owned());
        }
    }
    let (mut cache, skipped) = Arc::into_inner(state).expect("walk released its predicate");
    metrics.untracked_dirs_skipped = skipped.into_inner();
    for path in candidates {
        if let Ok(key) = repo.walked_key(&path) {
            cache.verify_leaf(&key, &path, index);
        }
    }
    cache.finish(repo);
    Ok(untracked
        .into_iter()
        .map(|p| format!("  {}", display_path(&p)))
        .collect())
}

fn working_change(
    repo: &Repository,
    path: &str,
    entry: &IndexEntry,
    cache: &mut StatusCache,
    content_reads: &mut usize,
) -> Result<Option<&'static str>> {
    let Some(meta) = repo.working_file(path)? else {
        return Ok(Some("deleted"));
    };
    if !entry.matches_size_and_mode(&meta) {
        return Ok(Some("modified"));
    }
    if cache.matches(path, entry, &meta) {
        return Ok(None);
    }
    // Bind the verified bytes and both stat samples to the same open file,
    // even if an editor replaces the directory entry during comparison.
    let file = File::open(repo.root().join(path))?;
    let before = file.metadata()?;
    if !before.is_file() || !entry.matches_size_and_mode(&before) {
        return Ok(Some("modified"));
    }
    let same = entry.matches_contents(&file)?;
    *content_reads += 1;
    if same {
        cache.record(path, entry, &before, &file.metadata()?);
    }
    Ok((!same).then_some("modified"))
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
        // Keep the fixture's fresh files in the ambiguous timestamp window,
        // including on a slow run that crosses a clock tick during setup.
        fs::File::options()
            .write(true)
            .open(repo.metadata_dir().join("index"))?
            .set_modified(std::time::UNIX_EPOCH)?;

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
