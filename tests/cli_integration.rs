use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use rvcs::object::{ObjectId, ObjectStore, Tree};
use tempfile::{TempDir, tempdir};

fn command(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvcs"));
    cmd.current_dir(dir)
        .env("RVCS_AUTHOR_NAME", "Test Author")
        .env("RVCS_AUTHOR_EMAIL", "test@example.org");
    cmd
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn run(dir: &Path, args: &[&str]) -> String {
    success(command(dir).args(args).output().unwrap())
}

fn fail(dir: &Path, args: &[&str]) -> String {
    let output = command(dir).args(args).output().unwrap();
    assert!(!output.status.success(), "unexpected success for {args:?}");
    String::from_utf8(output.stderr).unwrap()
}

fn repository() -> TempDir {
    let dir = tempdir().unwrap();
    run(dir.path(), &["init"]);
    dir
}

fn tip(dir: &Path, branch: &str) -> ObjectId {
    fs::read_to_string(dir.join(".rvcs/refs/heads").join(branch))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn committed_tree(dir: &Path) -> Tree {
    let store = ObjectStore::new(dir.join(".rvcs/objects"));
    let commit = store.read_commit(tip(dir, "main")).unwrap();
    store.read_tree(commit.tree).unwrap()
}

#[test]
fn init_creates_layout_and_empty_log() {
    let dir = tempdir().unwrap();
    run(dir.path(), &["init", "project"]);
    let project = dir.path().join("project");
    let meta = project.join(".rvcs");
    assert!(meta.join("objects").is_dir());
    assert!(meta.join("refs/heads").is_dir());
    assert_eq!(
        fs::read(meta.join("HEAD")).unwrap(),
        b"ref: refs/heads/main\n"
    );
    assert!(fs::read(meta.join("index")).unwrap().is_empty());
    assert_eq!(run(&project, &["log"]).trim(), "No commits yet.");
    fail(dir.path(), &["init", "project"]);
}

#[test]
fn nested_files_follow_the_full_workflow_from_a_subdirectory() {
    let repo = repository();
    let root = repo.path();
    let sub = root.join("notes");
    fs::create_dir_all(sub.join("nested")).unwrap();
    let path = sub.join("nested/file.txt");
    fs::write(&path, "first line\n").unwrap();
    run(&sub, &["add", "."]);
    let staged = run(&sub, &["diff", "--staged"]);
    for expected in [
        "--- a/notes/nested/file.txt",
        "+++ b/notes/nested/file.txt",
        "+first line",
    ] {
        assert!(staged.contains(expected), "{staged}");
    }
    run(&sub, &["commit", "-m", "first snapshot"]);
    let first = tip(root, "main");
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    assert!(store.read_commit(first).unwrap().parents.is_empty());
    assert!(run(root, &["diff", "--staged"]).is_empty());

    fs::write(&path, "updated second line\n").unwrap();
    fs::write(root.join("untracked.txt"), "not staged\n").unwrap();
    let working = run(&sub, &["diff"]);
    for expected in [
        "+++ b/notes/nested/file.txt",
        "-first line",
        "+updated second line",
    ] {
        assert!(working.contains(expected), "{working}");
    }
    assert!(!working.contains("untracked.txt"));
    run(&sub, &["add", "nested/file.txt"]);
    assert!(run(&sub, &["diff"]).is_empty());
    run(root, &["commit", "-m", "second snapshot"]);
    let second = tip(root, "main");
    assert_eq!(store.read_commit(second).unwrap().parents, vec![first]);
    let log = run(&sub, &["log"]);
    assert!(log.find("second snapshot").unwrap() < log.find("first snapshot").unwrap());
    let timestamp = store.read_commit(second).unwrap().timestamp;
    let date = jiff::Timestamp::from_second(timestamp).unwrap();
    assert!(
        log.lines()
            .any(|line| line.starts_with("Date:") && line.ends_with(&date.to_string()))
    );
    for expected in [
        first.to_string().as_str(),
        second.to_string().as_str(),
        "Test Author",
        "test@example.org",
    ] {
        assert!(log.contains(expected), "{log}");
    }
    let limited = run(root, &["log", "-n", "1"]);
    assert!(limited.contains("second snapshot"));
    assert!(!limited.contains("first snapshot"));
    assert!(
        fail(root, &["commit", "-m", "unchanged"])
            .to_lowercase()
            .contains("no changes")
    );
    assert_eq!(tip(root, "main"), second);
}

#[test]
fn stages_deletions_by_file_and_parent_directory() {
    let repo = repository();
    let root = repo.path();
    fs::create_dir(root.join("sub")).unwrap();
    for name in ["keep", "sub/a", "sub/b"] {
        fs::write(root.join(name), format!("{name}\n")).unwrap();
    }
    run(root, &["add", "."]);
    run(root, &["commit", "-m", "before deletion"]);
    fs::remove_file(root.join("sub/a")).unwrap();
    fs::remove_file(root.join("sub/b")).unwrap();
    let diff = run(root, &["diff"]);
    assert!(diff.contains("-sub/a") && diff.contains("-sub/b"), "{diff}");
    run(root, &["add", "sub/a"]);
    let staged = run(root, &["diff", "--staged"]);
    assert!(
        staged.contains("-sub/a") && !staged.contains("sub/b"),
        "{staged}"
    );
    run(root, &["add", "sub"]);
    let staged = run(root, &["diff", "--staged"]);
    assert!(staged.contains("-sub/b"), "{staged}");
    run(root, &["commit", "-m", "remove both files"]);
    let tree = committed_tree(root);
    assert_eq!(tree.entries.len(), 1);
    assert!(tree.entries.contains_key("keep"));
}

#[test]
fn binary_changes_are_reported_in_both_diff_modes() {
    let repo = repository();
    let root = repo.path();
    let path = root.join("data.bin");
    fs::write(&path, [0xff, 1]).unwrap();
    run(root, &["add", "data.bin"]);
    let staged = run(root, &["diff", "--staged"]);
    assert!(
        staged.to_lowercase().contains("binary") && staged.contains("data.bin"),
        "{staged}"
    );
    run(root, &["commit", "-m", "binary"]);
    fs::write(path, [0xff, 2, 3]).unwrap();
    let diff = run(root, &["diff"]);
    assert!(
        diff.to_lowercase().contains("binary") && diff.contains("data.bin"),
        "{diff}"
    );
    assert!(!diff.contains("@@"));
}

#[test]
fn directory_walk_respects_ignore_files_and_excludes_repository_metadata() {
    let repo = repository();
    let root = repo.path();
    let sub = root.join("src");
    fs::create_dir(&sub).unwrap();
    fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(sub.join(".rvcsignore"), "ignored.log\n").unwrap();
    for name in ["tracked", "discard.tmp", "ignored.log"] {
        fs::write(sub.join(name), name).unwrap();
    }
    run(root, &["add", "."]);
    run(root, &["commit", "-m", "ignored patterns"]);
    let tree = committed_tree(root);
    assert!(!tree.entries.contains_key(".rvcs"));
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    let src = store.read_tree(tree.entries["src"].id).unwrap();
    assert!(src.entries.contains_key("tracked"));
    assert!(!src.entries.contains_key("discard.tmp"));
    assert!(!src.entries.contains_key("ignored.log"));
}

#[test]
fn rejects_paths_outside_repository() {
    let parent = tempdir().unwrap();
    run(parent.path(), &["init", "inside"]);
    let root = parent.path().join("inside");
    let outside = parent.path().join("outside");
    fs::write(&outside, "outside\n").unwrap();
    fail(&root, &["add", "../outside"]);
    fail(&root, &["add", outside.to_str().unwrap()]);
    assert!(run(&root, &["diff", "--staged"]).is_empty());
}

#[cfg(unix)]
#[test]
fn symlinks_never_import_external_files() {
    use std::os::unix::fs::symlink;

    let repo = repository();
    let root = repo.path();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("file"), "external contents\n").unwrap();
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(root.join("dir/file"), "tracked contents\n").unwrap();
    run(root, &["add", "."]);
    run(root, &["commit", "-m", "tracked directory"]);
    fs::remove_dir_all(root.join("dir")).unwrap();
    symlink(outside.path(), root.join("dir")).unwrap();
    symlink(outside.path(), root.join(".rvcs/link")).unwrap();
    run(root, &["add", ".rvcs/link/file"]);
    fail(root, &["add", "dir/file"]);
    let diff = run(root, &["diff"]);
    assert!(diff.contains("-tracked contents"));
    assert!(!diff.contains("external contents"));
    run(root, &["add", "."]);
    assert_eq!(run(root, &["diff", "--staged"]), diff);
}

#[test]
fn commit_uses_current_branch_and_fallback_author() {
    let repo = repository();
    let root = repo.path();
    run(root, &["commit", "-m", "empty initial tree"]);
    let first = tip(root, "main");
    fs::copy(
        root.join(".rvcs/refs/heads/main"),
        root.join(".rvcs/refs/heads/topic"),
    )
    .unwrap();
    fs::write(root.join(".rvcs/HEAD"), "ref: refs/heads/topic\n").unwrap();
    fs::write(root.join("on_topic"), "hello\n").unwrap();
    run(root, &["add", "on_topic"]);
    success(
        command(root)
            .env_remove("RVCS_AUTHOR_NAME")
            .env_remove("RVCS_AUTHOR_EMAIL")
            .args(["commit", "-m", "topic change"])
            .output()
            .unwrap(),
    );
    assert_eq!(tip(root, "main"), first);
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    let commit = store.read_commit(tip(root, "topic")).unwrap();
    assert_eq!(commit.parents, vec![first]);
    assert_eq!(commit.author.name, "Unknown");
    assert_eq!(commit.author.email, "unknown@example.com");
}

#[cfg(unix)]
#[test]
fn add_reuses_matching_stat_but_rehashes_on_mode_change() {
    use rvcs::object::FileMode;
    use std::{os::unix::fs::PermissionsExt, time::UNIX_EPOCH};

    let repo = repository();
    let root = repo.path();
    let path = root.join("tool");
    let write_at_fixed_time = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
    };
    write_at_fixed_time(b"old\n");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    run(root, &["add", "tool"]);
    run(root, &["commit", "-m", "regular file"]);
    write_at_fixed_time(b"new\n");
    run(root, &["add", "tool"]);
    assert!(run(root, &["diff", "--staged"]).is_empty());
    assert!(run(root, &["diff"]).contains("+new"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    run(root, &["add", "tool"]);
    run(root, &["commit", "-m", "executable"]);
    let entry = committed_tree(root).entries["tool"];
    assert_eq!(entry.mode, FileMode::Executable);
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    assert_eq!(store.read_blob(entry.id).unwrap(), b"new\n");

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    run(root, &["add", "tool"]);
    assert!(run(root, &["diff", "--staged"]).is_empty());
    run(root, &["commit", "-m", "remove executable bit"]);
    let regular = committed_tree(root).entries["tool"];
    assert_eq!(regular.id, entry.id);
    assert_eq!(regular.mode, FileMode::Regular);
}

#[test]
fn status_before_first_commit_and_after_commit() {
    let repo = repository();
    let root = repo.path();
    assert_eq!(run(root, &["status"]), "Working tree clean.\n");
    fs::write(root.join("first"), "hello\n").unwrap();
    assert_eq!(run(root, &["status"]), "Untracked files:\n  first\n");
    run(root, &["add", "first"]);
    assert_eq!(
        run(root, &["status"]),
        "Changes to be committed:\n  added: first\n"
    );
    run(root, &["commit", "-m", "initial"]);
    assert_eq!(run(root, &["status"]), "Working tree clean.\n");
}

#[test]
fn status_reports_both_comparisons_and_untracked_paths_in_order() {
    let repo = repository();
    let root = repo.path();
    let sub = root.join("dir");
    fs::create_dir(&sub).unwrap();
    fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(sub.join(".rvcsignore"), "*.log\n").unwrap();
    for name in ["old", "dir/both", "dir/lost", "tracked.tmp"] {
        fs::write(root.join(name), "original\n").unwrap();
    }
    run(root, &["add", ".", "tracked.tmp"]);
    run(root, &["commit", "-m", "baseline"]);

    fs::write(root.join("added"), "added\n").unwrap();
    let both = sub.join("both");
    fs::write(&both, "staged\n").unwrap();
    fs::remove_file(root.join("old")).unwrap();
    run(root, &["add", "old", "dir/both", "added"]);

    // Same size and mtime as the staged version, with different bytes.
    let mtime = both.metadata().unwrap().modified().unwrap();
    fs::write(&both, "edited\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&both)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::remove_file(sub.join("lost")).unwrap();
    for name in [
        "tracked.tmp",
        "untracked.tmp",
        "dir/ignored.log",
        "dir/untracked",
        "another",
    ] {
        fs::write(root.join(name), "working copy\n").unwrap();
    }

    let index = root.join(".rvcs/index");
    let previous_index = fs::read(&index).unwrap();
    let previous_tip = tip(root, "main");
    assert_eq!(
        run(&sub, &["status"]),
        concat!(
            "Changes to be committed:\n",
            "  added: added\n",
            "  modified: dir/both\n",
            "  deleted: old\n",
            "\n",
            "Changes not staged for commit:\n",
            "  modified: dir/both\n",
            "  deleted: dir/lost\n",
            "  modified: tracked.tmp\n",
            "\n",
            "Untracked files:\n",
            "  another\n",
            "  dir/untracked\n",
        )
    );
    assert_eq!(fs::read(index).unwrap(), previous_index);
    assert_eq!(tip(root, "main"), previous_tip);
}

#[test]
fn status_keeps_parent_scans_and_staged_deletions_in_path_order() {
    let repo = repository();
    let root = repo.path();
    fs::create_dir_all(root.join("d/sub/deep")).unwrap();
    fs::create_dir(root.join("d2")).unwrap();
    for path in [
        "00-old",
        "d-note",
        "d/a",
        "d/sub/deep/a",
        "d/z",
        "d1-note",
        "d2/a",
        "zz-old",
    ] {
        fs::write(root.join(path), "initial\n").unwrap();
    }
    commit_all(root, "baseline");
    fs::remove_file(root.join("00-old")).unwrap();
    fs::remove_file(root.join("zz-old")).unwrap();
    fs::write(root.join("d/new"), "staged\n").unwrap();
    run(root, &["add", "00-old", "d/new", "zz-old"]);

    for path in ["d-note", "d/a", "d/z", "d2/a"] {
        fs::write(root.join(path), "working edit\n").unwrap();
    }
    fs::remove_file(root.join("d1-note")).unwrap();
    fs::remove_dir_all(root.join("d/sub")).unwrap();
    #[cfg(unix)]
    let outside = tempdir().unwrap();
    #[cfg(unix)]
    {
        fs::create_dir(outside.path().join("deep")).unwrap();
        fs::write(outside.path().join("deep/a"), "initial\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("d/sub")).unwrap();
    }

    assert_eq!(
        run(root, &["status"]),
        concat!(
            "Changes to be committed:\n",
            "  deleted: 00-old\n",
            "  added: d/new\n",
            "  deleted: zz-old\n\n",
            "Changes not staged for commit:\n",
            "  modified: d-note\n",
            "  modified: d/a\n",
            "  deleted: d/sub/deep/a\n",
            "  modified: d/z\n",
            "  deleted: d1-note\n",
            "  modified: d2/a\n",
        )
    );
}

#[test]
fn status_untracked_discovery_rechecks_directory_entries_and_index_membership() {
    let temp = repository();
    let root = temp.path();
    let sub = root.join("src/nested");
    fs::create_dir_all(&sub).unwrap();
    for name in ["keep", "old", "remove"] {
        fs::write(sub.join(name), name).unwrap();
    }
    commit_all(root, "all files tracked");
    assert_eq!(run(&sub, &["status"]), "Working tree clean.\n");

    fs::write(sub.join("new"), "new").unwrap();
    fs::rename(sub.join("old"), sub.join("renamed")).unwrap();
    fs::remove_file(sub.join("remove")).unwrap();
    assert_eq!(
        run(&sub, &["status"]),
        concat!(
            "Changes not staged for commit:\n  deleted: src/nested/old\n  deleted: src/nested/remove\n\n",
            "Untracked files:\n  src/nested/new\n  src/nested/renamed\n"
        )
    );
    fs::remove_file(sub.join("new")).unwrap();
    run(&sub, &["add", "."]);
    #[cfg(unix)]
    let cache_eligible = {
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let chain =
            [root.to_owned(), root.join("src"), sub.clone()].map(|path| path.metadata().unwrap());
        let eligible = chain
            .iter()
            .all(|m| m.dev() != 0 && m.ino() != 0 && m.ctime() > 0 && m.ctime_nsec() > 0);
        if eligible {
            // Directory timestamps from the current clock tick are ambiguous.
            let latest = chain
                .iter()
                .map(|m| m.ctime().max(m.mtime()))
                .max()
                .unwrap();
            let next_second = UNIX_EPOCH + Duration::from_secs(latest as u64 + 1);
            if let Ok(delay) = next_second.duration_since(SystemTime::now()) {
                std::thread::sleep(delay);
            }
        }
        eligible
    };
    let all_staged = concat!(
        "Changes to be committed:\n  deleted: src/nested/old\n",
        "  deleted: src/nested/remove\n  added: src/nested/renamed\n"
    );
    assert_eq!(run(&sub, &["status"]), all_staged);
    #[cfg(unix)]
    if cache_eligible {
        use rvcs::{commands::status::run_profiled, repo::Repository};
        let (report, metrics) = run_profiled(&Repository::discover(&sub).unwrap()).unwrap();
        assert_eq!(report, all_staged);
        assert!(metrics.untracked_dirs_skipped > 0, "{metrics:?}");
    }

    // Only the index changes. An all-tracked directory now contains an untracked file.
    let dir_mtime = sub.metadata().unwrap().modified().unwrap();
    run(&sub, &["restore", "--staged", "renamed"]);
    assert_eq!(sub.metadata().unwrap().modified().unwrap(), dir_mtime);
    assert_eq!(
        run(&sub, &["status"]),
        concat!(
            "Changes to be committed:\n  deleted: src/nested/old\n  deleted: src/nested/remove\n\n",
            "Untracked files:\n  src/nested/renamed\n"
        )
    );
}

#[test]
fn status_untracked_discovery_reloads_parent_and_nested_ignore_rules() {
    let temp = repository();
    let root = temp.path();
    let deep = root.join("src/deep");
    fs::create_dir_all(&deep).unwrap();
    let global = root.join(".gitignore");
    let local = root.join("src/.rvcsignore");
    fs::write(&global, "*.tmp\n").unwrap();
    fs::write(&local, "*.log\n").unwrap();
    for name in ["keep", "a.tmp", "b.log"] {
        fs::write(deep.join(name), name).unwrap();
    }
    commit_all(root, "ignore two files");
    assert_eq!(run(&deep, &["status"]), "Working tree clean.\n");

    // Rewrite each rule in place, preserving its size and mtime. The names in
    // src/deep are unchanged, but different files now pass the ignore filters.
    let dir_mtime = deep.metadata().unwrap().modified().unwrap();
    write_with_mtime(
        &global,
        b"*.zzz\n",
        global.metadata().unwrap().modified().unwrap(),
    );
    assert_eq!(
        run(&deep, &["status"]),
        "Changes not staged for commit:\n  modified: .gitignore\n\nUntracked files:\n  src/deep/a.tmp\n"
    );
    write_with_mtime(
        &local,
        b"*.xyz\n",
        local.metadata().unwrap().modified().unwrap(),
    );
    assert_eq!(deep.metadata().unwrap().modified().unwrap(), dir_mtime);
    assert_eq!(
        run(&deep, &["status"]),
        concat!(
            "Changes not staged for commit:\n  modified: .gitignore\n  modified: src/.rvcsignore\n\n",
            "Untracked files:\n  src/deep/a.tmp\n  src/deep/b.log\n"
        )
    );
}

#[cfg(unix)]
#[test]
fn status_untracked_discovery_handles_replaced_directories_without_following_links() {
    use std::os::unix::fs::symlink;
    let temp = repository();
    let root = temp.path();
    let sub = root.join("src");
    let replaced = root.join("docs");
    fs::create_dir_all(sub.join("nested/.rvcs")).unwrap();
    fs::write(sub.join("nested/.rvcs/private"), "metadata").unwrap();
    fs::write(sub.join("code"), "code").unwrap();
    fs::create_dir(&replaced).unwrap();
    fs::write(replaced.join("file"), "tracked").unwrap();
    commit_all(root, "original directories");
    assert_eq!(run(&sub, &["status"]), "Working tree clean.\n");

    let outside = tempdir().unwrap();
    fs::write(outside.path().join("foreign"), "external").unwrap();
    fs::remove_dir_all(&replaced).unwrap();
    symlink(outside.path(), &replaced).unwrap();
    assert_eq!(
        run(&sub, &["status"]),
        "Changes not staged for commit:\n  deleted: docs/file\n"
    );
    fs::remove_file(&replaced).unwrap();
    fs::write(&replaced, "a new regular file").unwrap();
    assert_eq!(
        run(&sub, &["status"]),
        "Changes not staged for commit:\n  deleted: docs/file\n\nUntracked files:\n  docs\n"
    );
}

fn write_with_mtime(path: &Path, bytes: &[u8], mtime: std::time::SystemTime) {
    fs::write(path, bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn warmed_status_cache_observes_same_stat_edits_replacements_and_index_changes() {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use rvcs::{commands::status::run_measured, repo::Repository};

    let temp = repository();
    let root = temp.path();
    let repo = Repository::discover(root).unwrap();
    let edited = root.join("edited");
    let replaced = root.join("replaced");
    let staged = root.join("staged");
    let baseline = UNIX_EPOCH + Duration::new(1_600_000_000, 123_456_789);
    for path in [&edited, &replaced, &staged] {
        write_with_mtime(path, b"base", baseline);
    }
    commit_all(root, "baseline");
    write_with_mtime(&staged, b"next", baseline + Duration::from_secs(1));

    // Publish the index in a later filesystem-clock second than the fixture's
    // newest ctime so the clean files are eligible for a verified cache hit.
    let latest = staged.metadata().unwrap().ctime() as u64;
    let next_second = UNIX_EPOCH + Duration::from_secs(latest + 1);
    if let Ok(delay) = next_second.duration_since(SystemTime::now()) {
        std::thread::sleep(delay + Duration::from_millis(10));
    }
    run(root, &["add", "staged"]);
    let staged_only = "Changes to be committed:\n  modified: staged\n";
    assert_eq!(run(root, &["status"]), staged_only);
    // On filesystems with coarse ctime or no inode identity, the verified
    // shortcut is unavailable. Those files still require one content read.
    let unsupported = [&edited, &replaced, &staged]
        .iter()
        .filter(|path| {
            let meta = path.metadata().unwrap();
            meta.ino() == 0 || meta.ctime_nsec() == 0
        })
        .count();
    assert_eq!(
        run_measured(&repo).unwrap(),
        (staged_only.to_owned(), unsupported)
    );

    write_with_mtime(&edited, b"edit", baseline);
    assert_eq!(
        run(root, &["status"]),
        format!("{staged_only}\nChanges not staged for commit:\n  modified: edited\n")
    );

    // Replace a verified file with a different inode but the same size and mtime.
    // add's whole-second stat shortcut keeps the original blob and republishes the index.
    let replacement = root.join("replacement.tmp");
    write_with_mtime(&replacement, b"diff", baseline);
    let old_inode = replaced.metadata().unwrap().ino();
    fs::rename(replacement, &replaced).unwrap();
    if old_inode != 0 {
        assert_ne!(replaced.metadata().unwrap().ino(), old_inode);
    }
    fs::write(root.join("also-staged"), b"new file").unwrap();
    run(root, &["add", "replaced", "also-staged"]);
    let both_staged = "Changes to be committed:\n  added: also-staged\n  modified: staged\n";
    assert_eq!(
        run(root, &["status"]),
        format!(
            "{both_staged}\nChanges not staged for commit:\n  modified: edited\n  modified: replaced\n"
        )
    );

    // The working file for "staged" still has the verified bytes and stat. Its
    // index now refers to a different blob, so the old proof cannot be reused.
    run(root, &["restore", "--staged", "staged"]);
    assert_eq!(
        run(root, &["status"]),
        concat!(
            "Changes to be committed:\n  added: also-staged\n\n",
            "Changes not staged for commit:\n  modified: edited\n  modified: replaced\n  modified: staged\n"
        )
    );
}

#[test]
fn legacy_index_falls_back_to_content_reads_with_missing_or_corrupt_status_cache() {
    use std::{collections::BTreeMap, time::UNIX_EPOCH};

    use rvcs::{commands::status::run_measured, object::FileMode, repo::Repository};

    let temp = repository();
    let root = temp.path();
    let repo = Repository::discover(root).unwrap();
    let path = root.join("tracked");
    write_with_mtime(&path, b"base", UNIX_EPOCH);
    commit_all(root, "baseline");
    let id = committed_tree(root).entries["tracked"].id;

    // The original postcard format is a flat map, with index entry fields in
    // the order (object ID, mode, mtime in seconds, size) and no cache fields.
    let legacy = postcard::to_stdvec(&BTreeMap::from([(
        "tracked",
        (id, FileMode::Regular, 0_i64, 4_u64),
    )]))
    .unwrap();
    let index = root.join(".rvcs/index");
    let cache = root.join(".rvcs/status-cache");
    fs::write(&index, &legacy).unwrap();
    write_with_mtime(&path, b"edit", UNIX_EPOCH);
    let expected = "Changes not staged for commit:\n  modified: tracked\n";
    for corrupt in [false, true] {
        if corrupt {
            fs::write(&cache, b"invalid status cache").unwrap();
        } else if cache.exists() {
            fs::remove_file(&cache).unwrap();
        }
        assert_eq!(run_measured(&repo).unwrap(), (expected.to_owned(), 1));
        assert_eq!(run(root, &["status"]), expected);
        assert_eq!(fs::read(&index).unwrap(), legacy);
    }
}

#[cfg(unix)]
#[test]
fn status_reports_mode_only_changes() {
    use std::os::unix::fs::PermissionsExt;

    let repo = repository();
    let root = repo.path();
    let file = root.join("script");
    fs::write(&file, "run\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    run(root, &["add", "script"]);
    run(root, &["commit", "-m", "regular"]);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        run(root, &["status"]),
        "Changes not staged for commit:\n  modified: script\n"
    );
    run(root, &["add", "script"]);
    assert_eq!(
        run(root, &["status"]),
        "Changes to be committed:\n  modified: script\n"
    );
}

#[test]
fn branch_lists_sorted_names_and_creates_refs_from_head() {
    let repo = repository();
    let root = repo.path();
    assert_eq!(run(root, &["branch"]), "* main\n");
    fail(root, &["branch", "unborn"]);
    run(root, &["commit", "-m", "initial"]);
    run(root, &["branch", "topic"]);
    run(root, &["branch", "alpha"]);
    assert_eq!(run(root, &["branch"]), "  alpha\n* main\n  topic\n");
    assert_eq!(tip(root, "topic"), tip(root, "main"));
    for invalid in ["topic", "../outside", ".", ""] {
        fail(root, &["branch", invalid]);
    }
    fail(root, &["checkout", "missing"]);
    fail(root, &["checkout", "../outside"]);
    run(root, &["checkout", "topic"]);
    assert_eq!(run(root, &["branch"]), "  alpha\n  main\n* topic\n");
}

#[test]
fn checkout_restores_branch_tree_and_preserves_unrelated_local_changes() {
    let repo = repository();
    let root = repo.path();
    let swap = root.join("swap");
    let payload = root.join("payload");
    for name in ["swap", "only-main", "staged", "unstaged"] {
        fs::write(root.join(name), "baseline\n").unwrap();
    }
    fs::write(&payload, [0xff, 1]).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o644)).unwrap();
    }
    run(root, &["add", "."]);
    run(root, &["commit", "-m", "base commit"]);
    run(root, &["branch", "topic"]);
    run(root, &["checkout", "topic"]);
    fs::remove_file(&swap).unwrap();
    fs::create_dir(&swap).unwrap();
    fs::write(swap.join("nested"), "topic\n").unwrap();
    fs::remove_file(root.join("only-main")).unwrap();
    fs::write(&payload, [0xff, 0, 2]).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o755)).unwrap();
    }
    run(root, &["add", "."]);
    run(root, &["commit", "-m", "topic commit"]);
    let topic = tip(root, "topic");

    run(root, &["checkout", "main"]);
    assert_eq!(fs::read(&swap).unwrap(), b"baseline\n");
    assert_eq!(fs::read(&payload).unwrap(), [0xff, 1]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(payload.metadata().unwrap().permissions().mode() & 0o111, 0);
    }
    assert!(root.join("only-main").is_file());
    assert_eq!(run(root, &["status"]), "Working tree clean.\n");
    fs::write(root.join("just-main"), "specific to main\n").unwrap();
    run(root, &["add", "just-main"]);
    run(root, &["commit", "-m", "main commit"]);
    assert!(!run(root, &["log"]).contains("topic commit"));
    assert_eq!(tip(root, "topic"), topic);

    fs::write(root.join("staged"), "staged local contents\n").unwrap();
    run(root, &["add", "staged"]);
    fs::write(root.join("unstaged"), "unstaged local contents\n").unwrap();
    fs::write(root.join("scratch"), "untracked\n").unwrap();
    let previous_status = run(root, &["status"]);
    run(root, &["checkout", "topic"]);
    assert_eq!(fs::read(swap.join("nested")).unwrap(), b"topic\n");
    assert_eq!(fs::read(&payload).unwrap(), [0xff, 0, 2]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(payload.metadata().unwrap().permissions().mode() & 0o111, 0);
    }
    assert!(!root.join("only-main").exists());
    assert!(!root.join("just-main").exists());
    assert_eq!(run(root, &["status"]), previous_status);
    assert!(run(root, &["diff", "--staged"]).contains("+staged local contents"));
    assert_eq!(
        fs::read(root.join("unstaged")).unwrap(),
        b"unstaged local contents\n"
    );
    assert_eq!(fs::read(root.join("scratch")).unwrap(), b"untracked\n");
    let log = run(root, &["log"]);
    assert!(log.contains("topic commit") && !log.contains("main commit"));
}

