//! Implementations of the CLI verbs. Each mutating command follows the same
//! shape: load the view, auto-snapshot the working copy (no staging!), do the
//! work, then record one operation so it can be undone.

use crate::object::{ChangeId, ObjectId, RepoPath, Tree, TreeValue};
use crate::repo::{Operation, Repo, View};
use crate::{diff, merge, revset};
use anyhow::{Result, anyhow, bail};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

fn here() -> Result<Repo> {
    Repo::find(&std::env::current_dir()?)
}

fn fmt_time(ts: i64) -> String {
    match time::OffsetDateTime::from_unix_timestamp(ts) {
        Ok(t) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            t.year(),
            u8::from(t.month()),
            t.day(),
            t.hour(),
            t.minute(),
            t.second()
        ),
        Err(_) => ts.to_string(),
    }
}

fn bookmarks_by_commit(view: &View) -> HashMap<ObjectId, Vec<String>> {
    let mut map: HashMap<ObjectId, Vec<String>> = HashMap::new();
    for (name, id) in &view.bookmarks {
        map.entry(*id).or_default().push(name.clone());
    }
    map
}

/// Snapshot the working copy, recording an operation only if it changed. Used
/// by read-only commands so what they print reflects the files on disk.
///
/// In commit-always mode a snapshot that produced new content is finalized
/// right away into its own immutable commit, with a fresh empty change started
/// on top; both steps are recorded as a single "auto-commit" operation.
fn autosnapshot(repo: &Repo, view: &mut View) -> Result<()> {
    if !repo.snapshot(view)? {
        return Ok(());
    }
    if view.commit_always && repo.finalize_and_fork(view)?.is_some() {
        repo.record(view.clone(), "auto-commit")?;
    } else {
        repo.record(view.clone(), "snapshot working copy")?;
    }
    Ok(())
}

/// Replace the working-copy commit's message in place (same change id, parents,
/// tree), returning the new commit id.
fn set_message(repo: &Repo, view: &mut View, message: &str) -> Result<()> {
    let wc = repo.store.get_commit(view.working_copy)?;
    view.working_copy = repo.rewrite_commit(&wc, wc.parents.clone(), wc.tree, message)?;
    Ok(())
}

// ---------------------------------------------------------------------------

pub fn init() -> Result<()> {
    let cwd = std::env::current_dir()?;
    Repo::init(&cwd)?;
    println!(
        "Initialized empty nova repository in {}",
        cwd.join(".nova").display()
    );
    println!("The working copy is already a commit — just start editing files (no `add` needed).");
    Ok(())
}

pub fn status() -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;

    let wc = repo.store.get_commit(view.working_copy)?;
    let wc_tree = repo.store.get_tree(wc.tree)?;
    let parent_tree = match wc.parents.first() {
        Some(p) => repo.store.get_tree(repo.store.get_commit(*p)?.tree)?,
        None => Tree::default(),
    };

    println!(
        "Working copy : {} {} {}",
        wc.change_id.short(),
        view.working_copy.short(),
        wc.summary()
    );
    if let Some(p) = wc.parents.first() {
        let pc = repo.store.get_commit(*p)?;
        println!(
            "Parent       : {} {} {}",
            pc.change_id.short(),
            p.short(),
            pc.summary()
        );
    }

    let changes = diff::changed_paths(&parent_tree, &wc_tree);
    if changes.is_empty() {
        println!("\nThe working copy is clean.");
    } else {
        println!("\nWorking copy changes:");
        for (mark, path) in &changes {
            println!("  {mark} {path}");
        }
    }

    let conflicts: Vec<&RepoPath> = wc_tree
        .entries
        .iter()
        .filter(|(_, v)| matches!(v, TreeValue::Conflict(_)))
        .map(|(p, _)| p)
        .collect();
    if !conflicts.is_empty() {
        println!("\nUnresolved conflicts ({}):", conflicts.len());
        for p in conflicts {
            println!("  {p}");
        }
        println!(
            "These are recorded in the commit. Resolve them whenever you like with `nova resolve`."
        );
    }
    Ok(())
}

