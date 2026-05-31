//! The repository: its mutable *view*, the operation log, and the working copy.
//!
//! Two ideas here are what make nova nicer than git:
//!
//! 1. **No staging area.** Every command calls [`Repo::snapshot`] first, which
//!    folds the current working directory into the working-copy commit (`@`).
//!    There is no `add` — what you see on disk *is* the commit.
//!
//! 2. **An operation log.** Every mutation is recorded as an [`Operation`]
//!    holding a full snapshot of the [`View`] (the working-copy pointer plus
//!    bookmarks). Because views are cheap and immutable, `undo` and
//!    `op restore` can jump to any past state — nothing is ever lost.

use crate::merge;
use crate::object::{ChangeId, Commit, ObjectId, Tree, TreeValue};
use crate::store::Store;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The mutable state of a repository at a point in time. Everything else
/// (commits, trees, blobs) is immutable and reachable from here.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    /// The working-copy commit, conventionally written `@`.
    pub working_copy: ObjectId,
    /// Named bookmarks (branches) -> commit id.
    pub bookmarks: BTreeMap<String, ObjectId>,
}

/// One entry in the operation log: a named, timestamped snapshot of the view,
/// linked to the operation that preceded it.
#[derive(Clone, Serialize, Deserialize)]
pub struct Operation {
    pub parent: Option<ObjectId>,
    pub view: View,
    pub description: String,
    pub timestamp: i64,
}

pub struct Repo {
    pub root: PathBuf,
    pub nova_dir: PathBuf,
    pub store: Store,
}

impl Repo {
    const DIR: &'static str = ".nova";

    /// Walk upward from `start` looking for a `.nova` directory.
    pub fn find(start: &Path) -> Result<Repo> {
        let mut dir = start;
        loop {
            let candidate = dir.join(Self::DIR);
            if candidate.is_dir() {
                return Ok(Repo {
                    root: dir.to_path_buf(),
                    store: Store::new(&candidate),
                    nova_dir: candidate,
                });
            }
            match dir.parent() {
                Some(p) => dir = p,
                None => {
                    bail!("not a nova repository (no .nova found in this or any parent directory)")
                }
            }
        }
    }

    /// Create a fresh repository: a root commit, an empty working commit on top,
    /// and the initial operation.
    pub fn init(dir: &Path) -> Result<Repo> {
        let nova_dir = dir.join(Self::DIR);
        if nova_dir.exists() {
            bail!("a nova repository already exists at {}", nova_dir.display());
        }
        fs::create_dir_all(&nova_dir)?;
        fs::create_dir_all(nova_dir.join("store").join("ops"))?;
        let repo = Repo {
            root: dir.to_path_buf(),
            store: Store::new(&nova_dir),
            nova_dir,
        };
        repo.store.init()?;

        let empty_tree = repo.store.put_tree(&Tree::default())?;
        let root = Commit {
            change_id: ChangeId::generate(),
            parents: vec![],
            tree: empty_tree,
            message: "(root)".to_string(),
            author: "nova".to_string(),
            timestamp: repo.now(),
        };
        let root_id = repo.store.put_commit(&root)?;
        let wc_id = repo.create_commit(ChangeId::generate(), vec![root_id], empty_tree, "")?;

        let view = View {
            working_copy: wc_id,
            bookmarks: BTreeMap::new(),
        };
        repo.write_operation(&Operation {
            parent: None,
            view,
            description: "initialize repository".to_string(),
            timestamp: repo.now(),
        })?;
        Ok(repo)
    }

    // ---- authorship / time -----------------------------------------------

    pub fn author(&self) -> String {
        std::env::var("NOVA_AUTHOR")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_else(|_| "you".to_string())
    }

    /// Current time in unix seconds. Overridable via `NOVA_TIMESTAMP` so tests
    /// can be deterministic.
    pub fn now(&self) -> i64 {
        if let Ok(v) = std::env::var("NOVA_TIMESTAMP")
            && let Ok(n) = v.parse()
        {
            return n;
        }
        time::OffsetDateTime::now_utc().unix_timestamp()
    }

    /// Build a commit object and store it, returning its id.
    pub fn create_commit(
        &self,
        change_id: ChangeId,
        parents: Vec<ObjectId>,
        tree: ObjectId,
        message: &str,
    ) -> Result<ObjectId> {
        let commit = Commit {
            change_id,
            parents,
            tree,
            message: message.to_string(),
            author: self.author(),
            timestamp: self.now(),
        };
        self.store.put_commit(&commit)
    }

    // ---- operation log ----------------------------------------------------

    fn op_head_path(&self) -> PathBuf {
        self.nova_dir.join("op-head")
    }

    fn ops_dir(&self) -> PathBuf {
        self.nova_dir.join("store").join("ops")
    }

    pub fn op_head(&self) -> Result<ObjectId> {
        let hex = fs::read_to_string(self.op_head_path())
            .context("reading op-head (is this a nova repo?)")?;
        ObjectId::from_hex(hex.trim()).ok_or_else(|| anyhow!("corrupt op-head"))
    }