// Every rejected switch must leave earlier, unrelated paths and repository state intact.
fn expect_checkout_conflict(root: &Path) {
    let index = fs::read(root.join(".rvcs/index")).unwrap();
    let head = fs::read(root.join(".rvcs/HEAD")).unwrap();
    let previous_status = run(root, &["status"]);
    fail(root, &["checkout", "target"]);
    assert_eq!(fs::read(root.join(".rvcs/index")).unwrap(), index);
    assert_eq!(fs::read(root.join(".rvcs/HEAD")).unwrap(), head);
    assert_eq!(fs::read(root.join("a-safe")).unwrap(), b"base\n");
    assert_eq!(run(root, &["status"]), previous_status);
}

#[test]
fn checkout_rejects_overwrites_without_partial_application() {
    let repo = repository();
    let root = repo.path();
    for name in ["a-safe", "tracked"] {
        fs::write(root.join(name), "base\n").unwrap();
    }
    fs::create_dir(root.join("tree")).unwrap();
    fs::write(root.join("tree/base"), "tracked child\n").unwrap();
    fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
    run(root, &["add", "."]);
    run(root, &["commit", "-m", "base"]);
    run(root, &["branch", "target"]);
    run(root, &["checkout", "target"]);
    fs::remove_dir_all(root.join("tree")).unwrap();
    fs::create_dir(root.join("parent")).unwrap();
    for name in ["a-safe", "tracked", "tree", "parent/leaf", "target.tmp"] {
        fs::write(root.join(name), "target version\n").unwrap();
    }
    run(root, &["add", ".", "target.tmp"]);
    run(root, &["commit", "-m", "target"]);
    run(root, &["checkout", "main"]);

    let tracked = root.join("tracked");
    fs::write(&tracked, "local change\n").unwrap();
    expect_checkout_conflict(root);
    run(root, &["add", "tracked"]);
    expect_checkout_conflict(root);
    assert_eq!(fs::read(&tracked).unwrap(), b"local change\n");
    fs::write(&tracked, "base\n").unwrap();
    run(root, &["add", "tracked"]);
    fs::remove_file(&tracked).unwrap();
    expect_checkout_conflict(root);
    assert!(!tracked.exists());
    fs::write(&tracked, "base\n").unwrap();

    // A staged child can obstruct a target file even after it disappears from disk.
    let staged_dir = root.join("target.tmp");
    fs::create_dir(&staged_dir).unwrap();
    fs::write(staged_dir.join("local"), "only in index\n").unwrap();
    run(root, &["add", "target.tmp/local"]);
    fs::remove_dir_all(&staged_dir).unwrap();
    expect_checkout_conflict(root);
    assert!(run(root, &["diff", "--staged"]).contains("+only in index"));
    run(root, &["add", "target.tmp/local"]);

    if root.join("parent").is_dir() {
        fs::remove_dir(root.join("parent")).unwrap();
    }
    // Include an ignored file, an obstructing parent file, and an extra file in a tracked directory.
    for obstruction in ["target.tmp", "parent", "tree/untracked"] {
        let path = root.join(obstruction);
        fs::write(&path, "local contents\n").unwrap();
        expect_checkout_conflict(root);
        assert_eq!(fs::read(&path).unwrap(), b"local contents\n");
        fs::remove_file(path).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = tempdir().unwrap();
        let leaf = outside.path().join("leaf");
        fs::write(&leaf, "external contents\n").unwrap();
        symlink(outside.path(), root.join("parent")).unwrap();
        expect_checkout_conflict(root);
        assert_eq!(fs::read_link(root.join("parent")).unwrap(), outside.path());
        assert_eq!(fs::read(leaf).unwrap(), b"external contents\n");
    }
}

