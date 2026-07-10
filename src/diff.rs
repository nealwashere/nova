//! Human-facing diffs between two trees, for `status` and `diff`.

use crate::merge;
use crate::object::{RepoPath, Tree, TreeValue};
use crate::store::Store;
use anyhow::Result;
use similar::TextDiff;
use std::collections::BTreeSet;

/// `A`dded, `D`eleted, `M`odified, or `C`onflicted.
pub fn changed_paths(from: &Tree, to: &Tree) -> Vec<(char, RepoPath)> {
    let mut paths = BTreeSet::new();
    paths.extend(from.entries.keys().cloned());
    paths.extend(to.entries.keys().cloned());

    let mut out = Vec::new();
    for path in paths {
        let f = from.entries.get(&path);
        let t = to.entries.get(&path);
        if f == t {
            continue;
        }
        let mark = match (f, t) {
            (None, Some(TreeValue::Conflict(_))) | (Some(_), Some(TreeValue::Conflict(_))) => 'C',
            (None, Some(_)) => 'A',
            (Some(_), None) => 'D',
            _ => 'M',
        };
        out.push((mark, path));
    }
    out
}

/// Render a unified diff between two trees.
pub fn diff_trees(store: &Store, from: &Tree, to: &Tree) -> Result<String> {
    let mut paths = BTreeSet::new();
    paths.extend(from.entries.keys().cloned());
    paths.extend(to.entries.keys().cloned());

    let mut out = String::new();
    for path in paths {
        let f = from.entries.get(&path);
        let t = to.entries.get(&path);
        if f == t {
            continue;
        }
        let before = text_of(store, f)?;
        let after = text_of(store, t)?;
        match (before, after) {
            (Some(a), Some(b)) => {
                out.push_str(&format!("diff --nova {path}\n"));
                let diff = TextDiff::from_lines(&a, &b);
                out.push_str(
                    &diff
                        .unified_diff()
                        .context_radius(3)
                        .header(&format!("a/{path}"), &format!("b/{path}"))
                        .to_string(),
                );
            }
            _ => {
                out.push_str(&format!("diff --nova {path}\nBinary files differ\n"));
            }
        }
    }
    Ok(out)
}

/// Text content of a tree value for diffing. Conflicts are rendered with their
/// markers so the diff shows the conflicted state.
fn text_of(store: &Store, value: Option<&TreeValue>) -> Result<Option<String>> {
    match value {
        None => Ok(Some(String::new())),
        Some(TreeValue::File { id, .. }) => {
            let bytes = store.get_blob(*id)?;
            Ok(String::from_utf8(bytes).ok())
        }
        Some(TreeValue::Symlink { target }) => Ok(String::from_utf8(target.clone()).ok()),
        Some(TreeValue::Conflict(cid)) => {
            let conflict = store.get_conflict(*cid)?;
            let bytes = merge::render_conflict(store, &conflict)?;
            Ok(String::from_utf8(bytes).ok())
        }
    }
}
