use std::{
    fs,
    io::Write,
    path::Path,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use rvcs::{
    commands::{add, commit, init, status},
    index::Index,
    repo::Repository,
};

const DEFAULT_FILES: usize = 10_000;
const LARGE_FILES: usize = 100_000;
const FILES_PER_DIR: usize = 100;
const FILE_SIZE: usize = 1024;
const SAMPLES: usize = 5;
const PROBE: &str = "d-000/f-00";

// Read every tracked working file and its indexed blob independently of status and its stat checks.
fn reference_status(repo: &Repository, index: &Index, expected_paths: &[&str]) -> Result<String> {
    let store = repo.store();
    let mut modified = Vec::new();
    for (path, entry) in &index.entries {
        if fs::read(repo.root().join(path))? != store.read_blob(entry.id)? {
            modified.push(path.as_str());
        }
    }
    ensure!(
        modified == expected_paths,
        "expected edits at {expected_paths:?}, found {modified:?}"
    );
    if modified.is_empty() {
        return Ok("Working tree clean.\n".into());
    }
    let mut report = String::from("Changes not staged for commit:\n");
    for path in modified {
        report.push_str(&format!("  modified: {path}\n"));
    }
    Ok(report)
}

fn median_ms(times: &mut [Duration]) -> f64 {
    times.sort_unstable();
    times[times.len() / 2].as_secs_f64() * 1_000.0
}

fn measure(
    case: &str,
    repo: &Repository,
    index: &Index,
    expected_paths: &[&str],
    enforce_read_limit: bool,
) -> Result<()> {
    let reference = reference_status(repo, index, expected_paths)?;
    let (warmup, _) = status::run_profiled(repo)?;
    ensure!(warmup == reference, "{case} warmup mismatch: {warmup:?}");

    let mut totals = Vec::with_capacity(SAMPLES);
    let mut trees = Vec::with_capacity(SAMPLES);
    let mut scans = Vec::with_capacity(SAMPLES);
    let mut reads = Vec::with_capacity(SAMPLES);
    for sample in 1..=SAMPLES {
        let start = Instant::now();
        let (report, metrics) = status::run_profiled(repo)?;
        let elapsed = start.elapsed();

        ensure!(
            report == reference,
            "{case} sample {sample} mismatch: {report:?}"
        );
        if enforce_read_limit {
            ensure!(
                metrics.content_reads <= 1,
                "{case} sample {sample} read {} tracked files (expected at most one)",
                metrics.content_reads
            );
        }
        totals.push(elapsed);
        trees.push(metrics.head_tree);
        scans.push(metrics.untracked_scan);
        reads.push(metrics.content_reads);
    }

    println!(
        "{case:<28} {:>10.3} {:>10.3} {:>10.3}    {reads:?}",
        median_ms(&mut totals),
        median_ms(&mut trees),
        median_ms(&mut scans)
    );
    Ok(())
}

fn set_mtime(path: &Path, timestamp: SystemTime) -> Result<()> {
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(timestamp)?;
    Ok(())
}

// The read bound applies when this filesystem supplies usable subsecond Unix ctime.
fn create_fixture_files(root: &Path, file_count: usize, large: bool) -> Result<bool> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let mut whole_seconds = Vec::new();

    let older = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for dir in 0..file_count / FILES_PER_DIR {
        let path = root.join(format!("d-{dir:03}"));
        fs::create_dir(&path)?;
        for file in 0..FILES_PER_DIR {
            let mut payload = [0; FILE_SIZE];
            // Rotate 1,000 blobs across 1,000 distinct directory trees at large scale.
            let id = if large {
                (dir + file) % 1000
            } else {
                dir * FILES_PER_DIR + file
            } as u64;
            payload[..8].copy_from_slice(&id.to_le_bytes());
            let file_path = path.join(format!("f-{file:02}"));
            let mut output = fs::File::create(&file_path)?;
            output.write_all(&payload)?;
            output.set_modified(older)?;
            #[cfg(unix)]
            if (dir, file) != (0, 0) && output.metadata()?.ctime_nsec() == 0 {
                whole_seconds.push(file_path);
            }
        }
    }
    #[cfg(unix)]
    {
        if whole_seconds.len() == file_count - 1 {
            // All bulk files produced whole-second ctimes on this filesystem.
            return Ok(false);
        }
        // A capable filesystem can land exactly on a clock boundary. Make just
        // those bulk files eligible, so only the deliberate probe may be read.
        for delay_ms in [10, 100, 250] {
            if whole_seconds.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(delay_ms));
            let mut remaining = Vec::new();
            for path in whole_seconds {
                set_mtime(&path, older - Duration::from_secs(1))?;
                set_mtime(&path, older)?;
                if fs::metadata(&path)?.ctime_nsec() == 0 {
                    remaining.push(path);
                }
            }
            whole_seconds = remaining;
        }
        ensure!(
            whole_seconds.is_empty(),
            "could not prepare subsecond ctimes for all bulk files"
        );
        Ok(true)
    }

    #[cfg(not(unix))]
    Ok(false)
}