fn commit_all(root: &Path, message: &str) {
    run(root, &["add", "."]);
    run(root, &["commit", "-m", message]);
}

fn merge_repository(base: &[u8]) -> TempDir {
    let repo = repository();
    fs::write(repo.path().join("file"), base).unwrap();
    commit_all(repo.path(), "base");
    run(repo.path(), &["branch", "topic"]);
    repo
}

fn object_count(root: &Path) -> usize {
    fs::read_dir(root.join(".rvcs/objects"))
        .unwrap()
        .map(|prefix| fs::read_dir(prefix.unwrap().path()).unwrap().count())
        .sum()
}

#[test]
fn merge_fast_forwards_only_the_current_branch_without_a_new_commit() {
    let repo = merge_repository(b"base\n");
    let root = repo.path();
    run(root, &["branch", "original"]);
    let base = tip(root, "main");
    run(root, &["checkout", "topic"]);
    fs::write(root.join("file"), "topic contents\n").unwrap();
    commit_all(root, "topic commit");
    let topic = tip(root, "topic");
    run(root, &["checkout", "main"]);

    let before = object_count(root);
    assert!(run(root, &["merge", "topic"]).contains("Fast-forward"));
    assert_eq!(tip(root, "main"), topic);
    assert_eq!(tip(root, "topic"), topic);
    assert_eq!(tip(root, "original"), base);
    assert_eq!(
        fs::read(root.join(".rvcs/HEAD")).unwrap(),
        b"ref: refs/heads/main\n"
    );
    assert_eq!(fs::read(root.join("file")).unwrap(), b"topic contents\n");
    assert_eq!(run(root, &["status"]), "Working tree clean.\n");
    for branch in ["topic", "original"] {
        assert!(run(root, &["merge", branch]).contains("Already up to date"));
    }
    assert_eq!(object_count(root), before);
}