pub fn log() -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;

    let mut commits = revset::reachable(&repo, &view)?;
    commits.sort_by(|a, b| {
        b.1.timestamp
            .cmp(&a.1.timestamp)
            .then_with(|| b.0.to_hex().cmp(&a.0.to_hex()))
    });
    let marks = bookmarks_by_commit(&view);

    for (id, commit) in &commits {
        let marker = if *id == view.working_copy { "@" } else { "o" };
        let mut refs = String::new();
        if let Some(names) = marks.get(id) {
            refs = format!(" ({})", names.join(", "));
        }
        if commit.parents.len() > 1 {
            refs.push_str(" [merge]");
        }
        println!(
            "{marker} {}  {}  {}{refs}",
            commit.change_id.short(),
            id.short(),
            commit.author
        );
        println!("|   {}  {}", fmt_time(commit.timestamp), commit.summary());
    }
    Ok(())
}

pub fn describe(message: Option<String>) -> Result<()> {
    let message = message.ok_or_else(|| {
        anyhow!("a message is required: nova describe -m \"...\" (no editor in this prototype)")
    })?;
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;
    set_message(&repo, &mut view, &message)?;
    repo.record(view, "describe")?;
    println!("Updated the working-copy description.");
    Ok(())
}

pub fn commit(message: Option<String>) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    // Snapshot and finalize as one operation. Undo therefore returns to the
    // pre-commit state, while the committed snapshot remains recoverable by
    // restoring the commit operation.
    repo.snapshot(&mut view)?;
    if let Some(message) = &message {
        set_message(&repo, &mut view, message)?;
    }

    let finalized = repo.store.get_commit(view.working_copy)?;
    // Start a fresh, empty change on top of the just-finalized commit.
    let Some(finalized_id) = repo.finalize_and_fork(&mut view)? else {
        bail!("refusing to commit without a description; pass -m \"...\"");
    };
    repo.record(view, "commit")?;
    println!(
        "Committed {} ({})",
        finalized.change_id.short(),
        finalized_id.short()
    );
    Ok(())
}

/// Turn commit-always mode on or off. Recorded as an operation so the toggle
/// itself is undoable.
pub fn set_commit_always(enabled: bool) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;
    view.commit_always = enabled;
    repo.record(
        view,
        if enabled {
            "enable commit-always"
        } else {
            "disable commit-always"
        },
    )?;
    if enabled {
        println!(
            "Commit-always mode is on: described snapshots are finalized into their own commits."
        );
    } else {
        println!("Commit-always mode is off: snapshots amend the working-copy change in place.");
    }
    Ok(())
}

pub fn new(rev: Option<String>) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;

    let base = match rev {
        Some(spec) => revset::resolve(&repo, &view, &spec)?,
        None => view.working_copy,
    };
    let base_commit = repo.store.get_commit(base)?;
    let new_wc = repo.create_commit(ChangeId::generate(), vec![base], base_commit.tree, "")?;

    let from_tree = repo
        .store
        .get_tree(repo.store.get_commit(view.working_copy)?.tree)?;
    let to_tree = repo.store.get_tree(base_commit.tree)?;
    repo.checkout(&from_tree, &to_tree)?;
    view.working_copy = new_wc;
    repo.record(view, "new")?;
    println!("Created a new change on top of {}", base.short());
    Ok(())
}

pub fn edit(rev: String) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;
    let target = revset::resolve(&repo, &view, &rev)?;
    repo.switch_working_copy(&mut view, target)?;
    repo.record(view, "edit")?;
    let c = repo.store.get_commit(target)?;
    println!(
        "Now editing {} ({}). Changes you make will amend it.",
        c.change_id.short(),
        target.short()
    );
    Ok(())
}

pub fn diff_cmd(rev: Option<String>) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;

    let target = match rev {
        Some(spec) => revset::resolve(&repo, &view, &spec)?,
        None => view.working_copy,
    };
    let commit = repo.store.get_commit(target)?;
    let to_tree = repo.store.get_tree(commit.tree)?;
    let from_tree = match commit.parents.first() {
        Some(p) => repo.store.get_tree(repo.store.get_commit(*p)?.tree)?,
        None => Tree::default(),
    };
    let text = diff::diff_trees(&repo.store, &from_tree, &to_tree)?;
    if text.is_empty() {
        println!("(no changes)");
    } else {
        print!("{text}");
    }
    Ok(())
}