fn main() -> Result<()> {
    // cargo bench --bench status -- --large runs the 100,000-file clean case.
    let large = std::env::args().skip(1).any(|arg| arg == "--large");
    let file_count = if large { LARGE_FILES } else { DEFAULT_FILES };
    let temp = tempfile::tempdir()?;
    let repo = init::run(temp.path())?;
    let enforce_read_limit = create_fixture_files(repo.root(), file_count, large)?;
    // ctime cannot be backdated. Publish the index in a later second than fixture creation.
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    thread::sleep(Duration::from_secs(now.as_secs() + 1) - now);
    let probe = repo.root().join(PROBE);
    add::run(&repo, repo.root(), &[".".into()])?;
    commit::run(&repo, "benchmark baseline")?;
    // Model an edit in the same filesystem clock tick as publication of the
    // index, regardless of how long it took to stage the rest of the fixture.
    let index_path = repo.metadata_dir().join("index");
    let baseline_mtime = fs::metadata(&index_path)?.modified()?;
    set_mtime(&probe, baseline_mtime)?;
    add::run(&repo, repo.root(), &[PROBE.into()])?;
    set_mtime(&index_path, baseline_mtime)?;
    let index = Index::read(&repo)?;
    ensure!(index.entries.len() == file_count, "incomplete fixture");
    let index_tick = i64::try_from(baseline_mtime.duration_since(UNIX_EPOCH)?.as_secs())?;
    ensure!(
        index.entries[PROBE].mtime_secs == index_tick,
        "probe must share the index tick"
    );
    ensure!(
        index
            .entries
            .iter()
            .all(|(path, entry)| path == PROBE || entry.mtime_secs < index_tick),
        "bulk mtimes must precede index publication"
    );

    println!("{file_count} tracked files of {FILE_SIZE} bytes, {FILES_PER_DIR} per directory");
    println!("One warmup and {SAMPLES} measured calls per case. Times are medians.");
    if !enforce_read_limit {
        println!("Read-count bound skipped on a filesystem without usable subsecond Unix ctime.");
    }
    println!(
        "{:<28} {:>10} {:>10} {:>10}    Working files read per run",
        "Case", "Total ms", "HEAD ms", "Scan ms"
    );
    measure("Clean", &repo, &index, &[], enforce_read_limit)?;
    if large {
        return Ok(());
    }

    fs::File::options()
        .append(true)
        .open(&probe)?
        .write_all(b"+")?;
    ensure!(fs::metadata(&probe)?.len() > index.entries[PROBE].size);
    measure(
        "Size-changing edit",
        &repo,
        &index,
        &[PROBE],
        enforce_read_limit,
    )?;

    fs::write(&probe, [0xa5; FILE_SIZE])?;
    set_mtime(&probe, baseline_mtime)?;
    let metadata = fs::metadata(&probe)?;
    ensure!(metadata.len() == index.entries[PROBE].size);
    ensure!(metadata.modified()? == fs::metadata(&index_path)?.modified()?);
    let mtime_secs = i64::try_from(metadata.modified()?.duration_since(UNIX_EPOCH)?.as_secs())?;
    ensure!(mtime_secs == index.entries[PROBE].mtime_secs);
    measure(
        "Same-size, same-second edit",
        &repo,
        &index,
        &[PROBE],
        enforce_read_limit,
    )
}