#[test]
fn divergent_merge_combines_lines_and_paths_and_preserves_local_changes() {
    let repo = merge_repository(b"first\nmiddle\nlast\n");
    let root = repo.path();
    run(root, &["checkout", "topic"]);
    fs::write(root.join("file"), "first\nmiddle\nlast from topic\n").unwrap();
    fs::write(root.join("topic-only"), "from topic\n").unwrap();
    commit_all(root, "topic side");
    let theirs = tip(root, "topic");
    run(root, &["checkout", "main"]);
    fs::write(root.join("file"), "first from main\nmiddle\nlast\n").unwrap();
    fs::write(root.join("main-only"), "from main\n").unwrap();
    commit_all(root, "main side");
    let ours = tip(root, "main");

    fs::write(root.join("local"), "staged local bytes\n").unwrap();
    run(root, &["add", "local"]);
    fs::write(root.join("local"), "unstaged local bytes\n").unwrap();
    fs::write(root.join("untracked"), "private\n").unwrap();
    let status = run(root, &["status"]);
    assert!(run(root, &["merge", "topic"]).contains("Merge"));
    let id = tip(root, "main");
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    assert_eq!(store.read_commit(id).unwrap().parents, [ours, theirs]);
    assert_eq!(tip(root, "topic"), theirs);
    let tree = committed_tree(root);
    assert_eq!(
        tree.entries.keys().map(String::as_str).collect::<Vec<_>>(),
        ["file", "main-only", "topic-only"]
    );
    for (name, expected) in [
        ("file", "first from main\nmiddle\nlast from topic\n"),
        ("main-only", "from main\n"),
        ("topic-only", "from topic\n"),
    ] {
        assert_eq!(fs::read(root.join(name)).unwrap(), expected.as_bytes());
        assert_eq!(
            store.read_blob(tree.entries[name].id).unwrap(),
            expected.as_bytes()
        );
    }
    assert_eq!(run(root, &["status"]), status);
    assert!(run(root, &["diff", "--staged"]).contains("+staged local bytes"));
    assert_eq!(
        fs::read(root.join("local")).unwrap(),
        b"unstaged local bytes\n"
    );
    assert_eq!(fs::read(root.join("untracked")).unwrap(), b"private\n");

    // The source branch is reachable specifically through the second parent.
    assert!(run(root, &["merge", "topic"]).contains("Already up to date"));
    assert_eq!(tip(root, "main"), id);
}

