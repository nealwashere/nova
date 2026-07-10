//! On-disk content-addressed object store.
//!
//! Objects live under `.nova/store/objects/<hex>`. The object id is the BLAKE3
//! hash of the postcard-serialized object, so identical content is stored once
//! (deduplication) and corruption is detectable.

use crate::object::{Commit, Conflict, Object, ObjectId, Tree};
use anyhow::{Context, Result, anyhow};
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct Store {
    objects_dir: PathBuf,
}

impl Store {
    pub fn new(nova_dir: &Path) -> Self {
        Store {
            objects_dir: nova_dir.join("store").join("objects"),
        }
    }

    pub fn init(&self) -> Result<()> {
        fs::create_dir_all(&self.objects_dir).context("creating object store")?;
        Ok(())
    }

    fn path_for(&self, id: ObjectId) -> PathBuf {
        self.objects_dir.join(id.to_hex())
    }

    /// Serialize, hash, and write an object. Writing is idempotent: if the
    /// object already exists we skip the write but still return its id.
    pub fn put(&self, obj: &Object) -> Result<ObjectId> {
        let bytes = postcard::to_stdvec(obj).context("serializing object")?;
        let id = ObjectId::from_content(&bytes);
        let path = self.path_for(id);
        if !path.exists() {
            atomic_write(&path, &bytes)
                .with_context(|| format!("writing object {}", id.short()))?;
        }
        Ok(id)
    }

    pub fn get(&self, id: ObjectId) -> Result<Object> {
        let bytes = fs::read(self.path_for(id))
            .with_context(|| format!("reading object {}", id.short()))?;
        if ObjectId::from_content(&bytes) != id {
            return Err(anyhow!("object {} failed integrity check", id.short()));
        }
        postcard::from_bytes(&bytes).with_context(|| format!("decoding object {}", id.short()))
    }

    // ---- typed convenience accessors -------------------------------------

    pub fn put_blob(&self, data: Vec<u8>) -> Result<ObjectId> {
        self.put(&Object::Blob(data))
    }

    pub fn get_blob(&self, id: ObjectId) -> Result<Vec<u8>> {
        match self.get(id)? {
            Object::Blob(b) => Ok(b),
            _ => Err(anyhow!("object {} is not a blob", id.short())),
        }
    }

    pub fn put_tree(&self, tree: &Tree) -> Result<ObjectId> {
        self.put(&Object::Tree(tree.clone()))
    }

    pub fn get_tree(&self, id: ObjectId) -> Result<Tree> {
        match self.get(id)? {
            Object::Tree(t) => Ok(t),
            _ => Err(anyhow!("object {} is not a tree", id.short())),
        }
    }

    pub fn put_commit(&self, commit: &Commit) -> Result<ObjectId> {
        self.put(&Object::Commit(commit.clone()))
    }

    pub fn get_commit(&self, id: ObjectId) -> Result<Commit> {
        match self.get(id)? {
            Object::Commit(c) => Ok(c),
            _ => Err(anyhow!("object {} is not a commit", id.short())),
        }
    }

    pub fn put_conflict(&self, conflict: &Conflict) -> Result<ObjectId> {
        self.put(&Object::Conflict(conflict.clone()))
    }

    pub fn get_conflict(&self, id: ObjectId) -> Result<Conflict> {
        match self.get(id)? {
            Object::Conflict(c) => Ok(c),
            _ => Err(anyhow!("object {} is not a conflict", id.short())),
        }
    }
}

/// Durably replace a small repository file without exposing partial contents.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?
        .to_string_lossy();
    let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp-{}-{nonce}", std::process::id()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        OpenOptions::new().read(true).open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn rejects_content_stored_under_the_wrong_hash() {
        let dir = TempDir::new().unwrap();
        let store = Store::new(dir.path());
        store.init().unwrap();
        let id = store.put_blob(b"original".to_vec()).unwrap();
        let replacement = postcard::to_stdvec(&Object::Blob(b"replacement".to_vec())).unwrap();
        fs::write(store.path_for(id), replacement).unwrap();
        let error = match store.get(id) {
            Ok(_) => panic!("corrupt object was accepted"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("integrity"));
    }
}
