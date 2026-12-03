# rvcs

rvcs is a small, local version control system written in Rust. It records file snapshots in `.rvcs/`, reuses identical file contents across commits, and supports branching, three-way merges, and manual conflict resolution.

[日本語クイックスタート](README.ja.md)

## Install

With Rust and Cargo installed, build the CLI directly from this repository. Make sure Cargo's binary directory (usually `~/.cargo/bin`) is on your `PATH`.

```sh
cargo install --locked --git https://github.com/nktkt/rvcs
rvcs --version
```

## Make your first commit

Run the following in a directory where you want to create a new project. The first commit records the staged contents of `agenda.txt` on `main`.

```sh
rvcs init meeting-notes
cd meeting-notes
printf 'Meet at noon.\n' > agenda.txt
rvcs add agenda.txt
rvcs diff --staged
rvcs commit -m "Set the meeting time"
rvcs status
```

The last command prints `Working tree clean.`. To set the author for future commits, set `RVCS_AUTHOR_NAME` and `RVCS_AUTHOR_EMAIL` in your environment. The defaults are `Unknown` and `unknown@example.com`.

To discard unstaged edits to `agenda.txt`, review them with `rvcs diff`, then run `rvcs restore agenda.txt`. This writes the staged version back to the working file. The same command recreates an accidentally deleted file, even before the first commit if you have already staged it with `add`.

If you stage an edit to `agenda.txt` too early, run `rvcs restore --staged agenda.txt`. Your edits stay in the working file. Review them with `rvcs diff` and run `rvcs add agenda.txt` when they are ready to commit.

## Try a merge conflict

Continue in `meeting-notes`. Create a branch, change the meeting time, then edit the same line independently on `main`.

```sh
rvcs branch afternoon
rvcs checkout afternoon
printf 'Meet after lunch.\n' > agenda.txt
rvcs add agenda.txt
rvcs commit -m "Move the meeting after lunch"

rvcs checkout main
printf 'Meet before lunch.\n' > agenda.txt
rvcs add agenda.txt
rvcs commit -m "Move the meeting before lunch"
rvcs merge afternoon
```

Here `merge` exits with a conflict. `rvcs status` lists `agenda.txt` under `Unmerged paths`, and the file contains both versions.

  ```text
  <<<<<<< HEAD
  Meet before lunch.
  =======
  Meet after lunch.
  >>>>>>> afternoon
  ```

Choose the final text, stage it, and finish the merge. The resulting commit has the former `main` and `afternoon` tips as its two parents.

```sh
printf 'Meet at 12:30.\n' > agenda.txt
rvcs add agenda.txt
rvcs merge --continue
rvcs status
```

During a merge, unstaging a resolution with `rvcs restore --staged agenda.txt` reopens that conflict. You can revise the working file and stage it again before running `rvcs merge --continue`.

To cancel a merge in progress, run `rvcs merge --abort`. It restores the pre-merge index and the affected working files, including after a partial resolution.

## Commands

| Command | What it does |
| --- | --- |
| `rvcs init [path]` | Initialize a repository in the given directory or the current directory. |
| `rvcs add <paths>...` | Stage files, directories, and deletions. Adding a resolved path marks its conflict as resolved. |
| `rvcs restore <paths>...` | Restore working files from the index. A directory selects its tracked descendants. Unstaged edits to those files are discarded. |
| `rvcs restore --staged <paths>...` | Reset the selected index entries to the current commit, including entries under a selected directory. Before the first commit, remove them from the index. |
| `rvcs status` | List staged changes, unstaged changes, untracked files, and unresolved paths. |
| `rvcs diff` | Compare tracked working files with the index. |
| `rvcs diff --staged` | Compare the index with the current commit. |
| `rvcs commit -m <message>` | Record the staged snapshot on the current branch. |
| `rvcs log [-n <limit>]` | Show history newest first, following the first parent of each commit. |
| `rvcs branch [name]` | List branches, or create a branch at the current commit. An asterisk marks the current branch. |
| `rvcs checkout <branch>` | Switch branches and carry over local changes where possible. |
| `rvcs merge <branch>` | Fast-forward the current branch when possible, or merge divergent histories using a common ancestor. |
| `rvcs merge --continue` | Complete a pending merge after all conflicting paths have been staged. |
| `rvcs merge --abort` | Cancel a pending merge and restore its starting state. |