fn expect_merge_failure(root: &Path) -> String {
    let metadata = || {
        ["HEAD", "index", "refs/heads/main", "refs/heads/topic"]
            .map(|name| fs::read(root.join(".rvcs").join(name)).unwrap())
    };
    let previous = metadata();
    let previous_status = run(root, &["status"]);
    let error = fail(root, &["merge", "topic"]);
    assert_eq!(metadata(), previous);
    assert_eq!(run(root, &["status"]), previous_status);
    assert!(!root.join("a-topic-file").exists());
    error
}

#[test]
fn divergent_merge_reports_text_binary_delete_and_directory_conflicts() {
    enum SourceEdit {
        File(&'static [u8]),
        Delete,
        Directory,
    }
    let cases: [(&[u8], &[u8], SourceEdit); 4] = [
        (
            b"base line\n",
            b"line on main\n",
            SourceEdit::File(b"line from topic\n"),
        ),
        (&[0xff], &[0xff, 1], SourceEdit::File(&[0xff, 2, 3])),
        (b"tracked\n", b"edited on main\n", SourceEdit::Delete),
        (b"tracked\n", b"edited on main\n", SourceEdit::Directory),
    ];
    for (base, main, topic) in cases {
        let repo = merge_repository(base);
        let root = repo.path();
        let file = if matches!(topic, SourceEdit::Directory) {
            root.join("both-added")
        } else {
            root.join("file")
        };
        run(root, &["checkout", "topic"]);
        match topic {
            SourceEdit::File(bytes) => fs::write(&file, bytes).unwrap(),
            SourceEdit::Delete => fs::remove_file(&file).unwrap(),
            SourceEdit::Directory => {
                fs::create_dir(&file).unwrap();
                fs::write(file.join("nested"), "a child\n").unwrap();
            }
        }
        fs::write(root.join("a-topic-file"), "from topic\n").unwrap();
        commit_all(root, "topic change");
        run(root, &["checkout", "main"]);
        if file.is_dir() {
            fs::remove_dir(&file).unwrap();
        }
        fs::write(&file, main).unwrap();
        commit_all(root, "conflicting main change");
        let before = tip(root, "main");
        let error = fail(root, &["merge", "topic"]);
        assert!(error.to_lowercase().contains("conflict"), "{error}");
        assert_eq!(tip(root, "main"), before);
        let name = file.file_name().unwrap().to_str().unwrap();
        assert!(unmerged_paths(root).iter().any(|path| path == name));
        assert_eq!(
            fs::read(root.join("a-topic-file")).unwrap(),
            b"from topic\n"
        );
        run(root, &["merge", "--abort"]);
        assert_eq!(fs::read(&file).unwrap(), main);
        assert!(!root.join("a-topic-file").exists());
    }
}

#[test]
fn merge_rejects_overlapping_local_changes_and_ignored_untracked_files() {
    let repo = merge_repository(b"base\n");
    let root = repo.path();
    run(root, &["checkout", "topic"]);
    for path in ["file", "a-topic-file", "private.tmp"] {
        fs::write(root.join(path), "topic contents\n").unwrap();
    }
    commit_all(root, "source files");
    run(root, &["checkout", "main"]);

    let file = root.join("file");
    fs::write(&file, "my work in progress\n").unwrap();
    expect_merge_failure(root);
    assert_eq!(fs::read(&file).unwrap(), b"my work in progress\n");
    run(root, &["add", "file"]);
    expect_merge_failure(root);
    assert_eq!(fs::read(&file).unwrap(), b"my work in progress\n");
    fs::write(&file, "base\n").unwrap();
    run(root, &["add", "file"]);

    fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(root.join("private.tmp"), "local ignored data\n").unwrap();
    expect_merge_failure(root);
    assert_eq!(
        fs::read(root.join("private.tmp")).unwrap(),
        b"local ignored data\n"
    );
    assert_eq!(fs::read(file).unwrap(), b"base\n");
}

#[test]
fn second_merge_uses_previous_source_commit_as_base_for_revert() {
    let original = "first\nmiddle\nlast\n";
    let repo = merge_repository(original.as_bytes());
    let root = repo.path();
    let file = root.join("file");
    run(root, &["checkout", "topic"]);
    fs::write(&file, "first\nmiddle\nlast from topic\n").unwrap();
    commit_all(root, "topic edits last line");
    run(root, &["checkout", "main"]);
    fs::write(&file, "first from main\nmiddle\nlast\n").unwrap();
    commit_all(root, "main edits first line");
    run(root, &["merge", "topic"]);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "first from main\nmiddle\nlast from topic\n"
    );
    let first_merge = tip(root, "main");

    run(root, &["checkout", "topic"]);
    fs::write(&file, original).unwrap();
    commit_all(root, "topic reverts last line");
    let reverted_topic = tip(root, "topic");
    run(root, &["checkout", "main"]);
    run(root, &["merge", "topic"]);
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "first from main\nmiddle\nlast\n"
    );
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    let merged = store.read_commit(tip(root, "main")).unwrap();
    assert_eq!(merged.parents, [first_merge, reverted_topic]);
    assert_eq!(run(root, &["status"]), "Working tree clean.\n");
}

