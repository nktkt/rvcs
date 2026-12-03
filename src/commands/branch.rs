use crate::{Result, refs, repo::Repository};

pub fn run(repo: &Repository, name: Option<&str>) -> Result<String> {
    let _lock = repo.lock()?;
    if let Some(name) = name {
        refs::create_branch(repo, name)?;
        return Ok(String::new());
    }

    let current = refs::current_branch(repo)?;
    let mut branches = refs::branches(repo)?;
    branches.insert(current.clone()); // Before the first commit the ref has no file.
    let mut output = String::new();
    for name in branches {
        output.push_str(if name == current { "* " } else { "  " });
        output.push_str(&name);
        output.push('\n');
    }
    Ok(output)
}
