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
//!
//! 3. **Commit-always mode.** When [`View::commit_always`] is set, a snapshot
//!    that produces new content is immediately finalized by
//!    [`Repo::finalize_and_fork`]: the working-copy commit becomes immutable
//!    history and a fresh empty change is started on top of it. Changes with
//!    an empty description keep being amended in place, so a working copy only
//!    starts being finalized once it has been described.

use crate::merge;
use crate::object::{ChangeId, Commit, ObjectId, RepoPath, Tree, TreeValue};
use crate::store::{Store, atomic_write};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SYMLINK_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The mutable state of a repository at a point in time. Everything else
/// (commits, trees, blobs) is immutable and reachable from here.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    /// The working-copy commit, conventionally written `@`.
    pub working_copy: ObjectId,
    /// Named bookmarks (branches) -> commit id.
    pub bookmarks: BTreeMap<String, ObjectId>,
    /// Finalize every described snapshot into its own immutable commit
    /// instead of amending the working-copy change in place.
    #[serde(default)]
    pub commit_always: bool,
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
    _lock: RepoLock,
}

const FORMAT_VERSION: &str = "1\n";

struct RepoLock {
    file: File,
}

impl RepoLock {
    fn acquire(nova_dir: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(nova_dir.join("lock"))
            .context("opening repository lock")?;
        file.lock().context("locking repository")?;
        Ok(Self { file })
    }
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl Repo {
    const DIR: &'static str = ".nova";

    /// Walk upward from `start` looking for a `.nova` directory.
    pub fn find(start: &Path) -> Result<Repo> {
        let mut dir = start;
        loop {
            let candidate = dir.join(Self::DIR);
            if candidate.is_dir() {
                let version = fs::read_to_string(candidate.join("format"))
                    .context("reading repository format")?;
                if version != FORMAT_VERSION {
                    bail!("unsupported nova repository format {:?}", version.trim());
                }
                let lock = RepoLock::acquire(&candidate)?;
                return Ok(Repo {
                    root: dir.to_path_buf(),
                    store: Store::new(&candidate),
                    nova_dir: candidate,
                    _lock: lock,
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
        atomic_write(&nova_dir.join("format"), FORMAT_VERSION.as_bytes())?;
        fs::create_dir_all(nova_dir.join("store").join("ops"))?;
        let repo = Repo {
            root: dir.to_path_buf(),
            store: Store::new(&nova_dir),
            nova_dir,
            _lock: RepoLock::acquire(&dir.join(Self::DIR))?,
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
            commit_always: false,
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

    pub fn rewrite_commit(
        &self,
        original: &Commit,
        parents: Vec<ObjectId>,
        tree: ObjectId,
        message: &str,
    ) -> Result<ObjectId> {
        self.store.put_commit(&Commit {
            change_id: original.change_id,
            parents,
            tree,
            message: message.to_string(),
            author: original.author.clone(),
            timestamp: original.timestamp,
        })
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
        if ObjectId::from_content(&bytes) != id {
            bail!("operation {} failed integrity check", id.short());
        }
        postcard::from_bytes(&bytes).context("decoding operation")
    }

    fn write_operation(&self, op: &Operation) -> Result<ObjectId> {
        let bytes = postcard::to_stdvec(op)?;
        let id = ObjectId::from_content(&bytes);
        atomic_write(&self.ops_dir().join(id.to_hex()), &bytes)?;
        atomic_write(&self.op_head_path(), id.to_hex().as_bytes())?;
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

    /// Finalize the working-copy commit and start a fresh empty change on top
    /// of it, returning the finalized commit id. Working copies without a
    /// description are left alone (returning `None`) so they keep being
    /// amended until the user runs `nova describe`.
    pub fn finalize_and_fork(&self, view: &mut View) -> Result<Option<ObjectId>> {
        let finalized = self.store.get_commit(view.working_copy)?;
        if finalized.message.trim().is_empty() {
            return Ok(None);
        }
        let finalized_id = view.working_copy;
        view.working_copy =
            self.create_commit(ChangeId::generate(), vec![finalized_id], finalized.tree, "")?;
        Ok(Some(finalized_id))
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
            let file_type = entry.file_type();
            if !file_type
                .map(|t| t.is_file() || t.is_symlink())
                .unwrap_or(false)
            {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(&self.root).unwrap_or(path);
            let rel = RepoPath::from_relative_path(relative)?;

            if let Some(value) = self.scan_path(path, old_tree.entries.get(&rel))? {
                tree.entries.insert(rel, value);
            }
        }

        // Ignore rules affect discovery, not paths already tracked in the tree.
        for (path, old_value) in &old_tree.entries {
            if tree.entries.contains_key(path) {
                continue;
            }
            let full = self.root.join(path.to_path_buf());
            if let Some(value) = self.scan_path(&full, Some(old_value))? {
                tree.entries.insert(path.clone(), value);
            }
        }
        Ok(tree)
    }

    fn scan_path(&self, path: &Path, old_value: Option<&TreeValue>) -> Result<Option<TreeValue>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(path)?;
            #[cfg(unix)]
            let target = {
                use std::os::unix::ffi::OsStrExt;
                target.as_os_str().as_bytes().to_vec()
            };
            #[cfg(not(unix))]
            let target = target.to_string_lossy().as_bytes().to_vec();
            return Ok(Some(TreeValue::Symlink { target }));
        }
        if !metadata.is_file() {
            return Ok(None);
        }
        let content = fs::read(path)?;
        if let Some(TreeValue::Conflict(cid)) = old_value
            && merge::looks_conflicted(&content)
        {
            return Ok(Some(TreeValue::Conflict(*cid)));
        }
        let executable = is_executable(path);
        let id = self.store.put_blob(content)?;
        Ok(Some(TreeValue::File { id, executable }))
    }

    // ---- working-copy materialization ------------------------------------

    /// Update the working directory from `from` to `to`, writing changed files,
    /// rendering conflicts as diff3 markers, and deleting files that are no
    /// longer present.
    pub fn checkout(&self, from: &Tree, to: &Tree) -> Result<()> {
        for path in from.entries.keys().chain(to.entries.keys()) {
            path.validate()?;
        }

        // Refuse to overwrite filesystem entries that were not represented by
        // the source tree (most commonly ignored files).
        for path in to.entries.keys() {
            if from.entries.get(path) == to.entries.get(path) {
                continue;
            }
            let full = self.root.join(path.to_path_buf());
            if fs::symlink_metadata(&full).is_ok() && !source_tree_covers(from, path) {
                bail!("refusing to overwrite untracked path '{path}'");
            }
            reject_untracked_parent_obstructions(&self.root, from, &full)?;
        }

        for path in from.entries.keys().chain(to.entries.keys()) {
            if let Some(parent) = self.root.join(path.to_path_buf()).parent() {
                remove_symlink_ancestors(&self.root, parent)?;
            }
        }

        for path in from.entries.keys() {
            if !to.entries.contains_key(path) {
                let full = self.root.join(path.to_path_buf());
                if fs::symlink_metadata(&full).is_ok() {
                    fs::remove_file(&full)
                        .with_context(|| format!("removing tracked path '{path}'"))?;
                }
            }
        }
        remove_empty_parent_dirs(&self.root, from, to)?;

        for (path, value) in &to.entries {
            if from.entries.get(path) == Some(value) {
                continue; // unchanged on disk already
            }
            let full = self.root.join(path.to_path_buf());
            if let Some(parent) = full.parent() {
                prepare_parent_dirs(&self.root, parent)?;
            }
            if fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
                fs::remove_dir_all(&full)?;
            }
            match value {
                TreeValue::File { id, executable } => {
                    let bytes = self.store.get_blob(*id)?;
                    atomic_write(&full, &bytes)?;
                    set_executable(&full, *executable)?;
                }
                TreeValue::Symlink { target } => write_symlink_atomically(&full, target)?,
                TreeValue::Conflict(cid) => {
                    let conflict = self.store.get_conflict(*cid)?;
                    let bytes = merge::render_conflict(&self.store, &conflict)?;
                    atomic_write(&full, &bytes)?;
                }
            }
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

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)?.permissions();
    let mode = permissions.mode();
    permissions.set_mode(if executable {
        mode | 0o111
    } else {
        mode & !0o111
    });
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path, _executable: bool) -> Result<()> {
    Ok(())
}

fn prepare_parent_dirs(root: &Path, parent: &Path) -> Result<()> {
    let relative = parent
        .strip_prefix(root)
        .context("checkout path escaped repository")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if let Ok(metadata) = fs::symlink_metadata(&current)
            && !metadata.is_dir()
        {
            fs::remove_file(&current)?;
        }
        fs::create_dir_all(&current)?;
    }
    Ok(())
}

fn remove_symlink_ancestors(root: &Path, parent: &Path) -> Result<()> {
    let relative = parent
        .strip_prefix(root)
        .context("checkout path escaped repository")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if fs::symlink_metadata(&current).is_ok_and(|m| m.file_type().is_symlink()) {
            fs::remove_file(&current)?;
            break;
        }
    }
    Ok(())
}

fn reject_untracked_parent_obstructions(root: &Path, from: &Tree, full: &Path) -> Result<()> {
    let relative = full
        .strip_prefix(root)
        .context("checkout path escaped repository")?;
    let mut current = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for component in &components[..components.len().saturating_sub(1)] {
        current.push(component);
        if let Ok(metadata) = fs::symlink_metadata(&current)
            && !metadata.is_dir()
        {
            let relative = current.strip_prefix(root)?;
            let path = RepoPath::from_relative_path(relative)?;
            if !source_tree_covers(from, &path) {
                bail!("refusing to replace untracked parent path '{path}'");
            }
        }
    }
    Ok(())
}

fn source_tree_covers(tree: &Tree, path: &RepoPath) -> bool {
    let path = path.to_path_buf();
    tree.entries
        .keys()
        .any(|candidate| candidate.to_path_buf().starts_with(&path))
}

fn remove_empty_parent_dirs(root: &Path, from: &Tree, to: &Tree) -> Result<()> {
    let mut parents: Vec<PathBuf> = from
        .entries
        .keys()
        .filter(|path| !to.entries.contains_key(*path))
        .filter_map(|path| path.to_path_buf().parent().map(Path::to_path_buf))
        .collect();
    parents.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    parents.dedup();
    for parent in parents {
        let full = root.join(parent);
        if full != root {
            let _ = fs::remove_dir(&full);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_symlink_atomically(path: &Path, target: &[u8]) -> Result<()> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;
    let parent = path.parent().context("symlink has no parent")?;
    let nonce = SYMLINK_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".nova-symlink-tmp-{}-{nonce}", std::process::id()));
    symlink(PathBuf::from(OsString::from_vec(target.to_vec())), &tmp)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_symlink_atomically(_path: &Path, _target: &[u8]) -> Result<()> {
    bail!("symbolic-link checkout is not supported on this platform")
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}