#[test]
fn criss_cross_merge_combines_both_best_common_ancestors() {
    let repo = merge_repository(b"common root\n");
    let root = repo.path();
    fs::write(root.join("x"), "original x\n").unwrap();
    commit_all(root, "left adds x");
    run(root, &["branch", "left-original"]);
    run(root, &["checkout", "topic"]);
    fs::write(root.join("y"), "original y\n").unwrap();
    commit_all(root, "right adds y");
    run(root, &["branch", "right-original"]);

    // Both merges share the original left and right tips but neither merge contains the other.
    run(root, &["merge", "left-original"]);
    fs::write(root.join("x"), "right edits x\n").unwrap();
    commit_all(root, "right edits x");
    let right = tip(root, "topic");
    run(root, &["checkout", "main"]);
    run(root, &["merge", "right-original"]);
    fs::write(root.join("y"), "left edits y\n").unwrap();
    commit_all(root, "left edits y");
    let left = tip(root, "main");

    run(root, &["merge", "topic"]);
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    let merge = store.read_commit(tip(root, "main")).unwrap();
    assert_eq!(merge.parents, [left, right]);
    for (path, expected) in [("x", "right edits x\n"), ("y", "left edits y\n")] {
        assert_eq!(fs::read_to_string(root.join(path)).unwrap(), expected);
    }
    assert_eq!(run(root, &["status"]), "Working tree clean.\n");
}

fn unmerged_paths(root: &Path) -> Vec<String> {
    let status = run(root, &["status"]);
    status
        .split("\n\n")
        .filter_map(|section| section.strip_prefix("Unmerged paths:\n"))
        .flat_map(str::lines)
        .map(|line| line.split_whitespace().last().unwrap().to_owned())
        .collect()
}

fn repository_with_conflicting_tips() -> TempDir {
    let repo = repository();
    let root = repo.path();
    for (path, contents) in [
        ("story", "header\nbefore\nbase choice\nafter\nfooter\n"),
        ("other", "another choice\n"),
        ("auto", "left\nmiddle\nright\n"),
        ("private", "committed contents\n"),
    ] {
        fs::write(root.join(path), contents).unwrap();
    }
    commit_all(root, "base");
    run(root, &["branch", "topic"]);
    run(root, &["checkout", "topic"]);
    for (path, contents) in [
        (
            "story",
            "header\nbefore\ntopic choice\nafter\ntopic footer\n",
        ),
        ("other", "topic version\n"),
        ("auto", "left\nmiddle\ntopic right\n"),
        ("incoming", "new from topic\n"),
    ] {
        fs::write(root.join(path), contents).unwrap();
    }
    commit_all(root, "topic changes");
    run(root, &["checkout", "main"]);
    for (path, contents) in [
        ("story", "main header\nbefore\nmain choice\nafter\nfooter\n"),
        ("other", "main version\n"),
        ("auto", "main left\nmiddle\nright\n"),
    ] {
        fs::write(root.join(path), contents).unwrap();
    }
    commit_all(root, "main changes");
    fs::write(root.join("private"), "private staged version\n").unwrap();
    run(root, &["add", "private"]);
    fs::write(root.join("private"), "private working version\n").unwrap();
    fs::write(root.join("untracked"), [0xff, 4, 5]).unwrap();
    repo
}

#[test]
fn merge_continue_uses_staged_resolutions_and_the_original_two_parents() {
    let repo = repository_with_conflicting_tips();
    let root = repo.path();
    let parents = [tip(root, "main"), tip(root, "topic")];
    fail(root, &["merge", "--continue"]);
    fail(root, &["merge", "--abort"]);
    fail(root, &["merge", "topic"]);
    assert_eq!(unmerged_paths(root), ["other", "story"]);
    assert_eq!(
        fs::read_to_string(root.join("story")).unwrap(),
        concat!(
            "main header\nbefore\n",
            "<<<<<<< HEAD\nmain choice\n=======\ntopic choice\n>>>>>>> topic\n",
            "after\ntopic footer\n",
        )
    );
    fail(root, &["merge", "topic"]);
    fail(root, &["merge", "--abort", "topic"]);
    fail(root, &["merge", "--continue", "--abort"]);
    fail(root, &["merge", "--continue"]);
    fs::write(root.join("story"), "my staged resolution\n").unwrap();
    run(root, &["add", "story"]);
    assert_eq!(unmerged_paths(root), ["other"]);
    fail(root, &["merge", "--continue"]);
    assert_eq!(tip(root, "main"), parents[0]);

    // The user explicitly stages "other" as-is and edits "story" again after staging it.
    let other = fs::read(root.join("other")).unwrap();
    assert!(String::from_utf8_lossy(&other).contains("<<<<<<< HEAD"));
    run(root, &["add", "other"]);
    fs::write(root.join("story"), "a later working edit\n").unwrap();
    run(root, &["merge", "--continue"]);
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    let commit = store.read_commit(tip(root, "main")).unwrap();
    assert_eq!(commit.parents, parents);
    assert_eq!(tip(root, "topic"), parents[1]);
    let tree = store.read_tree(commit.tree).unwrap();
    for (path, expected) in [
        ("story", b"my staged resolution\n".as_slice()),
        ("other", other.as_slice()),
        ("auto", b"main left\nmiddle\ntopic right\n".as_slice()),
        ("incoming", b"new from topic\n".as_slice()),
        ("private", b"committed contents\n".as_slice()),
    ] {
        assert_eq!(store.read_blob(tree.entries[path].id).unwrap(), expected);
    }
    assert!(!tree.entries.contains_key("untracked"));
    assert!(run(root, &["diff", "--staged"]).contains("+private staged version"));
    assert_eq!(
        fs::read(root.join("story")).unwrap(),
        b"a later working edit\n"
    );
    assert!(unmerged_paths(root).is_empty());
    fail(root, &["merge", "--continue"]);
    fail(root, &["merge", "--abort"]);
}

