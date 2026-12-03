use crate::Result;
use crate::diff::{head_files, staged_diff, working_diff};
use crate::index::Index;
use crate::repo::Repository;

pub fn run(repo: &Repository, staged: bool) -> Result<String> {
    let index = Index::read(repo)?;
    if !staged {
        return working_diff(repo, &index);
    }
    let base = head_files(repo)?;
    staged_diff(&repo.store(), &base, &index)
}
