use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "A minimal content-addressed version control system")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Initialize a repository.
    Init {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Stage files, directories, and deletions.
    Add {
        #[arg(required = true, num_args = 1..)]
        paths: Vec<PathBuf>,
    },
    /// Unstage files or directories, keeping working files intact.
    Restore {
        /// Restore selected index entries from the current commit.
        #[arg(long, required = true)]
        staged: bool,
        #[arg(required = true, num_args = 1..)]
        paths: Vec<PathBuf>,
    },
    /// Record the staged snapshot.
    Commit {
        #[arg(short, long)]
        message: String,
    },
    /// Show the current branch's first-parent history.
    Log {
        #[arg(short = 'n', long)]
        limit: Option<usize>,
    },
    /// Show changes to tracked files, or changes staged for commit.
    Diff {
        #[arg(long)]
        staged: bool,
    },
    /// Show staged changes, unstaged changes, and untracked files.
    Status,
    /// List local branches, or create one at the current commit.
    Branch { name: Option<String> },
    /// Switch branches and update the working tree.
    Checkout { branch: String },
    /// Merge the named branch into the current branch.
    Merge(MergeArgs),
}

#[derive(clap::Args)]
#[group(required = true, multiple = false)]
pub struct MergeArgs {
    pub branch: Option<String>,
    /// Finish the merge using staged resolutions.
    #[arg(long = "continue")]
    pub resume: bool,
    /// Restore the index and working files from before the merge.
    #[arg(long)]
    pub abort: bool,
}