#[test]
fn abort_restores_original_index_and_worktree_after_partial_resolution() {
    let repo = repository_with_conflicting_tips();
    let root = repo.path();
    let paths = [
        ".rvcs/index",
        ".rvcs/HEAD",
        ".rvcs/refs/heads/main",
        ".rvcs/refs/heads/topic",
        "story",
        "other",
        "auto",
        "private",
        "untracked",
    ];
    let snapshot = || paths.map(|path| fs::read(root.join(path)).unwrap());
    let before = snapshot();
    let original_status = run(root, &["status"]);
    fail(root, &["merge", "topic"]);
    assert_eq!(
        fs::read(root.join("auto")).unwrap(),
        b"main left\nmiddle\ntopic right\n"
    );
    assert!(root.join("incoming").is_file());
    fs::write(root.join("story"), "manual partial resolution\n").unwrap();
    run(root, &["add", "story"]);
    assert_eq!(unmerged_paths(root), ["other"]);
    run(root, &["merge", "--abort"]);

    assert_eq!(snapshot(), before);
    assert_eq!(run(root, &["status"]), original_status);
    assert!(!root.join("incoming").exists());
    fail(root, &["merge", "--abort"]);
}

#[test]
fn add_can_resolve_a_modify_delete_conflict_by_keeping_a_deletion() {
    let repo = merge_repository(b"original\n");
    let root = repo.path();
    let file = root.join("file");
    run(root, &["checkout", "topic"]);
    fs::write(&file, "modified on topic\n").unwrap();
    commit_all(root, "modify");
    run(root, &["checkout", "main"]);
    fs::remove_file(&file).unwrap();
    commit_all(root, "delete");
    fail(root, &["merge", "topic"]);
    assert_eq!(unmerged_paths(root), ["file"]);
    if file.exists() {
        fs::remove_file(&file).unwrap();
    }
    run(root, &["add", "file"]);
    run(root, &["merge", "--continue"]);
    assert!(!committed_tree(root).entries.contains_key("file"));
    assert_eq!(run(root, &["status"]), "Working tree clean.\n");
}

#[test]
fn conflicting_criss_cross_resolutions_start_a_resumable_final_merge() {
    let repo = merge_repository(b"begin\nbase\nend\n");
    let root = repo.path();
    let file = root.join("file");
    fs::write(&file, "begin\nleft original\nend\n").unwrap();
    commit_all(root, "left edits the shared line");
    run(root, &["branch", "left-original"]);
    run(root, &["checkout", "topic"]);
    fs::write(&file, "begin\nright original\nend\n").unwrap();
    commit_all(root, "right edits the shared line");
    run(root, &["branch", "right-original"]);

    let resolve = |source: &str, contents: &str| {
        fail(root, &["merge", source]);
        assert_eq!(unmerged_paths(root), ["file"]);
        fs::write(&file, contents).unwrap();
        run(root, &["add", "file"]);
        run(root, &["merge", "--continue"]);
    };
    resolve("left-original", "begin\nright resolution\nend\n");
    let right = tip(root, "topic");
    run(root, &["checkout", "main"]);
    resolve("right-original", "begin\nleft resolution\nend\n");
    let left = tip(root, "main");

    fail(root, &["merge", "topic"]);
    assert_eq!(unmerged_paths(root), ["file"]);
    let markers = fs::read_to_string(&file).unwrap();
    for fragment in [
        "<<<<<<< HEAD",
        "left resolution",
        "=======",
        "right resolution",
        ">>>>>>> topic",
    ] {
        assert!(markers.contains(fragment), "{markers}");
    }
    fs::write(&file, "begin\nfinal resolution\nend\n").unwrap();
    run(root, &["add", "file"]);
    run(root, &["merge", "--continue"]);
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    let merged = store.read_commit(tip(root, "main")).unwrap();
    assert_eq!(merged.parents, [left, right]);
    assert_eq!(run(root, &["status"]), "Working tree clean.\n");
}

#[test]
fn abort_recovers_untracked_contents_inside_a_replaced_conflict_directory() {
    let repo = merge_repository(b"common\n");
    let root = repo.path();
    run(root, &["checkout", "topic"]);
    fs::write(root.join("shape"), "regular file\n").unwrap();
    commit_all(root, "topic adds a file");
    run(root, &["checkout", "main"]);
    let shape = root.join("shape");
    fs::create_dir(&shape).unwrap();
    fs::write(shape.join("tracked"), "tracked child\n").unwrap();
    commit_all(root, "main adds a directory");
    fs::write(shape.join("local.bin"), [0xff, 2, 5]).unwrap();
    let index = fs::read(root.join(".rvcs/index")).unwrap();

    fail(root, &["merge", "topic"]);
    assert_eq!(unmerged_paths(root), ["shape"]);
    fs::remove_dir_all(&shape).unwrap();
    fs::write(&shape, "proposed resolution\n").unwrap();
    run(root, &["add", "shape"]);
    run(root, &["merge", "--abort"]);
    assert_eq!(fs::read(shape.join("tracked")).unwrap(), b"tracked child\n");
    assert_eq!(fs::read(shape.join("local.bin")).unwrap(), [0xff, 2, 5]);
    assert_eq!(fs::read(root.join(".rvcs/index")).unwrap(), index);
}

#[test]
fn restore_staged_before_first_commit_preserves_worktree_and_validates_all_paths() {
    let repo = repository();
    let root = repo.path();
    fs::write(root.join("first"), [0xff, 1, 2]).unwrap();
    fs::write(root.join("second"), "also staged\n").unwrap();
    run(root, &["add", "."]);
    let index = root.join(".rvcs/index");
    let original = fs::read(&index).unwrap();
    fail(root, &["restore"]);
    fail(root, &["restore", "--staged"]);
    fail(root, &["restore", "--staged", "first", "../outside"]);
    assert_eq!(fs::read(index).unwrap(), original);

    let first = root.join("first");
    let mtime = first.metadata().unwrap().modified().unwrap();
    run(root, &["restore", "--staged", "first"]);
    assert_eq!(fs::read(&first).unwrap(), [0xff, 1, 2]);
    assert_eq!(first.metadata().unwrap().modified().unwrap(), mtime);
    assert_eq!(
        run(root, &["status"]),
        concat!(
            "Changes to be committed:\n  added: second\n\n",
            "Untracked files:\n  first\n",
        )
    );
}

