use std::{
    fs,
    io::Write,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use rvcs::{
    commands::{add, commit, init, status},
    index::Index,
    repo::Repository,
};

const FILE_COUNT: usize = 10_000;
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

fn measure(case: &str, repo: &Repository, index: &Index, expected_paths: &[&str]) -> Result<()> {
    let reference = reference_status(repo, index, expected_paths)?;
    let (warmup, _) = status::run_measured(repo)?;
    ensure!(warmup == reference, "{case} warmup mismatch: {warmup:?}");

    let mut times = Vec::with_capacity(SAMPLES);
    let mut reads = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let start = Instant::now();
        let (report, count) = status::run_measured(repo)?;
        let elapsed = start.elapsed();

        ensure!(report == reference, "{case} status mismatch: {report:?}");
        times.push(elapsed);
        reads.push(count);
    }

    times.sort_unstable();
    let median_ms = times[SAMPLES / 2].as_secs_f64() * 1_000.0;
    println!("{case:<28} {median_ms:>10.3}    {reads:?}");
    Ok(())
}

fn set_mtime(path: &Path, timestamp: SystemTime) -> Result<()> {
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(timestamp)?;
    Ok(())
}

fn main() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let repo = init::run(temp.path())?;
    for dir in 0..FILE_COUNT / FILES_PER_DIR {
        let path = repo.root().join(format!("d-{dir:03}"));
        fs::create_dir(&path)?;
        for file in 0..FILES_PER_DIR {
            let mut payload = [0; FILE_SIZE];
            let id = (dir * FILES_PER_DIR + file) as u64;
            payload[..8].copy_from_slice(&id.to_le_bytes());
            fs::write(path.join(format!("f-{file:02}")), payload)?;
        }
    }
    let probe = repo.root().join(PROBE);
    add::run(&repo, repo.root(), &[".".into()])?;
    commit::run(&repo, "benchmark baseline")?;
    // Model an edit in the same filesystem clock tick as publication of the
    // index, regardless of how long it took to stage the other 9,999 files.
    let index_path = repo.metadata_dir().join("index");
    let baseline_mtime = fs::metadata(&index_path)?.modified()?;
    set_mtime(&probe, baseline_mtime)?;
    add::run(&repo, repo.root(), &[PROBE.into()])?;
    set_mtime(&index_path, baseline_mtime)?;
    let index = Index::read(&repo)?;
    ensure!(index.entries.len() == FILE_COUNT, "incomplete fixture");

    println!("{FILE_COUNT} tracked files of {FILE_SIZE} bytes, {FILES_PER_DIR} per directory");
    println!("One warmup and {SAMPLES} measured status calls per case");
    println!(
        "{:<28} {:>10}    Working files read per run",
        "Case", "Median ms"
    );
    measure("Clean", &repo, &index, &[])?;

    fs::File::options()
        .append(true)
        .open(&probe)?
        .write_all(b"+")?;
    ensure!(fs::metadata(&probe)?.len() > index.entries[PROBE].size);
    measure("Size-changing edit", &repo, &index, &[PROBE])?;

    fs::write(&probe, [0xa5; FILE_SIZE])?;
    set_mtime(&probe, baseline_mtime)?;
    let metadata = fs::metadata(&probe)?;
    ensure!(metadata.len() == index.entries[PROBE].size);
    ensure!(metadata.modified()? == fs::metadata(&index_path)?.modified()?);
    let mtime_secs = i64::try_from(metadata.modified()?.duration_since(UNIX_EPOCH)?.as_secs())?;
    ensure!(mtime_secs == index.entries[PROBE].mtime_secs);
    measure("Same-size, same-second edit", &repo, &index, &[PROBE])
}
