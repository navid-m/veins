use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::identity;
use crate::object::blob;
use crate::object::commit::{self, Commit, Rename};
use crate::object::id::Id;
use crate::object::path;
use crate::object::tree::{self, FlatEntry, TreeEntry};
use crate::object::{TYPE_COMMIT, TYPE_TREE};
use crate::store::graph;
use crate::store::ops;
use crate::store::reader::Store;
use crate::store::writer::Writer;
use crate::store::Txn;
use crate::time;
use crate::worktree::stat_cache::{self, Cache, CacheEntry};

pub fn run(root: &Path) -> Result<bool> {
    let mut store = Store::open(root)?;
    run_with(root, &mut store)
}

pub fn run_with(root: &Path, store: &mut Store) -> Result<bool> {
    let mut txn = Txn::begin(root, store)?;
    let working_copy = ops::working_copy_id(txn.view());
    let old_commit = match working_copy {
        Some(id) => Some(
            graph::load_commit(store, id)?
                .ok_or_else(|| Error::new("missing working-copy commit"))?,
        ),
        None => None,
    };
    let old_tree = old_commit.as_ref().map(|commit| commit.root_tree);

    let cache = stat_cache::load(root);
    let now_ms = time::now_millis();
    let mut new_cache = Vec::new();
    let built = build_directory(
        &mut txn,
        store,
        root,
        b"",
        old_tree,
        &cache,
        &mut new_cache,
        now_ms,
        0,
    )?;
    let new_root = match built {
        Some(id) => id,
        None => txn.add_object(TYPE_TREE, tree::encode(&[])?),
    };

    if old_tree == Some(new_root) {
        stat_cache::save(root, &mut new_cache, now_ms)?;
        return Ok(false);
    }

    let committer = identity::signature(root);
    let (parents, change_id, message, author, extra) = match &old_commit {
        Some(commit) => (
            commit.parents.clone(),
            commit.change_id,
            commit.message.clone(),
            commit.author.clone(),
            commit.extra.clone(),
        ),
        None => (
            Vec::new(),
            identity::random_change_id(),
            Vec::new(),
            committer.clone(),
            Vec::new(),
        ),
    };

    let renames = match old_tree {
        Some(old) => {
            let mut renames = old_commit
                .as_ref()
                .map(|commit| commit.renames.clone())
                .unwrap_or_default();
            let mut detected = detect_exact_renames(store, txn.writer(), old, new_root)?;
            renames.append(&mut detected);
            renames.sort_by(|left, right| {
                left.parent_index
                    .cmp(&right.parent_index)
                    .then_with(|| left.to_path.cmp(&right.to_path))
            });
            renames
        }
        None => Vec::new(),
    };

    let new_commit = Commit {
        version: 1,
        parents,
        root_tree: new_root,
        change_id,
        author,
        committer,
        message,
        renames_state: commit::RENAMES_RECORDED,
        renames,
        extra,
    };
    let encoded = commit::encode(&new_commit);
    let commit_id = txn.add_object(TYPE_COMMIT, encoded);

    if let Some(old_id) = working_copy {
        ops::remove_head(txn.view_mut(), old_id);
        ops::move_bookmarks(txn.view_mut(), old_id, commit_id);
    }
    ops::set_workspace(txn.view_mut(), commit_id);
    ops::rebuild_heads(txn.view_mut());
    txn.finish("snapshot")?;
    store.refresh()?;
    mark_native(root, commit_id)?;
    stat_cache::save(root, &mut new_cache, now_ms)?;
    Ok(true)
}

fn add_blob(txn: &mut Txn, data: &[u8]) -> Id {
    let build = blob::build(data);
    for object in build.objects {
        txn.add_known(object.kind, object.id, object.body);
    }
    build.root
}