pub fn restore(paths: Vec<String>) -> Result<()> {
    if paths.is_empty() {
        bail!("specify at least one path to restore");
    }
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;
    let paths: Vec<RepoPath> = paths
        .iter()
        .map(|path| RepoPath::from_cli(path))
        .collect::<Result<_>>()?;

    let wc = repo.store.get_commit(view.working_copy)?;
    let mut tree = repo.store.get_tree(wc.tree)?;
    let parent_tree = match wc.parents.first() {
        Some(p) => repo.store.get_tree(repo.store.get_commit(*p)?.tree)?,
        None => Tree::default(),
    };

    for path in &paths {
        match parent_tree.entries.get(path) {
            Some(value) => {
                tree.entries.insert(path.clone(), value.clone());
            }
            None => {
                tree.entries.remove(path);
            }
        }
    }
    let tree_id = repo.store.put_tree(&tree)?;
    view.working_copy = repo.rewrite_commit(&wc, wc.parents.clone(), tree_id, &wc.message)?;

    // Reflect the restored paths on disk.
    let old_tree = repo.store.get_tree(wc.tree)?;
    repo.checkout(&old_tree, &tree)?;
    repo.record(view, "restore")?;
    println!("Restored {} path(s) from the parent commit.", paths.len());
    Ok(())
}

// ---- bookmarks ------------------------------------------------------------

pub fn branch_create(name: String, rev: Option<String>) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;
    let target = match rev {
        Some(spec) => revset::resolve(&repo, &view, &spec)?,
        None => view.working_copy,
    };
    if view.bookmarks.contains_key(&name) {
        bail!("bookmark '{name}' already exists (use `nova branch set` to move it)");
    }
    view.bookmarks.insert(name.clone(), target);
    repo.record(view, "branch create")?;
    println!("Created bookmark '{name}' at {}", target.short());
    Ok(())
}

pub fn branch_set(name: String, rev: String) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;
    let target = revset::resolve(&repo, &view, &rev)?;
    view.bookmarks.insert(name.clone(), target);
    repo.record(view, "branch set")?;
    println!("Set bookmark '{name}' to {}", target.short());
    Ok(())
}

pub fn branch_delete(name: String) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;
    if view.bookmarks.remove(&name).is_none() {
        bail!("no such bookmark '{name}'");
    }
    repo.record(view, "branch delete")?;
    println!("Deleted bookmark '{name}'");
    Ok(())
}

pub fn branch_list() -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;
    if view.bookmarks.is_empty() {
        println!("(no bookmarks)");
        return Ok(());
    }
    for (name, id) in &view.bookmarks {
        let c = repo.store.get_commit(*id)?;
        println!(
            "{name}: {} {}  {}",
            c.change_id.short(),
            id.short(),
            c.summary()
        );
    }
    Ok(())
}

// ---- merge ----------------------------------------------------------------

pub fn merge_cmd(rev: String) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;

    let left = view.working_copy;
    let right = revset::resolve(&repo, &view, &rev)?;
    if left == right {
        bail!("cannot merge a commit with itself");
    }
    let (merged_tree, nconf) = merge::merge_with_best_bases(&repo.store, left, right)?;
    let tree_id = repo.store.put_tree(&merged_tree)?;

    let merge_commit = repo.create_commit(ChangeId::generate(), vec![left, right], tree_id, "")?;
    let from_tree = repo.store.get_tree(repo.store.get_commit(left)?.tree)?;
    repo.checkout(&from_tree, &merged_tree)?;
    view.working_copy = merge_commit;
    repo.record(view, "merge")?;

    if nconf == 0 {
        println!(
            "Merged cleanly into a new commit ({}).",
            merge_commit.short()
        );
    } else {
        println!(
            "Merged into a new commit ({}) with {nconf} conflict(s).",
            merge_commit.short()
        );
        println!(
            "The conflicts are committed — nothing is blocked. Resolve them with `nova resolve` when ready."
        );
    }
    Ok(())
}

// ---- rebase ---------------------------------------------------------------

