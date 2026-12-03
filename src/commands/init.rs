use std::{fs, io, path::Path};

use crate::{
    Error, Result,
    repo::{Repository, atomic_write},
};

pub fn run(path: &Path) -> Result<Repository> {
    fs::create_dir_all(path)?;
    let root = path.canonicalize()?;
    let metadata = root.join(".rvcs");
    match fs::symlink_metadata(&metadata) {
        Ok(_) => return Err(Error::AlreadyInitialized(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Publish the complete layout at once so a failed init can be retried.
    let temp = tempfile::Builder::new()
        .prefix(".rvcs-init-")
        .tempdir_in(&root)?;
    fs::create_dir(temp.path().join("objects"))?;
    fs::create_dir_all(temp.path().join("refs/heads"))?;
    atomic_write(&temp.path().join("HEAD"), b"ref: refs/heads/main\n")?;
    atomic_write(&temp.path().join("index"), b"")?;
    if let Err(error) = fs::rename(temp.path(), &metadata) {
        if metadata.try_exists()? {
            return Err(Error::AlreadyInitialized(metadata));
        }
        return Err(error.into());
    }
    let _ = temp.keep();
    Repository::discover(&root)
}
