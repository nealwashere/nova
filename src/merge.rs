//! Three-way merging and first-class conflicts.
//!
//! The defining behavior: a merge never *fails*. When two sides change the same
//! lines incompatibly, we don't abort and dump markers into a dirty tree the way
//! git does. Instead we record a structured [`Conflict`](crate::object::Conflict)
//! at that path inside the resulting commit. Conflicts are real objects you can
//! commit, move, rebase, and switch away from — and resolve whenever you like.

use crate::object::{Conflict, ObjectId, Tree, TreeValue};
use crate::store::Store;
use anyhow::Result;
use std::collections::{BTreeSet, HashSet, VecDeque};

/// Find a common ancestor of two commits in the DAG. Returns `None` only if the
/// histories are entirely disjoint (which shouldn't happen given a shared root).
pub fn common_ancestor(store: &Store, a: ObjectId, b: ObjectId) -> Result<Option<ObjectId>> {
    // All ancestors of `a`, including `a` itself.
    let mut ancestors_a = HashSet::new();
    let mut queue = VecDeque::from([a]);
    while let Some(id) = queue.pop_front() {
        if !ancestors_a.insert(id) {
            continue;
        }
        for p in store.get_commit(id)?.parents {
            queue.push_back(p);
        }
    }

    // BFS from `b`; the first node also in `ancestors_a` is the nearest common.
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([b]);
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id) {
            continue;
        }
        if ancestors_a.contains(&id) {
            return Ok(Some(id));
        }
        for p in store.get_commit(id)?.parents {
            queue.push_back(p);
        }
    }
    Ok(None)
}

fn tree_of(store: &Store, commit: Option<ObjectId>) -> Result<Tree> {
    match commit {
        Some(id) => store.get_tree(store.get_commit(id)?.tree),
        None => Ok(Tree::default()),
    }
}

/// Three-way merge of two commit trees against their common ancestor's tree.
/// Returns the merged tree and how many paths ended up conflicted.
pub fn merge_commits(
    store: &Store,
    base: Option<ObjectId>,
    left: ObjectId,
    right: ObjectId,
) -> Result<(Tree, usize)> {
    let base_tree = tree_of(store, base)?;
    let left_tree = tree_of(store, Some(left))?;
    let right_tree = tree_of(store, Some(right))?;
    merge_trees(store, &base_tree, &left_tree, &right_tree)
}

/// The core path-by-path 3-way merge.
pub fn merge_trees(store: &Store, base: &Tree, left: &Tree, right: &Tree) -> Result<(Tree, usize)> {
    let mut paths = BTreeSet::new();
    paths.extend(base.entries.keys().cloned());
    paths.extend(left.entries.keys().cloned());
    paths.extend(right.entries.keys().cloned());

    let mut out = Tree::default();
    let mut conflicts = 0;

    for path in paths {
        let bv = base.entries.get(&path);
        let lv = left.entries.get(&path);
        let rv = right.entries.get(&path);

        let resolved: Option<TreeValue> = if lv == rv {
            lv.cloned() // both sides agree (including "both deleted")
        } else if lv == bv {
            rv.cloned() // only the right side touched it
        } else if rv == bv {
            lv.cloned() // only the left side touched it
        } else {
            // Both sides changed it differently: attempt a content merge.
            match content_merge(store, bv, lv, rv)? {
                ContentResult::Merged(value) => Some(value),
                ContentResult::Conflicted(value) => {
                    conflicts += 1;
                    Some(value)
                }
            }
        };

        if let Some(value) = resolved {
            out.entries.insert(path, value);
        }
    }
    Ok((out, conflicts))
}

enum ContentResult {
    Merged(TreeValue),
    Conflicted(TreeValue),
}

fn blob_id(value: Option<&TreeValue>) -> Option<ObjectId> {
    match value {
        Some(TreeValue::File { id, .. }) => Some(*id),
        _ => None,
    }
}

fn executable(values: &[Option<&TreeValue>]) -> bool {
    values.iter().any(|v| {
        matches!(
            v,
            Some(TreeValue::File {
                executable: true,
                ..
            })
        )
    })
}

/// Try to merge file contents. Falls back to a structured conflict when the
/// text doesn't merge cleanly, when a side is binary, or when a side is itself
/// already conflicted.
fn content_merge(
    store: &Store,
    base: Option<&TreeValue>,
    left: Option<&TreeValue>,
    right: Option<&TreeValue>,
) -> Result<ContentResult> {
    let conflict = Conflict {
        base: blob_id(base),
        left: blob_id(left),
        right: blob_id(right),
    };

    let base_bytes = read_text(store, base)?;
    let left_bytes = read_text(store, left)?;
    let right_bytes = read_text(store, right)?;

    if let (Some(b), Some(l), Some(r)) = (base_bytes, left_bytes, right_bytes) {
        match diffy::merge(&b, &l, &r) {
            Ok(merged) => {
                let id = store.put_blob(merged.into_bytes())?;
                return Ok(ContentResult::Merged(TreeValue::File {
                    id,
                    executable: executable(&[base, left, right]),
                }));
            }
            Err(_conflicted_text) => {} // fall through to structured conflict
        }
    }

    let cid = store.put_conflict(&conflict)?;
    Ok(ContentResult::Conflicted(TreeValue::Conflict(cid)))
}

