//! Content-addressed object model.
//!
//! Everything in a repository is an immutable, content-addressed object hashed
//! with BLAKE3. There are four kinds: blobs (file contents), trees (a snapshot
//! of the whole working copy), commits, and conflicts (first-class merge state).
//!
//! Trees are *flat*: they map a full relative path (e.g. `src/main.rs`) to a
//! value. This is a deliberate simplification over git's nested trees — it keeps
//! snapshot/diff/merge straightforward without recursion, which is the right
//! trade-off for a prototype.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// A BLAKE3 content hash identifying any stored object.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ObjectId([u8; 32]);

impl ObjectId {
    pub fn from_content(bytes: &[u8]) -> Self {
        ObjectId(*blake3::hash(bytes).as_bytes())
    }

    pub fn to_hex(self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.0 {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    /// Short form used in human-facing output.
    pub fn short(self) -> String {
        self.to_hex()[..12].to_string()
    }

    pub fn from_hex(hex: &str) -> Option<Self> {
        if hex.len() != 64 {
            return None;
        }
        let mut bytes = [0u8; 32];
        for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
            let s = std::str::from_utf8(chunk).ok()?;
            bytes[i] = u8::from_str_radix(s, 16).ok()?;
        }
        Some(ObjectId(bytes))
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({})", self.short())
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_hex())
    }
}

/// A *stable* identity for a logical change. Unlike a commit id, a change id
/// survives rewrites (amend, rebase, undo): the content hash changes but the
/// change id does not. This is what makes history editing safe and ergonomic.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ChangeId([u8; 16]);

impl fmt::Debug for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChangeId({})", self.short())
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

impl ChangeId {
    /// Generate a fresh, effectively-unique change id. We hash a mix of
    /// wall-clock nanos, the process id, and a monotonic counter rather than
    /// pulling in an RNG dependency — collisions are astronomically unlikely.
    pub fn generate() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        let n = COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
        let seed = nanos ^ (pid << 64) ^ (n << 96);
        let hash = blake3::hash(&seed.to_le_bytes());
        let mut id = [0u8; 16];
        id.copy_from_slice(&hash.as_bytes()[..16]);
        ChangeId(id)
    }

    pub fn to_hex(self) -> String {
        let mut s = String::with_capacity(32);
        for b in self.0 {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    pub fn short(self) -> String {
        self.to_hex()[..8].to_string()
    }
}

impl fmt::Display for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_hex())
    }
}

/// What a path in a tree points at.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TreeValue {
    /// A normal file: a blob plus an executable bit.
    File { id: ObjectId, executable: bool },
    /// An unresolved conflict at this path, stored *structurally* (the three
    /// sides), not as text with markers. Markers are produced only on checkout.
    Conflict(ObjectId),
}

/// A flat snapshot of the working copy: path -> value.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    pub entries: BTreeMap<String, TreeValue>,
}

/// A first-class conflict: the common ancestor and the two sides of a failed
/// auto-merge for a single path. `None` means the file was absent on that side.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub base: Option<ObjectId>,
    pub left: Option<ObjectId>,
    pub right: Option<ObjectId>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub change_id: ChangeId,
    pub parents: Vec<ObjectId>,
    pub tree: ObjectId,
    pub message: String,
    pub author: String,
    /// Unix seconds.
    pub timestamp: i64,
}

impl Commit {
    /// First line of the message, for compact log output.
    pub fn summary(&self) -> &str {
        let line = self.message.lines().next().unwrap_or("");
        if line.is_empty() {
            "(no description set)"
        } else {
            line
        }
    }
}

/// The tagged union actually written to the object store.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Object {
    Blob(Vec<u8>),
    Tree(Tree),
    Commit(Commit),
    Conflict(Conflict),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objectid_hex_roundtrips() {
        let id = ObjectId::from_content(b"hello");
        let hex = id.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(id.short().len(), 12);
        assert_eq!(ObjectId::from_hex(&hex), Some(id));
        assert_eq!(ObjectId::from_hex("nothex"), None);
    }

    #[test]
    fn content_addressing_is_deterministic() {
        assert_eq!(ObjectId::from_content(b"x"), ObjectId::from_content(b"x"));
        assert_ne!(ObjectId::from_content(b"x"), ObjectId::from_content(b"y"));
    }

    #[test]
    fn change_ids_are_unique() {
        let a = ChangeId::generate();
        let b = ChangeId::generate();
        assert_ne!(a, b);
        assert_eq!(a.short().len(), 8);
    }
}
