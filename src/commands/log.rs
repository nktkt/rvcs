use jiff::Timestamp;

use crate::repo::Repository;
use crate::{Error, Result, refs};

pub fn run(repo: &Repository, limit: Option<usize>) -> Result<String> {
    let Some(head) = refs::head(repo)? else {
        return Ok("No commits yet.\n".to_owned());
    };
    let store = repo.store();
    let mut output = String::new();
    let mut next = Some(head);
    for _ in 0..limit.unwrap_or(usize::MAX) {
        let Some(id) = next else { break };
        let commit = store.read_commit(id)?;
        let date = Timestamp::from_second(commit.timestamp).map_err(|err| {
            Error::InvalidData(format!("invalid timestamp in commit {id}: {err}"))
        })?;
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&format!(
            "commit {id}\nAuthor: {} <{}>\nDate:   {date}\n\n",
            commit.author.name, commit.author.email
        ));
        for line in commit.message.split('\n') {
            output.push_str("    ");
            output.push_str(line);
            output.push('\n');
        }
        next = commit.parents.first().copied();
    }
    Ok(output)
}