    pub fn get_operation(&self, id: ObjectId) -> Result<Operation> {
        let bytes = fs::read(self.ops_dir().join(id.to_hex()))
            .with_context(|| format!("reading operation {}", id.short()))?;
        postcard::from_bytes(&bytes).context("decoding operation")
    }

    fn write_operation(&self, op: &Operation) -> Result<ObjectId> {
        let bytes = postcard::to_stdvec(op)?;
        let id = ObjectId::from_content(&bytes);
        fs::write(self.ops_dir().join(id.to_hex()), &bytes)?;
        fs::write(self.op_head_path(), id.to_hex())?;
        Ok(id)
    }

    /// The current view (loaded from the head operation).
    pub fn view(&self) -> Result<View> {
        Ok(self.get_operation(self.op_head()?)?.view)
    }

    /// Record `view` as a new operation on top of the current head.
    pub fn record(&self, view: View, description: &str) -> Result<ObjectId> {
        let parent = self.op_head()?;
        self.write_operation(&Operation {
            parent: Some(parent),
            view,
            description: description.to_string(),
            timestamp: self.now(),
        })
    }

    // ---- snapshot: the "no staging area" mechanism ------------------------

    /// Fold the working directory into the working-copy commit. Returns `true`
    /// if anything changed. This runs at the start of essentially every
    /// command, so the commit always reflects the files on disk.
    pub fn snapshot(&self, view: &mut View) -> Result<bool> {
        let wc = self.store.get_commit(view.working_copy)?;
        let old_tree = self.store.get_tree(wc.tree)?;
        let new_tree = self.scan_working_copy(&old_tree)?;
        if new_tree == old_tree {
            return Ok(false);
        }
        let tree_id = self.store.put_tree(&new_tree)?;
        // Reuse the change id, parents, message, timestamp: this is the *same*
        // logical change with new content, so only the commit id moves.
        let commit = Commit {
            change_id: wc.change_id,
            parents: wc.parents.clone(),
            tree: tree_id,
            message: wc.message.clone(),
            author: wc.author.clone(),
            timestamp: wc.timestamp,
        };
        view.working_copy = self.store.put_commit(&commit)?;
        Ok(true)
    }

    /// Scan files on disk into a flat tree, honoring `.gitignore`/`.novaignore`
    /// rules and always skipping `.nova`. Conflicted paths whose markers are
    /// still present on disk are preserved as conflicts; if the markers are
    /// gone, the file is treated as resolved.
    fn scan_working_copy(&self, old_tree: &Tree) -> Result<Tree> {
        let mut tree = Tree::default();
        let walker = ignore::WalkBuilder::new(&self.root)
            .hidden(false)
            .add_custom_ignore_filename(".novaignore")
            .filter_entry(|e| e.file_name() != ".nova")
            .build();
        for entry in walker {
            let entry = entry?;
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let path = entry.path();
            let rel = path
                .strip_prefix(&self.root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let content = fs::read(path)?;

            // Preserve an unresolved conflict if its markers are still on disk.
            // (If the markers are gone, the user resolved it; fall through.)
            if let Some(TreeValue::Conflict(cid)) = old_tree.entries.get(&rel)
                && merge::looks_conflicted(&content)
            {
                tree.entries.insert(rel, TreeValue::Conflict(*cid));
                continue;
            }

            let executable = is_executable(path);
            let id = self.store.put_blob(content)?;
            tree.entries.insert(rel, TreeValue::File { id, executable });
        }
        Ok(tree)
    }

    // ---- working-copy materialization ------------------------------------

    /// Update the working directory from `from` to `to`, writing changed files,
    /// rendering conflicts as diff3 markers, and deleting files that are no
    /// longer present.
    pub fn checkout(&self, from: &Tree, to: &Tree) -> Result<()> {
        for path in from.entries.keys() {
            if !to.entries.contains_key(path) {
                let _ = fs::remove_file(self.root.join(path));
            }
        }
        for (path, value) in &to.entries {
            if from.entries.get(path) == Some(value) {
                continue; // unchanged on disk already
            }
            let full = self.root.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent)?;
            }
            let bytes = match value {
                TreeValue::File { id, .. } => self.store.get_blob(*id)?,
                TreeValue::Conflict(cid) => {
                    let conflict = self.store.get_conflict(*cid)?;
                    merge::render_conflict(&self.store, &conflict)?
                }
            };
            fs::write(&full, bytes)?;
        }
        Ok(())
    }

    /// Convenience: checkout into the working directory from the current
    /// working-copy tree to the given commit's tree, then point `@` at it.
    pub fn switch_working_copy(&self, view: &mut View, target: ObjectId) -> Result<()> {
        let from_tree = self
            .store
            .get_tree(self.store.get_commit(view.working_copy)?.tree)?;
        let to_commit = self.store.get_commit(target)?;
        let to_tree = self.store.get_tree(to_commit.tree)?;
        self.checkout(&from_tree, &to_tree)?;
        view.working_copy = target;
        Ok(())
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}
