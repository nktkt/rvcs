use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use crate::{
    Error, Result,
    index::validate_key,
    object::ObjectId,
    repo::{Repository, atomic_write},
};

fn validate_name(name: &str) -> Result<()> {
    validate_key(name)?;
    if name.starts_with('-')
        || name == "HEAD"
        || name == "@"
        || name.contains("..")
        || name.contains("@{")
        || name.contains(['~', '^', ':', '?', '*', '[', '\\'])
        || name.chars().any(|c| c.is_whitespace() || c.is_control())
        || name
            .split('/')
            .any(|part| part.starts_with('.') || part.ends_with('.') || part.ends_with(".lock"))
    {
        return Err(Error::InvalidData(format!("invalid branch name: {name:?}")));
    }
    Ok(())
}

fn file_type(path: &Path) -> Result<Option<fs::FileType>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn regular_file_exists(path: &Path) -> Result<bool> {
    match file_type(path)? {
        None => Ok(false),
        Some(ty) if ty.is_file() => Ok(true),
        Some(_) => Err(Error::InvalidData(format!(
            "expected a regular reference file at {}",
            path.display()
        ))),
    }
}

fn heads_directory(repo: &Repository) -> Result<PathBuf> {
    let refs = repo.metadata_dir().join("refs");
    let heads = refs.join("heads");
    for directory in [repo.metadata_dir(), &refs, &heads] {
        if !file_type(directory)?.is_some_and(|ty| ty.is_dir()) {
            return Err(Error::InvalidData(format!(
                "expected a reference directory at {}",
                directory.display()
            )));
        }
    }
    Ok(heads)
}

// A case-insensitive filesystem can resolve an alternate spelling. HEAD must
// retain a name that will also be returned when enumerating the branch refs.
fn require_spelling(parent: &Path, name: &str) -> Result<()> {
    for entry in fs::read_dir(parent)? {
        if entry?.file_name() == name {
            return Ok(());
        }
    }
    Err(Error::InvalidData(format!(
        "branch name differs from its stored spelling: {name:?}"
    )))
}

fn branch_path(repo: &Repository, name: &str, create_parents: bool) -> Result<PathBuf> {
    validate_name(name)?;
    let mut directory = heads_directory(repo)?;
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        let path = directory.join(part);
        let kind = file_type(&path)?;
        if kind.is_some() {
            require_spelling(&directory, part)?;
        }
        if parts.peek().is_some() {
            match kind {
                Some(ty) if ty.is_dir() => {}
                None if create_parents => fs::create_dir(&path)?,
                None => {}
                Some(_) => {
                    return Err(Error::InvalidData(format!(
                        "branch path conflicts with {}",
                        path.display()
                    )));
                }
            }
        }
        directory = path;
    }
    Ok(directory)
}

pub(crate) fn current_branch(repo: &Repository) -> Result<String> {
    let path = repo.metadata_dir().join("HEAD");
    if !regular_file_exists(&path)? {
        return Err(Error::InvalidData("missing symbolic HEAD".into()));
    }
    let head = fs::read_to_string(path)?;
    let name = head
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("ref: refs/heads/")
        .ok_or_else(|| Error::InvalidData("invalid symbolic HEAD".into()))?;
    validate_name(name)?;
    Ok(name.to_owned())
}

fn read_branch(repo: &Repository, name: &str) -> Result<Option<ObjectId>> {
    let path = branch_path(repo, name, false)?;
    if !regular_file_exists(&path)? {
        return Ok(None);
    }
    let value = fs::read_to_string(path)?;
    Ok(Some(value.trim_end_matches(['\r', '\n']).parse()?))
}

pub fn head(repo: &Repository) -> Result<Option<ObjectId>> {
    read_branch(repo, &current_branch(repo)?)
}

pub(crate) fn branch_tip(repo: &Repository, name: &str) -> Result<ObjectId> {
    read_branch(repo, name)?.ok_or_else(|| Error::InvalidData(format!("unknown branch: {name}")))
}

// All reference mutations are called under the repository's transaction lock.
pub(crate) fn update_head(repo: &Repository, id: ObjectId) -> Result<()> {
    let path = branch_path(repo, &current_branch(repo)?, true)?;
    regular_file_exists(&path)?;
    atomic_write(&path, format!("{id}\n").as_bytes())
}

pub(crate) fn switch_head(repo: &Repository, name: &str) -> Result<()> {
    branch_tip(repo, name)?;
    atomic_write(
        &repo.metadata_dir().join("HEAD"),
        format!("ref: refs/heads/{name}\n").as_bytes(),
    )
}

pub(crate) fn create_branch(repo: &Repository, name: &str) -> Result<()> {
    validate_name(name)?;
    let id = head(repo)?.ok_or_else(|| {
        Error::InvalidData("cannot create a branch before the first commit".into())
    })?;
    let path = branch_path(repo, name, true)?;
    if regular_file_exists(&path)? {
        return Err(Error::InvalidData(format!("branch already exists: {name}")));
    }
    atomic_write(&path, format!("{id}\n").as_bytes())
}

pub(crate) fn branches(repo: &Repository) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let mut dirs = vec![(heads_directory(repo)?, String::new())];
    while let Some((path, prefix)) = dirs.pop() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let filename = entry
                .file_name()
                .into_string()
                .map_err(|_| Error::InvalidData("branch name is not UTF-8".into()))?;
            let name = format!("{prefix}{filename}");
            let ty = entry.file_type()?;
            if ty.is_dir() {
                dirs.push((entry.path(), format!("{name}/")));
            } else if ty.is_file() {
                validate_name(&name)?;
                names.insert(name);
            } else {
                return Err(Error::InvalidData(format!(
                    "invalid branch reference: {name}"
                )));
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{commit, init};

    #[test]
    fn nested_branch_names_and_file_directory_conflicts() -> Result<()> {
        let root = tempfile::tempdir()?;
        let repo = init::run(root.path())?;
        let id = commit::run(&repo, "base")?;
        let _lock = repo.lock()?;
        create_branch(&repo, "feature/one")?;
        assert_eq!(branch_tip(&repo, "feature/one")?, id);
        assert!(branch_tip(&repo, "MAIN").is_err());
        assert!(branch_tip(&repo, "Feature/one").is_err());
        assert!(create_branch(&repo, "feature").is_err());
        assert!(create_branch(&repo, "main/sub").is_err());
        assert_eq!(current_branch(&repo)?, "main");
        switch_head(&repo, "feature/one")?;
        assert_eq!(head(&repo)?, Some(id));
        assert_eq!(current_branch(&repo)?, "feature/one");
        assert_eq!(
            branches(&repo)?,
            ["feature/one".into(), "main".into()].into()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ref_directories_and_tips_must_not_be_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let repo = init::run(root.path())?;
        commit::run(&repo, "base")?;
        let _lock = repo.lock()?;
        let heads = heads_directory(&repo)?;
        let other = tempfile::tempdir()?;
        symlink(other.path(), heads.join("alias"))?;
        assert!(create_branch(&repo, "alias/nested").is_err());
        assert!(!other.path().join("nested").exists());

        symlink(heads.join("main"), heads.join("alias-tip"))?;
        assert!(switch_head(&repo, "alias-tip").is_err());
        assert_eq!(current_branch(&repo)?, "main");
        Ok(())
    }
}
