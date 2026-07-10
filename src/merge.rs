//! Three-way merging and first-class conflicts.
//!
//! The defining behavior: a merge never *fails*. When two sides change the same
//! lines incompatibly, we don't abort and dump markers into a dirty tree the way
//! git does. Instead we record a structured [`Conflict`](crate::object::Conflict)
//! at that path inside the resulting commit. Conflicts are real objects you can
//! commit, move, rebase, and switch away from — and resolve whenever you like.

use crate::object::{ChangeId, Commit, Conflict, ConflictValue, ObjectId, Tree, TreeValue};
use crate::store::Store;
use anyhow::Result;
use std::collections::{BTreeSet, HashSet, VecDeque};

fn ancestors(store: &Store, start: ObjectId) -> Result<HashSet<ObjectId>> {
    let mut out = HashSet::new();
    let mut queue = VecDeque::from([start]);
    while let Some(id) = queue.pop_front() {
        if !out.insert(id) {
            continue;
        }
        for p in store.get_commit(id)?.parents {
            queue.push_back(p);
        }
    }
    Ok(out)
}

/// Return every best common ancestor. A best ancestor is not itself an ancestor
/// of another common ancestor; criss-cross histories can have more than one.
pub fn common_ancestors(store: &Store, a: ObjectId, b: ObjectId) -> Result<Vec<ObjectId>> {
    let ancestors_a = ancestors(store, a)?;
    let ancestors_b = ancestors(store, b)?;
    let common: Vec<ObjectId> = ancestors_a.intersection(&ancestors_b).copied().collect();
    let mut best = Vec::new();
    'candidate: for candidate in &common {
        for other in &common {
            if candidate != other && ancestors(store, *other)?.contains(candidate) {
                continue 'candidate;
            }
        }
        best.push(*candidate);
    }
    best.sort_by_key(|id| id.to_hex());
    Ok(best)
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