pub fn rebase(rev: String, dest: String, subtree: bool) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;

    let src = revset::resolve(&repo, &view, &rev)?;
    let dest_id = revset::resolve(&repo, &view, &dest)?;
    let source_commit = repo.store.get_commit(src)?;
    if source_commit.parents.is_empty() {
        bail!("the root commit cannot be rebased");
    }
    if revset::is_ancestor(&repo, src, dest_id)? {
        bail!("destination is a descendant of the revision being rebased");
    }

    // Determine the set of commits to move.
    let commits = revset::reachable(&repo, &view)?;
    let mut children: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    for (id, commit) in &commits {
        for p in &commit.parents {
            children.entry(*p).or_default().push(*id);
        }
    }
    let selected: HashSet<ObjectId> = if subtree {
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([src]);
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            if let Some(cs) = children.get(&id) {
                queue.extend(cs.iter().copied());
            }
        }
        seen
    } else {
        HashSet::from([src])
    };

    // Kahn's algorithm ensures every selected parent is rewritten before a
    // merge descendant, regardless of differing path lengths through the DAG.
    let mut indegree: HashMap<ObjectId, usize> = HashMap::new();
    for id in &selected {
        let commit = repo.store.get_commit(*id)?;
        indegree.insert(
            *id,
            commit
                .parents
                .iter()
                .filter(|p| selected.contains(p))
                .count(),
        );
    }
    let mut ready: BTreeSet<ObjectId> = indegree
        .iter()
        .filter_map(|(id, degree)| (*degree == 0).then_some(*id))
        .collect();
    let mut set = Vec::with_capacity(selected.len());
    while let Some(id) = ready.pop_first() {
        set.push(id);
        if let Some(descendants) = children.get(&id) {
            for child in descendants.iter().filter(|child| selected.contains(child)) {
                let degree = indegree.get_mut(child).unwrap();
                *degree -= 1;
                if *degree == 0 {
                    ready.insert(*child);
                }
            }
        }
    }
    if set.len() != selected.len() {
        bail!("commit graph contains a cycle");
    }
    let mut mapping: HashMap<ObjectId, ObjectId> = HashMap::new();
    let mut total_conflicts = 0;
    for old in &set {
        let commit = repo.store.get_commit(*old)?;
        // New parents: the root (`src`) is reparented onto dest; descendants
        // follow their rebased parents and keep any out-of-set parents.
        let new_parents: Vec<ObjectId> = if *old == src {
            std::iter::once(dest_id)
                .chain(commit.parents.iter().skip(1).copied())
                .collect()
        } else {
            commit
                .parents
                .iter()
                .map(|p| *mapping.get(p).unwrap_or(p))
                .collect()
        };

        // Rebase = 3-way merge of the commit's own change onto its new parent.
        let old_parent = commit.parents.first().copied();
        let new_parent = new_parents.first().copied().unwrap();
        let (tree, nconf) = merge::merge_commits(&repo.store, old_parent, new_parent, *old)?;
        total_conflicts += nconf;
        let tree_id = repo.store.put_tree(&tree)?;
        let new_id = repo.rewrite_commit(&commit, new_parents, tree_id, &commit.message)?;
        mapping.insert(*old, new_id);
    }

    // Move bookmarks and the working copy that pointed into the rebased set.
    for id in view.bookmarks.values_mut() {
        if let Some(new) = mapping.get(id) {
            *id = *new;
        }
    }
    if let Some(new_wc) = mapping.get(&view.working_copy).copied() {
        let from_tree = repo
            .store
            .get_tree(repo.store.get_commit(view.working_copy)?.tree)?;
        let to_tree = repo.store.get_tree(repo.store.get_commit(new_wc)?.tree)?;
        repo.checkout(&from_tree, &to_tree)?;
        view.working_copy = new_wc;
    }
    repo.record(view, "rebase")?;

    if total_conflicts == 0 {
        println!("Rebased {} commit(s) onto {}.", set.len(), dest_id.short());
    } else {
        println!(
            "Rebased {} commit(s) onto {} with {total_conflicts} conflict(s) (recorded in the commits).",
            set.len(),
            dest_id.short()
        );
    }
    Ok(())
}

// ---- resolve --------------------------------------------------------------