/// Return the UTF-8 text of a tree value, or `None` if it is absent, binary, or
/// itself a conflict (none of which can be line-merged).
fn read_text(store: &Store, value: Option<&TreeValue>) -> Result<Option<String>> {
    match value {
        Some(TreeValue::File { id, .. }) => {
            let bytes = store.get_blob(*id)?;
            Ok(String::from_utf8(bytes).ok())
        }
        // An absent side merges as empty text (covers add/add and delete/modify).
        None => Ok(Some(String::new())),
        Some(TreeValue::Conflict(_)) => Ok(None),
    }
}

/// Render a structured conflict into diff3-style marker text for the working
/// copy. Editing this text to remove the markers is how you resolve it.
pub fn render_conflict(store: &Store, conflict: &Conflict) -> Result<Vec<u8>> {
    let get = |id: Option<ObjectId>| -> Result<String> {
        match id {
            Some(id) => Ok(String::from_utf8_lossy(&store.get_blob(id)?).into_owned()),
            None => Ok(String::new()),
        }
    };
    let base = get(conflict.base)?;
    let left = get(conflict.left)?;
    let right = get(conflict.right)?;

    let mut opts = diffy::MergeOptions::new();
    opts.set_conflict_style(diffy::ConflictStyle::Diff3);
    let text = match opts.merge(&base, &left, &right) {
        Ok(clean) => clean,
        Err(conflicted) => conflicted,
    };
    Ok(text.into_bytes())
}

/// Cheap heuristic: does this file still contain unresolved conflict markers?
pub fn looks_conflicted(content: &[u8]) -> bool {
    contains(content, b"<<<<<<<") && contains(content, b">>>>>>>")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::TreeValue;
    use tempfile::TempDir;

    fn store() -> (TempDir, Store) {
        let dir = TempDir::new().unwrap();
        let s = Store::new(dir.path());
        s.init().unwrap();
        (dir, s)
    }

    fn file(s: &Store, content: &str) -> TreeValue {
        TreeValue::File {
            id: s.put_blob(content.as_bytes().to_vec()).unwrap(),
            executable: false,
        }
    }

    fn tree(entries: &[(&str, TreeValue)]) -> Tree {
        let mut t = Tree::default();
        for (p, v) in entries {
            t.entries.insert((*p).to_string(), v.clone());
        }
        t
    }

    #[test]
    fn non_overlapping_edits_merge_cleanly() {
        let (_d, s) = store();
        let base = tree(&[("f", file(&s, "a\nb\nc\n"))]);
        let left = tree(&[("f", file(&s, "A\nb\nc\n"))]);
        let right = tree(&[("f", file(&s, "a\nb\nC\n"))]);
        let (merged, conflicts) = merge_trees(&s, &base, &left, &right).unwrap();
        assert_eq!(conflicts, 0);
        let TreeValue::File { id, .. } = &merged.entries["f"] else {
            panic!("expected a clean file");
        };
        assert_eq!(s.get_blob(*id).unwrap(), b"A\nb\nC\n");
    }

    #[test]
    fn overlapping_edits_produce_a_conflict() {
        let (_d, s) = store();
        let base = tree(&[("f", file(&s, "a\nb\nc\n"))]);
        let left = tree(&[("f", file(&s, "X\nb\nc\n"))]);
        let right = tree(&[("f", file(&s, "Y\nb\nc\n"))]);
        let (merged, conflicts) = merge_trees(&s, &base, &left, &right).unwrap();
        assert_eq!(conflicts, 1);
        assert!(matches!(merged.entries["f"], TreeValue::Conflict(_)));
    }

    #[test]
    fn identical_changes_on_both_sides_are_not_conflicts() {
        let (_d, s) = store();
        let base = tree(&[("f", file(&s, "a\n"))]);
        let same = tree(&[("f", file(&s, "b\n"))]);
        let (merged, conflicts) = merge_trees(&s, &base, &same, &same).unwrap();
        assert_eq!(conflicts, 0);
        assert!(matches!(merged.entries["f"], TreeValue::File { .. }));
    }

    #[test]
    fn delete_modify_is_a_conflict() {
        let (_d, s) = store();
        let base = tree(&[("f", file(&s, "a\nb\n"))]);
        let deleted = Tree::default();
        let modified = tree(&[("f", file(&s, "a\nB\n"))]);
        let (_merged, conflicts) = merge_trees(&s, &base, &deleted, &modified).unwrap();
        assert_eq!(conflicts, 1);
    }

    #[test]
    fn rendered_conflict_has_markers() {
        let (_d, s) = store();
        let conflict = Conflict {
            base: Some(s.put_blob(b"a\nb\nc\n".to_vec()).unwrap()),
            left: Some(s.put_blob(b"X\nb\nc\n".to_vec()).unwrap()),
            right: Some(s.put_blob(b"Y\nb\nc\n".to_vec()).unwrap()),
        };
        let rendered = render_conflict(&s, &conflict).unwrap();
        assert!(looks_conflicted(&rendered));
    }
}