Commands find the repository from any subdirectory. Directory walks honor `.gitignore` and `.rvcsignore` and skip `.rvcs/`. To stage a deletion, pass the deleted path or its parent directory to `rvcs add`.

Working-tree restore rejects an untracked path passed explicitly, including a file whose deletion is staged. It also rejects selections that overlap an unresolved conflict or where a file, directory, or symlink obstructs restoration.

During ordinary staging, `add` reuses a blob when the file size, executable mode, and modification time in whole seconds match the index. A same-size edit in the same second can therefore still appear in `rvcs diff` after staging.

On Unix filesystems with suitable timestamps, `status` saves verified content comparisons in `.rvcs/status-cache`. After reading a file whose contents match its indexed blob, it can reuse that result while the blob, file identity, size, mode and timestamps still match. Files modified in the index publication tick and files with insufficient timestamp precision receive a fresh content check. If the cache is missing or unreadable, `status` can rebuild it from the working files and the existing index.

On Linux and macOS, `status` opens the parent directory once for consecutive tracked files in the same directory. It checks each file relative to that handle and opens it there if a content comparison is needed. These lookups do not follow symbolic links. On systems without search-only directory handles, `status` checks the components of each tracked path individually.

For untracked-file discovery, `status` can skip the children of a directory it previously verified contains only tracked regular files. It checks every name, including ignored names, before saving the directory's identity and timestamps in `.rvcs/untracked-cache`. A change to the index invalidates those records. A change to the directory makes it eligible for a fresh walk. Directories with subdirectories, ignore files, or untracked entries continue to use the ignore-aware walker. A missing cache or unsupported directory metadata also falls back to the walk.

## Storage

A branch points to a commit. Each commit references its parent commits and a root tree. Trees map sorted names to subtrees or file blobs and record whether a file is executable. The index holds the staged snapshot as a flat map of repository-relative paths.

The object store hashes each object's postcard-encoded bytes with BLAKE3, then compresses those bytes with Zstandard. The first two hex digits of the ID select a directory under `.rvcs/objects/`, and the remaining 62 form the filename. Reads verify the hash after decompression. [Object store](src/object/store.rs)

## Development

The core library implements repository operations. The CLI parses commands and reports errors. Integration tests exercise the binary in temporary repositories. [Library](src/lib.rs) · [CLI](src/main.rs) · [Integration tests](tests/cli_integration.rs)

From a source checkout, run the format check, linter, and tests with Cargo.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Benchmark status

Run `cargo bench --bench status` for 10,000 files or `cargo bench --bench status -- --large` for 100,000. GitHub Actions runs both workloads and records the measurements in the CI log.

Both fixtures use 1 KiB tracked files, 100 per directory. In the smaller fixture, 9,999 files have modification times older than the index. One file shares the index timestamp. Three cases exercise a clean worktree, a size-changing edit and a same-size edit with the original timestamp. Each measured run must agree with an independent byte comparison of all files. On supported filesystems, each warm run must read at most one tracked file's contents.

The larger fixture measures clean status across 1,000 distinct directory trees. The benchmark reports medians from five in-process calls after one warm-up. It measures total status time, HEAD expansion, tracked file checks and untracked file discovery. Timing excludes process startup, fixture creation and the reference comparison. Read counts cover working file contents. On Linux and macOS the benchmark also checks the number of directory opens for tracked lookups. In the larger fixture, the scan opens each of the 1,000 parent directories once.

Both sizes report the number of entries yielded by the untracked walker and the number of verified directories it skipped. After timing, the benchmark creates and removes an untracked file inside a previously tracked-only directory and checks both status reports.