pub fn resolve(path: Option<String>, ours: bool, theirs: bool) -> Result<()> {
    let repo = here()?;
    let mut view = repo.view()?;
    autosnapshot(&repo, &mut view)?;

    let wc = repo.store.get_commit(view.working_copy)?;
    let tree = repo.store.get_tree(wc.tree)?;
    let conflicted: Vec<RepoPath> = tree
        .entries
        .iter()
        .filter(|(_, v)| matches!(v, TreeValue::Conflict(_)))
        .map(|(p, _)| p.clone())
        .collect();

    if conflicted.is_empty() {
        println!("No conflicts to resolve.");
        return Ok(());
    }

    // Pick a side automatically.
    if ours || theirs {
        let path_text = path.ok_or_else(|| anyhow!("--ours/--theirs needs a specific path"))?;
        let path = RepoPath::from_cli(&path_text)?;
        let TreeValue::Conflict(cid) = tree
            .entries
            .get(&path)
            .ok_or_else(|| anyhow!("'{path}' is not conflicted"))?
            .clone()
        else {
            bail!("'{path}' is not conflicted");
        };
        let conflict = repo.store.get_conflict(cid)?;
        let chosen = if ours { conflict.left } else { conflict.right };

        let mut new_tree = tree.clone();
        match chosen {
            Some(value) => {
                new_tree.entries.insert(path.clone(), value.into_tree());
            }
            None => {
                new_tree.entries.remove(&path);
            }
        }
        let tree_id = repo.store.put_tree(&new_tree)?;
        view.working_copy = repo.rewrite_commit(&wc, wc.parents.clone(), tree_id, &wc.message)?;
        repo.checkout(&tree, &new_tree)?;
        repo.record(view, "resolve")?;
        println!(
            "Resolved '{path}' by taking {}.",
            if ours { "our side" } else { "their side" }
        );
        return Ok(());
    }

    // Otherwise just make sure the markers are materialized and guide the user.
    println!("Conflicted paths ({}):", conflicted.len());
    for p in &conflicted {
        println!("  {p}");
    }
    println!();
    println!("Edit the files to remove the <<<<<<< ======= >>>>>>> markers, then run any");
    println!("nova command (status/commit/...) — the resolution is picked up automatically.");
    println!("Or take one side wholesale: nova resolve <path> --ours | --theirs");
    Ok(())
}

// ---- operation log & undo -------------------------------------------------

pub fn undo() -> Result<()> {
    let repo = here()?;
    let mut current = repo.view()?;
    autosnapshot(&repo, &mut current)?;
    let head_id = repo.op_head()?;
    let head = repo.get_operation(head_id)?;
    let parent_id = head
        .parent
        .ok_or_else(|| anyhow!("nothing to undo (already at the initial operation)"))?;
    let parent = repo.get_operation(parent_id)?;

    switch_to_view(&repo, &head.view, &parent.view)?;
    repo.record(parent.view.clone(), &format!("undo: {}", head.description))?;
    println!("Undid operation: {}", head.description);
    Ok(())
}

pub fn op_log() -> Result<()> {
    let repo = here()?;
    let head_id = repo.op_head()?;
    let mut id = Some(head_id);
    while let Some(cur) = id {
        let op = repo.get_operation(cur)?;
        let marker = if cur == head_id { "@" } else { "o" };
        println!("{marker} {}  {}", cur.short(), op.description);
        println!("|   {}", fmt_time(op.timestamp));
        id = op.parent;
    }
    Ok(())
}

pub fn op_restore(spec: String) -> Result<()> {
    let repo = here()?;
    let mut current = repo.view()?;
    autosnapshot(&repo, &mut current)?;
    let head_id = repo.op_head()?;

    // Find the target operation by id prefix, walking the chain.
    let lower = spec.to_lowercase();
    if lower.is_empty() || !lower.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("operation id must be a hexadecimal prefix");
    }
    let mut id = Some(head_id);
    let mut matches: Vec<(ObjectId, Operation)> = Vec::new();
    while let Some(cur) = id {
        let op = repo.get_operation(cur)?;
        if cur.to_hex().starts_with(&lower) {
            matches.push((cur, op.clone()));
        }
        id = op.parent;
    }
    let (target_id, target_op) = match matches.len() {
        0 => bail!("no operation matches '{spec}'"),
        1 => matches.pop().unwrap(),
        count => bail!("operation '{spec}' is ambiguous ({count} matches)"),
    };

    let current_view = repo.get_operation(head_id)?.view;
    switch_to_view(&repo, &current_view, &target_op.view)?;
    repo.record(
        target_op.view.clone(),
        &format!("restore to operation {}", target_id.short()),
    )?;
    println!("Restored repository to operation {}", target_id.short());
    Ok(())
}

/// Update the working directory to match `to`'s working-copy commit, coming
/// from `from`'s. Used by undo/restore to make on-disk files follow the view.
fn switch_to_view(repo: &Repo, from: &View, to: &View) -> Result<()> {
    let from_tree = repo
        .store
        .get_tree(repo.store.get_commit(from.working_copy)?.tree)?;
    let to_tree = repo
        .store
        .get_tree(repo.store.get_commit(to.working_copy)?.tree)?;
    repo.checkout(&from_tree, &to_tree)
}
