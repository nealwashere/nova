//! Resolving revision specifiers to commits.
//!
//! Supported forms (deliberately small, but covering daily use):
//!   - `@`            the working-copy commit
//!   - `@-`, `@--`    walk first-parent that many times (`@-` = parent of `@`)
//!   - `root`         the root commit
//!   - a bookmark name
//!   - a change-id prefix (stable id)
//!   - a commit-id prefix (content hash)

use crate::object::{Commit, ObjectId};
use crate::repo::{Repo, View};
use anyhow::{Result, anyhow, bail};
use std::collections::{HashSet, VecDeque};

/// All commits reachable from the working copy and every bookmark, newest-first
/// is not guaranteed — callers that need ordering should sort by timestamp.
pub fn reachable(repo: &Repo, view: &View) -> Result<Vec<(ObjectId, Commit)>> {
    let mut roots = vec![view.working_copy];
    roots.extend(view.bookmarks.values().copied());

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut queue: VecDeque<ObjectId> = roots.into_iter().collect();
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id) {
            continue;
        }
        let commit = repo.store.get_commit(id)?;
        for p in &commit.parents {
            queue.push_back(*p);
        }
        out.push((id, commit));
    }
    Ok(out)
}

pub fn is_ancestor(repo: &Repo, ancestor: ObjectId, descendant: ObjectId) -> Result<bool> {
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([descendant]);
    while let Some(id) = queue.pop_front() {
        if id == ancestor {
            return Ok(true);
        }
        if seen.insert(id) {
            queue.extend(repo.store.get_commit(id)?.parents);
        }
    }
    Ok(false)
}

pub fn resolve(repo: &Repo, view: &View, spec: &str) -> Result<ObjectId> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("empty revision");
    }

    // @, @-, @--, ...
    if spec == "@" {
        return Ok(view.working_copy);
    }
    if let Some(rest) = spec.strip_prefix('@')
        && rest.chars().all(|c| c == '-')
    {
        let mut id = view.working_copy;
        for _ in 0..rest.len() {
            let parents = repo.store.get_commit(id)?.parents;
            id = *parents
                .first()
                .ok_or_else(|| anyhow!("{spec}: commit has no parent"))?;
        }
        return Ok(id);
    }

    // Bookmark name.
    if let Some(id) = view.bookmarks.get(spec) {
        return Ok(*id);
    }

    // `root`.
    let commits = reachable(repo, view)?;
    if spec == "root"
        && let Some((id, _)) = commits.iter().find(|(_, c)| c.parents.is_empty())
    {
        return Ok(*id);
    }

    // Id prefixes: match a change id or commit id by hex prefix. We require the
    // match to be unique among reachable commits to avoid ambiguity.
    let lower = spec.to_lowercase();
    let mut matches: Vec<ObjectId> = Vec::new();
    for (id, commit) in &commits {
        if (commit.change_id.to_hex().starts_with(&lower) || id.to_hex().starts_with(&lower))
            && !matches.contains(id)
        {
            matches.push(*id);
        }
    }
    match matches.len() {
        1 => Ok(matches[0]),
        0 => bail!("no revision matches '{spec}'"),
        _ => bail!("revision '{spec}' is ambiguous ({} matches)", matches.len()),
    }
}
