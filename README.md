# nova

A small, ergonomics-first version control system — a working prototype that
fixes three things git gets wrong, written in Rust.

It borrows the proven ideas from [Jujutsu](https://github.com/jj-vcs/jj) and
[Sapling](https://sapling-scm.com/): the working copy *is* a commit, every action
is undoable, and conflicts are real objects you can carry around.

## Why it's nicer than git

| Pain in git | What nova does |
|---|---|
| **The staging area.** `git add` is a confusing third state you have to manage. | **There is no staging area.** The working copy is automatically a commit (`@`). Edit files and they're already part of the change — no `add`, ever. |
| **Rewriting history is scary.** A botched rebase or amend can lose work. | **Everything is undoable.** Every command appends to an *operation log*. `nova undo` reverses the last action; `nova op restore` jumps to *any* past state. Nothing is ever truly lost. Each change also has a **stable change id** that survives rewrites. |
| **A conflict stops the world.** A conflicting merge dumps markers into a dirty tree and blocks you until you resolve. | **Conflicts are first-class.** A conflicting merge still produces a commit, with the conflict stored *structurally* inside it. You can commit it, switch away, rebase it, and resolve it whenever you like. |

## Build

```sh
cargo build --release   # binary at target/release/nova
cargo test              # unit and end-to-end correctness tests
```

## End-to-end walkthrough

```sh
nova init                       # no .git-style ceremony

echo "hello" > a.txt
nova status                     # already shows "A a.txt" — no `add`
nova commit -m "first commit"   # finalizes @, starts a fresh empty change

echo "more" >> a.txt
nova diff                       # unified diff of the working copy
nova commit -m "second commit"
nova log                        # @ marks the working copy

# --- branching and a conflicting merge that does NOT block ---
nova branch create main
echo "LEFT"  > a.txt && nova commit -m "left"  && nova branch create left
nova new main
echo "RIGHT" > a.txt && nova commit -m "right"

nova merge left                 # reports a conflict, but still commits it
nova status                     # shows the conflict; you are NOT blocked
cat a.txt                       # diff3-style <<<<<<< ======= >>>>>>> markers

# Resolve either by editing the file and running any command, or wholesale:
nova resolve a.txt --theirs

# --- safety: undo anything ---
nova op log                     # the full history of operations
nova undo                       # reverse the last operation
nova op restore <op-id>         # jump to any past repository state
```

## Commit-always mode

```sh
nova commit-always true
```

With the mode on, any command that snapshots new content finalizes `@` into its
own immutable commit and starts a fresh empty change on top, instead of amending
`@` in place. A change with no description is still amended, so the flow is:
describe the change once with `nova describe -m "..."`, and from then on each
snapshot that adds content lands as a separate commit. `nova commit-always false`
returns to amend-in-place, and either toggle is undoable like any other
operation.

## Command reference

| Command | Description |
|---|---|
| `init` | Create a repository. |
| `status` | Working-copy commit, parent, pending changes, conflicts. |
| `log` | The commit graph; `@` is the working copy. |
| `describe -m <msg>` | Set the working-copy commit's message. |
| `commit -m <msg>` | Finalize `@` and start a fresh empty change on top. |
| `commit-always <true\|false>` | Toggle commit-always mode (see below). |
| `new [rev]` | Start a new change on top of a revision (default `@`). |
| `edit <rev>` | Make an existing commit the working copy (edits amend it). |
| `diff [rev]` | Changes introduced by a revision (default `@`). |
| `restore <paths...>` | Restore paths to their parent-commit state. |
| `branch create\|set\|delete\|list` | Manage bookmarks (branches). |
| `merge <rev>` | Merge a revision into `@`; conflicts are recorded, not blocking. |
| `rebase -r <rev> -d <dest>` | Move a commit onto a new parent (`-s` for it + descendants). |
| `resolve [path] [--ours\|--theirs]` | Materialize or resolve conflicts. |
| `undo` | Reverse the last operation. |
| `op log` / `op restore <id>` | Inspect / restore the operation log. |

### Revisions

`@` (working copy), `@-` / `@--` (first-parent ancestors), `root`, a bookmark
name, or a unique change-id / commit-id hex prefix.

## How it works

- **Objects** (`src/object.rs`) — blobs, *flat* trees (path → value), commits, and
  conflicts, all content-addressed with **BLAKE3**. Trees are flat rather than
  nested to keep snapshot/diff/merge simple.
- **Store** (`src/store.rs`) — objects serialized with `postcard` under
  `.nova/store/objects/<hash>`; identical content is stored once. Reads verify
  hashes, and writes use durable atomic replacement.
- **Repo & view** (`src/repo.rs`) — the `View` (working-copy pointer + bookmarks)
  is the only mutable state. `snapshot()` folds the working directory into `@`
  (the no-staging mechanism); the operation log records every `View`. Commands
  hold an OS repository lock, and dirty snapshots are recorded before switching
  or restoring state.
- **Merge** (`src/merge.rs`) — common-ancestor search plus a per-path 3-way merge
  (via `diffy`). Failed auto-merges become structured `Conflict` objects, rendered
  to diff3 markers only on checkout.
- **Working copy** — paths retain their platform bytes, symlinks and executable
  modes are versioned, unsafe paths are rejected, and checkout refuses to
  overwrite untracked files.

Repositories contain `.nova/format`. This version intentionally does not open
pre-format prototype repositories because their serialized tree schema lacks
the path, symlink, and conflict metadata required for safe checkout.

## Prototype limitations (deliberately out of scope)

- No network/remotes (`push`/`pull`) — local repositories only.
- `edit` amends a commit but does not auto-rebase its descendants, so it is best
  used on leaf commits.
- `undo` of a `commit` returns to the state *before* that commit (snapshot and
  commit are recorded as one atomic operation); the discarded work is still
  recoverable with `op restore`.
- Line-based merge only (no semantic/AST merge); merge markers use `ours` /
  `original` / `theirs` labels rather than commit ids.