/// Merge using all best common ancestors. Multiple bases are recursively
/// combined into a virtual base tree so neither side is privileged.
pub fn merge_with_best_bases(
    store: &Store,
    left: ObjectId,
    right: ObjectId,
) -> Result<(Tree, usize)> {
    let bases = common_ancestors(store, left, right)?;
    let base_tree = match bases.as_slice() {
        [] => Tree::default(),
        [base] => tree_of(store, Some(*base))?,
        [first, rest @ ..] => {
            let mut virtual_id = *first;
            for next in rest {
                let tree = merge_with_best_bases(store, virtual_id, *next)?.0;
                let tree_id = store.put_tree(&tree)?;
                let mut seed = virtual_id.to_hex();
                seed.push_str(&next.to_hex());
                virtual_id = store.put_commit(&Commit {
                    change_id: ChangeId::from_content(seed.as_bytes()),
                    parents: vec![virtual_id, *next],
                    tree: tree_id,
                    message: "(virtual merge base)".to_string(),
                    author: "nova".to_string(),
                    timestamp: 0,
                })?;
            }
            tree_of(store, Some(virtual_id))?
        }
    };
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

fn conflict_value(value: Option<&TreeValue>) -> Option<ConflictValue> {
    value.and_then(ConflictValue::from_tree)
}

fn executable(value: Option<&TreeValue>) -> Option<bool> {
    match value {
        Some(TreeValue::File { executable, .. }) => Some(*executable),
        _ => None,
    }
}

fn merge_executable(
    base: Option<&TreeValue>,
    left: Option<&TreeValue>,
    right: Option<&TreeValue>,
) -> Option<bool> {
    let (base, left, right) = (executable(base), executable(left), executable(right));
    if left == right {
        left
    } else if left == base {
        right
    } else if right == base {
        left
    } else {
        None
    }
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
        base: conflict_value(base),
        left: conflict_value(left),
        right: conflict_value(right),
    };

    let base_bytes = read_text(store, base)?;
    let left_bytes = read_text(store, left)?;
    let right_bytes = read_text(store, right)?;

    if let (Some(b), Some(l), Some(r)) = (base_bytes, left_bytes, right_bytes) {
        match diffy::merge(&b, &l, &r) {
            Ok(merged) if merge_executable(base, left, right).is_some() => {
                let id = store.put_blob(merged.into_bytes())?;
                return Ok(ContentResult::Merged(TreeValue::File {
                    id,
                    executable: merge_executable(base, left, right).unwrap(),
                }));
            }
            Ok(_) => {} // file modes conflict; preserve both structured sides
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
        Some(TreeValue::Symlink { .. }) => Ok(None),
        Some(TreeValue::Conflict(_)) => Ok(None),
    }
}

/// Render a structured conflict into diff3-style marker text for the working
/// copy. Editing this text to remove the markers is how you resolve it.
pub fn render_conflict(store: &Store, conflict: &Conflict) -> Result<Vec<u8>> {
    let get = |value: Option<ConflictValue>| -> Result<String> {
        match value {
            Some(ConflictValue::File { id, .. }) => {
                Ok(String::from_utf8_lossy(&store.get_blob(id)?).into_owned())
            }
            Some(ConflictValue::Symlink { target }) => {
                Ok(String::from_utf8_lossy(&target).into_owned())
            }
            None => Ok(String::new()),
        }
    };
    let base = get(conflict.base.clone())?;
    let left = get(conflict.left.clone())?;
    let right = get(conflict.right.clone())?;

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
            t.entries.insert((*p).into(), v.clone());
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
        let TreeValue::File { id, .. } = &merged.entries[&"f".into()] else {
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
        assert!(matches!(
            merged.entries[&"f".into()],
            TreeValue::Conflict(_)
        ));
    }

    #[test]
    fn identical_changes_on_both_sides_are_not_conflicts() {
        let (_d, s) = store();
        let base = tree(&[("f", file(&s, "a\n"))]);
        let same = tree(&[("f", file(&s, "b\n"))]);
        let (merged, conflicts) = merge_trees(&s, &base, &same, &same).unwrap();
        assert_eq!(conflicts, 0);
        assert!(matches!(
            merged.entries[&"f".into()],
            TreeValue::File { .. }
        ));
    }

    #[test]
    fn content_merge_uses_three_way_executable_mode() {
        let (_d, s) = store();
        let executable = |content: &str, mode: bool| TreeValue::File {
            id: s.put_blob(content.as_bytes().to_vec()).unwrap(),
            executable: mode,
        };
        let base = tree(&[("f", executable("a\nb\nc\n", true))]);
        let left = tree(&[("f", executable("A\nb\nc\n", false))]);
        let right = tree(&[("f", executable("a\nb\nC\n", false))]);
        let (merged, conflicts) = merge_trees(&s, &base, &left, &right).unwrap();
        assert_eq!(conflicts, 0);
        assert!(matches!(
            merged.entries[&"f".into()],
            TreeValue::File {
                executable: false,
                ..
            }
        ));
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
            base: Some(ConflictValue::File {
                id: s.put_blob(b"a\nb\nc\n".to_vec()).unwrap(),
                executable: false,
            }),
            left: Some(ConflictValue::File {
                id: s.put_blob(b"X\nb\nc\n".to_vec()).unwrap(),
                executable: false,
            }),
            right: Some(ConflictValue::File {
                id: s.put_blob(b"Y\nb\nc\n".to_vec()).unwrap(),
                executable: false,
            }),
        };
        let rendered = render_conflict(&s, &conflict).unwrap();
        assert!(looks_conflicted(&rendered));
    }

    fn commit(s: &Store, parents: Vec<ObjectId>, message: &str) -> ObjectId {
        let tree = s.put_tree(&Tree::default()).unwrap();
        s.put_commit(&crate::object::Commit {
            change_id: crate::object::ChangeId::generate(),
            parents,
            tree,
            message: message.to_string(),
            author: "test".to_string(),
            timestamp: 0,
        })
        .unwrap()
    }

    #[test]
    fn selects_maximal_common_ancestor_not_nearest_on_one_side() {
        let (_d, s) = store();
        let root = commit(&s, vec![], "root");
        let old = commit(&s, vec![root], "old");
        let best = commit(&s, vec![old], "best");
        let left = commit(&s, vec![best], "left");
        let detour = commit(&s, vec![best], "detour");
        let right = commit(&s, vec![old, detour], "right");
        assert_eq!(common_ancestors(&s, left, right).unwrap(), vec![best]);
    }

    #[test]
    fn criss_cross_history_reports_multiple_best_bases() {
        let (_d, s) = store();
        let root = commit(&s, vec![], "root");
        let a = commit(&s, vec![root], "a");
        let b = commit(&s, vec![root], "b");
        let left = commit(&s, vec![a, b], "left");
        let right = commit(&s, vec![b, a], "right");
        let mut expected = vec![a, b];
        expected.sort_by_key(|id| id.to_hex());
        assert_eq!(common_ancestors(&s, left, right).unwrap(), expected);
    }
}