#[test]
fn restore_staged_directory_and_multiple_paths_from_subdirectory() {
    let repo = repository();
    let root = repo.path();
    let sub = root.join("sub");
    fs::create_dir_all(sub.join("nested")).unwrap();
    let change = sub.join("nested/change");
    let missing = sub.join("nested/missing");
    let same = root.join("also");
    fs::write(&change, "one\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&change)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    fs::write(&missing, "removed on disk\n").unwrap();
    fs::write(&same, "original\n").unwrap();
    commit_all(root, "initial");
    fs::write(&change, "two\n").unwrap();
    fs::remove_file(&missing).unwrap();
    fs::write(&same, "staged temporarily\n").unwrap();
    fs::write(root.join("keep"), "keep this staged\n").unwrap();
    run(root, &["add", "."]);
    assert!(run(root, &["diff", "--staged"]).contains("+two"));
    fs::write(&same, "original\n").unwrap();

    run(&sub, &["restore", "--staged", "nested", "../also"]);
    assert_eq!(fs::read(&change).unwrap(), b"two\n");
    assert!(!missing.exists());
    assert_eq!(
        run(root, &["status"]),
        concat!(
            "Changes to be committed:\n  added: keep\n\n",
            "Changes not staged for commit:\n  modified: sub/nested/change\n  deleted: sub/nested/missing\n",
        )
    );
    // Restaging the same worktree bytes must not accept HEAD's blob via stale stat metadata.
    run(&sub, &["add", "nested/change"]);
    assert!(run(root, &["diff", "--staged"]).contains("+two"));
}

#[test]
fn restore_staged_reopens_only_the_selected_merge_resolution() {
    let repo = repository_with_conflicting_tips();
    let root = repo.path();
    fail(root, &["merge", "topic"]);
    fs::write(root.join("story"), "first resolution\n").unwrap();
    fs::write(root.join("other"), "keep this resolution\n").unwrap();
    run(root, &["add", "story", "other"]);
    assert!(unmerged_paths(root).is_empty());
    let story = root.join("story");
    fs::write(&story, "new working version\n").unwrap();

    run(root, &["restore", "--staged", "story"]);
    assert_eq!(unmerged_paths(root), ["story"]);
    assert_eq!(fs::read(&story).unwrap(), b"new working version\n");
    fail(root, &["merge", "--continue"]);
    run(root, &["add", "story"]);
    run(root, &["merge", "--continue"]);
    let tree = committed_tree(root);
    let store = ObjectStore::new(root.join(".rvcs/objects"));
    assert_eq!(
        store.read_blob(tree.entries["story"].id).unwrap(),
        b"new working version\n"
    );
    assert_eq!(
        store.read_blob(tree.entries["other"].id).unwrap(),
        b"keep this resolution\n"
    );
    assert!(run(root, &["diff", "--staged"]).contains("+private staged version"));
}

#[cfg(unix)]
#[test]
fn restore_staged_recovers_executable_shape_without_following_a_worktree_symlink() {
    use rvcs::{index::Index, object::FileMode, repo::Repository};
    use std::os::unix::fs::{PermissionsExt, symlink};

    let repo = repository();
    let root = repo.path();
    let tool = root.join("tool");
    fs::write(&tool, "head executable\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    commit_all(root, "executable");
    let expected_id = committed_tree(root).entries["tool"].id;

    fs::remove_file(&tool).unwrap();
    fs::create_dir(&tool).unwrap();
    fs::write(tool.join("child"), "staged child\n").unwrap();
    fs::write(root.join("tool-extra"), "staged sibling\n").unwrap();
    run(root, &["add", "."]);
    let repository = Repository::discover(root).unwrap();
    let staged = Index::read(&repository).unwrap();
    assert!(staged.entries.contains_key("tool/child"));
    assert!(!staged.entries.contains_key("tool"));

    let outside = tempdir().unwrap();
    let external_file = outside.path().join("child");
    fs::write(&external_file, "external data\n").unwrap();
    fs::remove_dir_all(&tool).unwrap();
    symlink(outside.path(), &tool).unwrap();
    let aliases = tempdir().unwrap();
    let alias = aliases.path().join("repo-alias");
    symlink(root, &alias).unwrap();
    let selected = alias.join("tool");
    run(root, &["restore", "--staged", selected.to_str().unwrap()]);
    let after = Index::read(&repository).unwrap();
    assert_eq!(after.entries["tool"].id, expected_id);
    assert_eq!(after.entries["tool"].mode, FileMode::Executable);
    assert!(!after.entries.contains_key("tool/child"));
    assert_eq!(after.entries["tool-extra"], staged.entries["tool-extra"]);
    assert_eq!(fs::read_link(tool).unwrap(), outside.path());
    assert_eq!(fs::read(external_file).unwrap(), b"external data\n");
}

#[test]
fn restore_recreates_staged_binary_with_its_mode_before_first_commit() {
    let repo = repository();
    let root = repo.path();
    let program = root.join("bin/nested/tool");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(&program, [0xff, 0, 17]).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }
    run(root, &["add", "bin"]);
    let index = fs::read(root.join(".rvcs/index")).unwrap();
    fs::remove_dir_all(root.join("bin")).unwrap();
    run(root, &["restore", "bin"]);
    assert_eq!(fs::read(&program).unwrap(), [0xff, 0, 17]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(program.metadata().unwrap().permissions().mode() & 0o111, 0);
        fs::set_permissions(&program, fs::Permissions::from_mode(0o644)).unwrap();
        run(root, &["restore", "bin/nested/tool"]);
        assert_ne!(program.metadata().unwrap().permissions().mode() & 0o111, 0);
    }
    assert_eq!(fs::read(root.join(".rvcs/index")).unwrap(), index);
}

#[test]
fn restore_uses_the_index_and_leaves_untracked_and_unselected_files_alone() {
    let repo = repository();
    let root = repo.path();
    let src = root.join("src");
    fs::create_dir_all(src.join("nested")).unwrap();
    for path in [
        "src/nested/edit",
        "src/nested/gone",
        "src/nested-extra",
        "notes",
    ] {
        fs::write(root.join(path), "head\n").unwrap();
    }
    commit_all(root, "baseline");
    fs::write(src.join("nested/edit"), "staged version\n").unwrap();
    fs::remove_file(src.join("nested/gone")).unwrap();
    run(root, &["add", "src"]);
    fs::write(src.join("nested/edit"), "discard my working edit\n").unwrap();
    fs::write(src.join("nested/gone"), "untracked re-creation\n").unwrap();
    fs::write(src.join("nested/private"), "untracked\n").unwrap();
    fs::write(src.join("nested-extra"), "outside selected scope\n").unwrap();
    fs::remove_file(root.join("notes")).unwrap();
    let index = fs::read(root.join(".rvcs/index")).unwrap();

    fail(&src, &["restore", "nested/gone"]);
    run(&src, &["restore", "nested", "../notes"]);
    assert_eq!(
        fs::read(src.join("nested/edit")).unwrap(),
        b"staged version\n"
    );
    assert_eq!(fs::read(root.join("notes")).unwrap(), b"head\n");
    assert_eq!(
        fs::read(src.join("nested/gone")).unwrap(),
        b"untracked re-creation\n"
    );
    assert_eq!(
        fs::read(src.join("nested/private")).unwrap(),
        b"untracked\n"
    );
    assert_eq!(
        fs::read(src.join("nested-extra")).unwrap(),
        b"outside selected scope\n"
    );
    assert_eq!(fs::read(root.join(".rvcs/index")).unwrap(), index);
}

#[test]
fn restore_preflights_all_paths_before_overwriting_a_working_file() {
    let repo = repository();
    let root = repo.path();
    fs::create_dir(root.join("parent")).unwrap();
    for path in ["a", "file", "parent/child"] {
        fs::write(root.join(path), "staged bytes\n").unwrap();
    }
    run(root, &["add", "."]);
    fs::write(root.join("a"), "precious working edit\n").unwrap();
    let original_index = fs::read(root.join(".rvcs/index")).unwrap();
    let blocked = |target: &str| {
        fail(root, &["restore", "a", target]);
        assert_eq!(
            fs::read(root.join("a")).unwrap(),
            b"precious working edit\n"
        );
        assert_eq!(fs::read(root.join(".rvcs/index")).unwrap(), original_index);
    };
    let outside = tempdir().unwrap();
    let external = outside.path().join("child");
    fs::write(&external, "outside contents\n").unwrap();
    for invalid in ["unknown", ".rvcs/HEAD", external.to_str().unwrap()] {
        blocked(invalid);
    }

    fs::remove_file(root.join("file")).unwrap();
    fs::create_dir(root.join("file")).unwrap();
    fs::write(root.join("file/untracked"), "keep directory contents\n").unwrap();
    blocked("file");
    assert_eq!(
        fs::read(root.join("file/untracked")).unwrap(),
        b"keep directory contents\n"
    );

    let parent = root.join("parent");
    fs::remove_dir_all(&parent).unwrap();
    fs::write(&parent, "untracked parent file\n").unwrap();
    blocked("parent/child");
    assert_eq!(fs::read(&parent).unwrap(), b"untracked parent file\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        fs::remove_file(&parent).unwrap();
        symlink(outside.path(), &parent).unwrap();
        blocked("parent/child");
        assert_eq!(fs::read_link(&parent).unwrap(), outside.path());
        fs::remove_dir_all(root.join("file")).unwrap();
        symlink(&external, root.join("file")).unwrap();
        blocked("file");
        assert_eq!(fs::read_link(root.join("file")).unwrap(), external);
        assert_eq!(fs::read(&external).unwrap(), b"outside contents\n");
    }
}

#[test]
fn restore_protects_only_the_unresolved_merge_scopes() {
    let repo = repository_with_conflicting_tips();
    let root = repo.path();
    fail(root, &["merge", "topic"]);
    let story = root.join("story");
    let markers = fs::read(&story).unwrap();
    fail(root, &["restore", "private", "story"]);
    fail(root, &["restore", "."]);
    assert_eq!(fs::read(&story).unwrap(), markers);
    assert_eq!(
        fs::read(root.join("private")).unwrap(),
        b"private working version\n"
    );
    assert_eq!(unmerged_paths(root), ["other", "story"]);

    fs::write(&story, "my staged resolution\n").unwrap();
    run(root, &["add", "story"]);
    fs::write(&story, "discard this further edit\n").unwrap();
    run(root, &["restore", "story"]);
    assert_eq!(fs::read(story).unwrap(), b"my staged resolution\n");
    assert_eq!(unmerged_paths(root), ["other"]);
}
