mod cli;

use std::{
    env,
    io::{self, Write},
    process::ExitCode,
};

use anyhow::Context;
use clap::Parser;
use cli::{Cli, Command};
use rvcs::{commands, repo::Repository};

fn run(command: Command) -> anyhow::Result<()> {
    let cwd = env::current_dir().context("reading working directory")?;
    let repo = || Repository::discover(&cwd);
    let mut out = io::stdout().lock();
    match command {
        Command::Init { path } => {
            let repo = commands::init::run(&path)
                .with_context(|| format!("initializing {}", path.display()))?;
            writeln!(
                out,
                "Initialized repository in {}",
                repo.metadata_dir().display()
            )?;
        }
        Command::Add { paths } => {
            commands::add::run(&repo()?, &cwd, &paths).context("staging paths")?
        }
        Command::Restore { staged, paths } => {
            let repo = repo()?;
            if staged {
                commands::restore::run(&repo, &cwd, &paths).context("unstaging paths")?;
            } else {
                commands::restore::worktree(&repo, &cwd, &paths)
                    .context("restoring working files")?;
            }
        }
        Command::Commit { message } => writeln!(
            out,
            "{}",
            commands::commit::run(&repo()?, &message).context("committing index")?
        )?,
        Command::Log { limit } => write!(out, "{}", commands::log::run(&repo()?, limit)?)?,
        Command::Diff { staged } => write!(out, "{}", commands::diff::run(&repo()?, staged)?)?,
        Command::Status => write!(out, "{}", commands::status::run(&repo()?)?)?,
        Command::Branch { name } => {
            write!(out, "{}", commands::branch::run(&repo()?, name.as_deref())?)?
        }
        Command::Checkout { branch } => {
            commands::checkout::run(&repo()?, &branch)?;
            writeln!(out, "On branch {branch}")?;
        }
        Command::Merge(args) => {
            let repo = repo()?;
            let message = match (args.branch, args.resume, args.abort) {
                (Some(branch), false, false) => commands::merge::run(&repo, &branch)?,
                (None, true, false) => commands::merge::continue_merge(&repo)?,
                (None, false, true) => commands::merge::abort(&repo)?,
                _ => unreachable!("clap requires exactly one merge action"),
            };
            writeln!(out, "{message}")?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rvcs: {error:#}");
            ExitCode::FAILURE
        }
    }
}
