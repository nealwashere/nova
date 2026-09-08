//! nova — a small, ergonomics-first version control system.
//!
//! Design highlights versus git:
//!   * No staging area: the working copy is always a commit (`@`).
//!   * Stable change ids + a full operation log, so `undo` always works.
//!   * First-class conflicts: merges never abort; conflicts live in commits.
//!   * Optional commit-always mode: once a change is described, every snapshot
//!     that adds content is finalized into its own immutable commit.

use clap::{Parser, Subcommand};
use nova::commands;

#[derive(Parser)]
#[command(name = "nova", version, about = "A better-than-git version control system", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new repository in the current directory.
    Init,
    /// Show the working-copy commit, its parent, and pending changes.
    Status,
    /// Show the commit graph.
    Log,
    /// Set the description of the working-copy commit.
    Describe {
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Finalize the current change and start a fresh empty one on top.
    Commit {
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Turn commit-always mode on or off.
    ///
    /// When on, any command that snapshots new content finalizes the
    /// working-copy commit and starts a fresh empty change on top of it,
    /// instead of amending in place. Changes without a description keep being
    /// amended until you run `nova describe`.
    CommitAlways {
        #[arg(action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Start a new change on top of a revision (default: the working copy).
    New { rev: Option<String> },
    /// Make an existing commit the working copy so edits amend it.
    Edit { rev: String },
    /// Show the changes introduced by a revision (default: the working copy).
    Diff { rev: Option<String> },
    /// Restore paths to their state in the parent commit.
    Restore { paths: Vec<String> },
    /// Create, move, list, or delete bookmarks (branches).
    Branch {
        #[command(subcommand)]
        action: BranchAction,
    },
    /// Merge another revision into the working copy.
    Merge { rev: String },
    /// Move a commit (and optionally its descendants) onto a new parent.
    Rebase {
        /// Revision to rebase.
        #[arg(short = 'r', long = "revision", required_unless_present = "source")]
        revision: Option<String>,
        /// Rebase this revision and all of its descendants.
        #[arg(short = 's', long = "source", required_unless_present = "revision")]
        source: Option<String>,
        /// Destination parent.
        #[arg(short = 'd', long = "destination")]
        destination: String,
    },
    /// Materialize conflicts, or take one side of a conflicted path.
    Resolve {
        path: Option<String>,
        #[arg(long, conflicts_with = "theirs")]
        ours: bool,
        #[arg(long)]
        theirs: bool,
    },
    /// Undo the last operation.
    Undo,
    /// Inspect or restore the operation log.
    Op {
        #[command(subcommand)]
        action: OpAction,
    },
}

#[derive(Subcommand)]
enum BranchAction {
    Create { name: String, rev: Option<String> },
    Set { name: String, rev: String },
    Delete { name: String },
    List,
}

#[derive(Subcommand)]
enum OpAction {
    /// Show the operation log.
    Log,
    /// Restore the repository to a past operation.
    Restore { id: String },
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Init => commands::init(),
        Command::Status => commands::status(),
        Command::Log => commands::log(),
        Command::Describe { message } => commands::describe(message),
        Command::Commit { message } => commands::commit(message),
        Command::CommitAlways { enabled } => commands::set_commit_always(enabled),
        Command::New { rev } => commands::new(rev),
        Command::Edit { rev } => commands::edit(rev),
        Command::Diff { rev } => commands::diff_cmd(rev),
        Command::Restore { paths } => commands::restore(paths),
        Command::Branch { action } => match action {
            BranchAction::Create { name, rev } => commands::branch_create(name, rev),
            BranchAction::Set { name, rev } => commands::branch_set(name, rev),
            BranchAction::Delete { name } => commands::branch_delete(name),
            BranchAction::List => commands::branch_list(),
        },
        Command::Merge { rev } => commands::merge_cmd(rev),
        Command::Rebase {
            revision,
            source,
            destination,
        } => {
            let (rev, subtree) = match (revision, source) {
                (Some(r), _) => (r, false),
                (None, Some(s)) => (s, true),
                (None, None) => unreachable!("clap enforces one of -r/-s"),
            };
            commands::rebase(rev, destination, subtree)
        }
        Command::Resolve { path, ours, theirs } => commands::resolve(path, ours, theirs),
        Command::Undo => commands::undo(),
        Command::Op { action } => match action {
            OpAction::Log => commands::op_log(),
            OpAction::Restore { id } => commands::op_restore(id),
        },
    }
}