#[allow(clippy::too_many_arguments)]
fn build_directory(
    txn: &mut Txn,
    store: &mut Store,
    root: &Path,
    base: &[u8],
    old_tree_id: Option<Id>,
    cache: &Cache,
    new_cache: &mut Vec<CacheEntry>,
    now_ms: i64,
    depth: usize,
) -> Result<Option<Id>> {
    if depth > 4096 {
        return Err(Error::new("directory nesting too deep"));
    }
    let old_tree = match old_tree_id {
        Some(id) => {
            let body = store
                .body(id, TYPE_TREE)?
                .ok_or_else(|| Error::new("missing tree"))?;
            Some(tree::decode(&body)?)
        }
        None => None,
    };
    let directory = if base.is_empty() {
        root.to_path_buf()
    } else {
        root.join(path_to_os_string(base))
    };
    let names = crate::store::layout::read_directory(&directory)?;
    let mut entries = Vec::new();
    for name in names {
        if name == b".veins" || name == b".git" {
            continue;
        }
        let relative = path::join(base, &name);
        let file_path = directory.join(path_to_os_string(&name));
        let Ok(metadata) = fs::symlink_metadata(&file_path) else {
            continue;
        };
        let old_index = old_tree
            .as_ref()
            .and_then(|tree| tree::find_entry(tree, &name));
        if metadata.is_dir() {
            let child_old = old_index.and_then(|index| {
                let entry = &old_tree.as_ref().unwrap().entries[index];
                (entry.kind == tree::KIND_SUBTREE).then_some(entry.target)
            });
            if let Some(child) = build_directory(
                txn,
                store,
                root,
                &relative,
                child_old,
                cache,
                new_cache,
                now_ms,
                depth + 1,
            )? {
                entries.push(TreeEntry {
                    name,
                    kind: tree::KIND_SUBTREE,
                    target: child,
                });
            }
        } else if metadata.file_type().is_symlink() {
            let target = fs::read_link(&file_path)?;
            let blob_id = add_blob(txn, target.as_os_str().as_bytes());
            new_cache.push(CacheEntry {
                path: relative,
                size: metadata.size(),
                mtime_ns: stat_cache::mtime_ns(&metadata),
                inode: metadata.ino(),
                kind: stat_cache::file_kind(&metadata),
                executable: false,
                target: blob_id,
            });
            entries.push(TreeEntry {
                name,
                kind: tree::KIND_SYMLINK,
                target: blob_id,
            });
        } else if metadata.is_file() {
            let executable = stat_cache::executable(&metadata);
            let target = match stat_cache::lookup(cache, &relative) {
                Some(entry)
                    if stat_cache::matches(entry, &metadata, executable, now_ms, cache.written_ms) =>
                {
                    entry.target
                }
                _ => {
                    let data = fs::read(&file_path)?;
                    add_blob(txn, &data)
                }
            };
            new_cache.push(CacheEntry {
                path: relative,
                size: metadata.size(),
                mtime_ns: stat_cache::mtime_ns(&metadata),
                inode: metadata.ino(),
                kind: stat_cache::file_kind(&metadata),
                executable,
                target,
            });
            entries.push(TreeEntry {
                name,
                kind: if executable {
                    tree::KIND_EXECUTABLE
                } else {
                    tree::KIND_FILE
                },
                target,
            });
        }
    }
    if entries.is_empty() {
        return Ok(None);
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(Some(txn.add_object(TYPE_TREE, tree::encode(&entries)?)))
}

fn path_to_os_string(bytes: &[u8]) -> PathBuf {
    PathBuf::from(crate::store::layout::os_string(bytes))
}

fn flatten_any(
    store: &mut Store,
    writer: &Writer,
    tree_id: Id,
    prefix: &mut Vec<u8>,
    output: &mut Vec<FlatEntry>,
    depth: usize,
) -> Result<()> {
    if depth > 4096 {
        return Err(Error::new("tree nesting too deep"));
    }
    let body = match writer.find_cached(tree_id) {
        Some(body) => body.to_vec(),
        None => store
            .body(tree_id, TYPE_TREE)?
            .ok_or_else(|| Error::new("missing tree"))?,
    };
    let tree = tree::decode(&body)?;
    for entry in tree.entries {
        let old_length = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(&entry.name);
        if entry.kind == tree::KIND_SUBTREE {
            flatten_any(store, writer, entry.target, prefix, output, depth + 1)?;
        } else {
            output.push(FlatEntry {
                path: prefix.clone(),
                kind: entry.kind,
                target: entry.target,
            });
        }
        prefix.truncate(old_length);
    }
    Ok(())
}

fn detect_exact_renames(
    store: &mut Store,
    writer: &Writer,
    old_tree: Id,
    new_tree: Id,
) -> Result<Vec<Rename>> {
    let mut old_entries = Vec::new();
    flatten_any(store, writer, old_tree, &mut Vec::new(), &mut old_entries, 0)?;
    let mut new_entries = Vec::new();
    flatten_any(store, writer, new_tree, &mut Vec::new(), &mut new_entries, 0)?;
    old_entries.sort_by(|left, right| left.path.cmp(&right.path));
    new_entries.sort_by(|left, right| left.path.cmp(&right.path));

    let deleted: Vec<&FlatEntry> = old_entries
        .iter()
        .filter(|entry| tree::find_flat(&new_entries, &entry.path).is_none())
        .collect();
    let added: Vec<&FlatEntry> = new_entries
        .iter()
        .filter(|entry| tree::find_flat(&old_entries, &entry.path).is_none())
        .collect();
    let mut used_old = vec![false; deleted.len()];
    let mut used_new = vec![false; added.len()];
    let mut renames = Vec::new();
    for (old_index, old) in deleted.iter().enumerate() {
        if used_old[old_index] {
            continue;
        }
        for (new_index, new) in added.iter().enumerate() {
            if used_new[new_index] {
                continue;
            }
            if old.target == new.target {
                renames.push(Rename {
                    parent_index: 0,
                    kind: 0,
                    from_path: old.path.clone(),
                    to_path: new.path.clone(),
                });
                used_old[old_index] = true;
                used_new[new_index] = true;
                break;
            }
        }
    }
    Ok(renames)
}

fn mark_native(root: &Path, id: Id) -> Result<()> {
    let path = crate::store::layout::git_map_dir(root).join("native");
    crate::store::layout::append_file(&path, format!("{}\n", id.to_hex()).as_bytes())
}
