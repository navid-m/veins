use std::collections::{HashMap, HashSet};

use crate::error::{Error, Result};
use crate::object::blob::{self, BlobForm};
use crate::object::commit::{self, Commit};
use crate::object::id::{Id, is_hex_prefix, prefix_matches};
use crate::object::tree::{self, FlatEntry, KIND_CONFLICT, KIND_MISSING, KIND_SUBTREE};
use crate::object::view::View;
use crate::object::{TYPE_BLOB, TYPE_CHUNK, TYPE_COMMIT};
use crate::store::ops;
use crate::store::reader::Store;

pub fn load_commit(store: &mut Store, id: Id) -> Result<Option<Commit>> {
    let Some(body) = store.body(id, TYPE_COMMIT)? else {
        return Ok(None);
    };
    Ok(Some(commit::decode(&body)?))
}

/// Load a commit without re-hashing its body. Callers that forward the object
/// to a peer which validates it (push/fetch) can use this.
pub fn load_commit_unchecked(store: &mut Store, id: Id) -> Result<Option<Commit>> {
    let Some(body) = store.body_unchecked(id, TYPE_COMMIT)? else {
        return Ok(None);
    };
    Ok(Some(commit::decode(&body)?))
}

pub fn has_changes(store: &mut Store, commit: &Commit) -> Result<bool> {
    if let Some(parent) = commit.parents.first() {
        let Some(parent) = load_commit(store, *parent)? else {
            return Ok(true);
        };
        return Ok(parent.root_tree != commit.root_tree);
    }
    Ok(!tree::flatten(store, commit.root_tree)?.is_empty())
}

pub fn collect_commits(store: &mut Store, start: &[Id]) -> Result<Vec<Id>> {
    let mut output = Vec::new();
    let mut stack = Vec::new();
    let mut seen = HashSet::new();
    for id in start {
        if seen.insert(*id) {
            stack.push(*id);
        }
    }
    while let Some(id) = stack.pop() {
        output.push(id);
        if let Some(commit) = load_commit(store, id)? {
            for parent in commit.parents {
                if seen.insert(parent) {
                    stack.push(parent);
                }
            }
        }
    }
    Ok(output)
}

pub struct LogNode {
    pub id: Id,
    pub seconds: i64,
    pub parents: Vec<Id>,
}

pub fn order_log_nodes(nodes: &[LogNode]) -> Vec<usize> {
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, HashMap};
    let mut index = HashMap::new();
    for (position, node) in nodes.iter().enumerate() {
        index.insert(node.id, position);
    }
    let mut unemitted = vec![0usize; nodes.len()];
    for node in nodes {
        for parent in &node.parents {
            if let Some(found) = index.get(parent) {
                unemitted[*found] += 1;
            }
        }
    }
    let mut ready = BinaryHeap::new();
    for (position, node) in nodes.iter().enumerate() {
        if unemitted[position] == 0 {
            ready.push((node.seconds, Reverse(position)));
        }
    }
    let mut emitted = vec![false; nodes.len()];
    let mut order = Vec::with_capacity(nodes.len());
    while let Some((_, Reverse(position))) = ready.pop() {
        if emitted[position] {
            continue;
        }
        emitted[position] = true;
        order.push(position);
        for parent in &nodes[position].parents {
            let Some(found) = index.get(parent).copied() else {
                continue;
            };
            if unemitted[found] > 0 {
                unemitted[found] -= 1;
            }
            if unemitted[found] == 0 {
                ready.push((nodes[found].seconds, Reverse(found)));
            }
        }
    }
    for position in 0..nodes.len() {
        if !emitted[position] {
            order.push(position);
        }
    }
    order
}

pub fn view_roots(view: &View) -> Vec<Id> {
    let mut roots = Vec::new();
    let mut add = |id: Id| {
        if !roots.contains(&id) {
            roots.push(id);
        }
    };
    for head in &view.heads {
        add(*head);
    }
    for bookmark in &view.bookmarks {
        for id in bookmark.targets.adds.iter().flatten() {
            add(*id);
        }
    }
    for tag in &view.tags {
        add(tag.target);
    }
    for workspace in &view.working_copies {
        add(workspace.target);
    }
    roots
}

pub fn all_commits(store: &mut Store, view: &View) -> Result<Vec<Id>> {
    collect_commits(store, &view_roots(view))
}

pub fn bookmark_target(view: &View, name: &[u8]) -> Option<Id> {
    view.bookmarks.iter().find_map(|bookmark| {
        if bookmark.name == name
            && bookmark.targets.adds.len() == 1
            && bookmark.targets.adds[0].is_some()
        {
            bookmark.targets.adds[0]
        } else {
            None
        }
    })
}

fn is_change_id_prefix(text: &str) -> bool {
    if text.is_empty() || text.len() > 26 {
        return false;
    }
    text.bytes().all(|byte| {
        let lower = byte.to_ascii_lowercase();
        lower.is_ascii_lowercase() || (b'2'..=b'7').contains(&lower)
    })
}

pub fn resolve_revision(store: &mut Store, view: &View, revision: &str) -> Result<Option<Id>> {
    if revision.is_empty() || revision == "@" {
        return Ok(ops::working_copy_id(view));
    }
    if let Some(id) = bookmark_target(view, revision.as_bytes()) {
        return Ok(Some(id));
    }
    if let Some(id) = view
        .tags
        .iter()
        .find(|tag| tag.name == revision.as_bytes())
        .map(|tag| tag.target)
    {
        return Ok(Some(id));
    }
    if let Some(id) = view.remote_refs.iter().find_map(|reference| {
        let mut joined = reference.remote.clone();
        joined.push(b'/');
        joined.extend_from_slice(&reference.name);
        (joined == revision.as_bytes()).then_some(reference.target)
    }) {
        return Ok(Some(id));
    }

    if revision.len() == 64 {
        if let Ok(id) = Id::from_hex(revision)
            && load_commit(store, id)?.is_some()
        {
            return Ok(Some(id));
        }
        return Ok(None);
    }

    let hex_prefix = is_hex_prefix(revision);
    let change_prefix = is_change_id_prefix(revision);
    if !hex_prefix && !change_prefix {
        return Ok(None);
    }

    let ids = all_commits(store, view)?;
    let mut matches = Vec::new();
    if hex_prefix {
        for id in &ids {
            if prefix_matches(&id.to_hex(), revision) {
                matches.push(*id);
            }
        }
    }
    if matches.is_empty() && change_prefix {
        for id in &ids {
            if let Some(commit) = load_commit(store, *id)? {
                let encoded = base32_encode(commit.change_id);
                if prefix_matches(&encoded, revision) {
                    matches.push(*id);
                }
            }
        }
    }
    if matches.len() == 1 {
        Ok(Some(matches[0]))
    } else {
        Ok(None)
    }
}

pub fn base32_encode(value: [u8; 16]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut output = String::with_capacity(26);
    let mut buffer = 0u64;
    let mut bits = 0usize;
    for byte in value {
        buffer = (buffer << 8) | u64::from(byte);
        bits += 8;
        while bits >= 5 {
            let shift = bits - 5;
            let index = ((buffer >> shift) & 31) as usize;
            output.push(ALPHABET[index] as char);
            bits = shift;
        }
        if bits == 0 {
            buffer = 0;
        } else {
            buffer &= (1u64 << bits) - 1;
        }
    }
    if bits > 0 {
        output.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    output
}

pub fn short_change_ids(ids: &[String]) -> Vec<String> {
    use std::collections::{HashMap, HashSet};
    let unique: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let max_len = unique.iter().map(|id| id.len()).max().unwrap_or(0);
    let mut counts: Vec<HashMap<String, usize>> = (0..=max_len).map(|_| HashMap::new()).collect();
    for id in &unique {
        for length in 4..=id.len() {
            *counts[length].entry(id[..length].to_string()).or_insert(0) += 1;
        }
    }
    ids.iter()
        .map(|id| {
            let mut length = 4.min(id.len());
            while length < id.len() && counts[length].get(&id[..length]).copied().unwrap_or(0) > 1 {
                length += 1;
            }
            id[..length].to_string()
        })
        .collect()
}

pub fn short_change_id(ids: &[String], index: usize) -> String {
    let target = &ids[index];
    let mut length = 4.min(target.len());
    while length < target.len() {
        let prefix = &target[..length];
        let unique = ids.iter().enumerate().all(|(other_index, other)| {
            other_index == index || other == target || !other.starts_with(prefix)
        });
        if unique {
            break;
        }
        length += 1;
    }
    target[..length].to_string()
}

fn append_blob(store: &Store, id: Id, output: &mut Vec<u8>, depth: usize) -> Result<bool> {
    if depth > 64 {
        return Err(Error::new("blob nesting too deep"));
    }
    if let Some(data) = crate::git::read_lazy_blob(store.root(), id) {
        output.extend_from_slice(&data);
        return Ok(true);
    }
    let Some(body) = store.body_raw_loaded(id, TYPE_BLOB)? else {
        return Ok(false);
    };
    let blob = blob::decode(&body)?;
    match blob.form {
        BlobForm::Inline => {
            output.extend_from_slice(&blob.data);
        }
        BlobForm::Leaf => {
            let total: u64 = blob.entries.iter().map(|entry| entry.length).sum();
            if let Ok(total) = usize::try_from(total) {
                if total <= crate::object::MAX_OBJECT_BODY {
                    output.reserve(total);
                }
            }
            for entry in blob.entries {
                let Some(chunk) = store.body_raw_loaded(entry.id, TYPE_CHUNK)? else {
                    return Ok(false);
                };
                output.extend_from_slice(&chunk);
            }
        }
        BlobForm::Interior => {
            for entry in blob.entries {
                if !append_blob(store, entry.id, output, depth + 1)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

fn append_blob_mut(store: &mut Store, id: Id, output: &mut Vec<u8>, depth: usize) -> Result<bool> {
    if depth > 64 {
        return Err(Error::new("blob nesting too deep"));
    }
    if let Some(data) = crate::git::read_lazy_blob(store.root(), id) {
        output.extend_from_slice(&data);
        return Ok(true);
    }
    let Some(body) = store.body_unchecked(id, TYPE_BLOB)? else {
        return Ok(false);
    };
    let blob = blob::decode(&body)?;
    match blob.form {
        BlobForm::Inline => output.extend_from_slice(&blob.data),
        BlobForm::Leaf => {
            let total: u64 = blob.entries.iter().map(|entry| entry.length).sum();
            if let Ok(total) = usize::try_from(total)
                && total <= crate::object::MAX_OBJECT_BODY
            {
                output.reserve(total);
            }
            for entry in blob.entries {
                let Some(chunk) = store.body_unchecked(entry.id, TYPE_CHUNK)? else {
                    return Ok(false);
                };
                output.extend_from_slice(&chunk);
            }
        }
        BlobForm::Interior => {
            for entry in blob.entries {
                if !append_blob_mut(store, entry.id, output, depth + 1)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

pub fn read_blob_loaded(store: &Store, id: Id) -> Result<Option<Vec<u8>>> {
    let mut output = Vec::new();
    if append_blob(store, id, &mut output, 0)? {
        Ok(Some(output))
    } else {
        Ok(None)
    }
}

pub fn read_blob(store: &mut Store, id: Id) -> Result<Option<Vec<u8>>> {
    let mut output = Vec::new();
    if append_blob_mut(store, id, &mut output, 0)? {
        Ok(Some(output))
    } else {
        Ok(None)
    }
}

#[derive(Clone, Copy, Default)]
pub struct BlobMeasure {
    pub bytes: u64,
    pub lines: u64,
    pub has_nul: bool,
    line_has_content: bool,
}

fn scan_blob_bytes(data: &[u8], out: &mut BlobMeasure) {
    if out.bytes < 8192 {
        let prefix = data.len().min((8192 - out.bytes) as usize);
        if data[..prefix].contains(&0) {
            out.has_nul = true;
        }
    }
    let mut remaining = data;
    while !remaining.is_empty() {
        let newline = crate::platform::find_byte(b'\n', remaining);
        let length = newline.unwrap_or(remaining.len());
        if !out.line_has_content
            && remaining[..length]
                .iter()
                .any(|byte| !matches!(*byte, b' ' | b'\t' | b'\r'))
        {
            out.line_has_content = true;
        }
        let Some(newline) = newline else {
            break;
        };
        if out.line_has_content {
            out.lines += 1;
            out.line_has_content = false;
        }
        remaining = &remaining[newline + 1..];
    }
    out.bytes += data.len() as u64;
}

fn measure_blob_into(
    store: &Store,
    id: Id,
    output: &mut BlobMeasure,
    depth: usize,
) -> Result<bool> {
    if depth > 64 {
        return Err(Error::new("blob nesting too deep"));
    }
    let Some(body) = store.body_raw_loaded(id, TYPE_BLOB)? else {
        return Ok(false);
    };
    if body.first() == Some(&0) {
        // Inline blobs are the common case for small files. Measure the bytes
        // straight out of the body instead of copying them into a Blob.
        let mut reader = crate::encoding::Reader::new(&body);
        reader.u8()?;
        let data = reader.bytes(crate::object::INLINE_THRESHOLD)?;
        reader.finish()?;
        scan_blob_bytes(data, output);
        return Ok(true);
    }
    let blob = blob::decode(&body)?;
    match blob.form {
        BlobForm::Inline => scan_blob_bytes(&blob.data, output),
        BlobForm::Leaf => {
            for entry in blob.entries {
                let Some(chunk) = store.body_raw_loaded(entry.id, TYPE_CHUNK)? else {
                    return Ok(false);
                };
                scan_blob_bytes(&chunk, output);
            }
        }
        BlobForm::Interior => {
            for entry in blob.entries {
                if !measure_blob_into(store, entry.id, output, depth + 1)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

pub fn measure_blob_loaded(store: &Store, id: Id, output: &mut BlobMeasure) -> Result<bool> {
    if !measure_blob_into(store, id, output, 0)? {
        return Ok(false);
    }
    if output.line_has_content {
        output.lines += 1;
        output.line_has_content = false;
    }
    Ok(true)
}

#[derive(Clone)]
pub struct TreeChange {
    pub path: Vec<u8>,
    pub old_kind: u8,
    pub new_kind: u8,
    pub old_id: Option<Id>,
    pub new_id: Option<Id>,
}

fn load_tree(store: &mut Store, id: Id) -> Result<tree::Tree> {
    let body = store
        .body(id, crate::object::TYPE_TREE)?
        .ok_or_else(|| Error::new(format!("missing tree {}", id.to_hex())))?;
    tree::decode(&body)
}

fn emit_tree_side(
    store: &mut Store,
    tree_id: Id,
    prefix: &mut Vec<u8>,
    output: &mut Vec<TreeChange>,
    old: bool,
    depth: usize,
) -> Result<()> {
    if depth > crate::object::MAX_TREE_DEPTH {
        return Err(Error::new("tree nesting too deep"));
    }
    let tree = load_tree(store, tree_id)?;
    for entry in tree.entries {
        let old_length = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(&entry.name);
        if entry.kind == KIND_SUBTREE {
            emit_tree_side(store, entry.target, prefix, output, old, depth + 1)?;
        } else if old {
            output.push(TreeChange {
                path: prefix.clone(),
                old_kind: entry.kind,
                new_kind: KIND_MISSING,
                old_id: Some(entry.target),
                new_id: None,
            });
        } else {
            output.push(TreeChange {
                path: prefix.clone(),
                old_kind: KIND_MISSING,
                new_kind: entry.kind,
                old_id: None,
                new_id: Some(entry.target),
            });
        }
        prefix.truncate(old_length);
    }
    Ok(())
}

fn compare_tree_ids(
    store: &mut Store,
    old: Option<Id>,
    new: Option<Id>,
    prefix: &mut Vec<u8>,
    output: &mut Vec<TreeChange>,
    depth: usize,
) -> Result<()> {
    if depth > crate::object::MAX_TREE_DEPTH {
        return Err(Error::new("tree nesting too deep"));
    }
    let (old, new) = match (old, new) {
        (Some(old), Some(new)) => {
            if old == new {
                return Ok(());
            }
            (old, new)
        }
        (None, None) => return Ok(()),
        (Some(old), None) => {
            emit_tree_side(store, old, prefix, output, true, depth + 1)?;
            return Ok(());
        }
        (None, Some(new)) => {
            emit_tree_side(store, new, prefix, output, false, depth + 1)?;
            return Ok(());
        }
    };

    let old_tree = load_tree(store, old)?;
    let new_tree = load_tree(store, new)?;
    let mut old_index = 0;
    let mut new_index = 0;
    while old_index < old_tree.entries.len() || new_index < new_tree.entries.len() {
        let ordering = if old_index >= old_tree.entries.len() {
            std::cmp::Ordering::Greater
        } else if new_index >= new_tree.entries.len() {
            std::cmp::Ordering::Less
        } else {
            old_tree.entries[old_index]
                .name
                .cmp(&new_tree.entries[new_index].name)
        };
        match ordering {
            std::cmp::Ordering::Less => {
                let entry = &old_tree.entries[old_index];
                let old_length = prefix.len();
                if !prefix.is_empty() {
                    prefix.push(b'/');
                }
                prefix.extend_from_slice(&entry.name);
                if entry.kind == KIND_SUBTREE {
                    emit_tree_side(store, entry.target, prefix, output, true, depth + 1)?;
                } else {
                    output.push(TreeChange {
                        path: prefix.clone(),
                        old_kind: entry.kind,
                        new_kind: KIND_MISSING,
                        old_id: Some(entry.target),
                        new_id: None,
                    });
                }
                prefix.truncate(old_length);
                old_index += 1;
            }
            std::cmp::Ordering::Greater => {
                let entry = &new_tree.entries[new_index];
                let old_length = prefix.len();
                if !prefix.is_empty() {
                    prefix.push(b'/');
                }
                prefix.extend_from_slice(&entry.name);
                if entry.kind == KIND_SUBTREE {
                    emit_tree_side(store, entry.target, prefix, output, false, depth + 1)?;
                } else {
                    output.push(TreeChange {
                        path: prefix.clone(),
                        old_kind: KIND_MISSING,
                        new_kind: entry.kind,
                        old_id: None,
                        new_id: Some(entry.target),
                    });
                }
                prefix.truncate(old_length);
                new_index += 1;
            }
            std::cmp::Ordering::Equal => {
                let old_entry = &old_tree.entries[old_index];
                let new_entry = &new_tree.entries[new_index];
                let old_length = prefix.len();
                if !prefix.is_empty() {
                    prefix.push(b'/');
                }
                prefix.extend_from_slice(&old_entry.name);
                if old_entry.kind == KIND_SUBTREE && new_entry.kind == KIND_SUBTREE {
                    compare_tree_ids(
                        store,
                        Some(old_entry.target),
                        Some(new_entry.target),
                        prefix,
                        output,
                        depth + 1,
                    )?;
                } else if old_entry.kind == KIND_SUBTREE {
                    emit_tree_side(store, old_entry.target, prefix, output, true, depth + 1)?;
                    output.push(TreeChange {
                        path: prefix.clone(),
                        old_kind: KIND_MISSING,
                        new_kind: new_entry.kind,
                        old_id: None,
                        new_id: Some(new_entry.target),
                    });
                } else if new_entry.kind == KIND_SUBTREE {
                    output.push(TreeChange {
                        path: prefix.clone(),
                        old_kind: old_entry.kind,
                        new_kind: KIND_MISSING,
                        old_id: Some(old_entry.target),
                        new_id: None,
                    });
                    emit_tree_side(store, new_entry.target, prefix, output, false, depth + 1)?;
                } else if old_entry.kind != new_entry.kind || old_entry.target != new_entry.target {
                    output.push(TreeChange {
                        path: prefix.clone(),
                        old_kind: old_entry.kind,
                        new_kind: new_entry.kind,
                        old_id: Some(old_entry.target),
                        new_id: Some(new_entry.target),
                    });
                }
                prefix.truncate(old_length);
                old_index += 1;
                new_index += 1;
            }
        }
    }
    Ok(())
}

pub fn compare_trees(
    store: &mut Store,
    old_tree: Option<Id>,
    new_tree: Option<Id>,
) -> Result<Vec<TreeChange>> {
    let mut changes = Vec::new();
    compare_tree_ids(store, old_tree, new_tree, &mut Vec::new(), &mut changes, 0)?;
    changes.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(changes)
}

pub fn compare_flat(old: &[FlatEntry], new: &[FlatEntry]) -> Vec<TreeChange> {
    let mut changes = Vec::new();
    let mut old_index = 0;
    let mut new_index = 0;
    while old_index < old.len() || new_index < new.len() {
        let ordering = if old_index >= old.len() {
            std::cmp::Ordering::Greater
        } else if new_index >= new.len() {
            std::cmp::Ordering::Less
        } else {
            old[old_index].path.cmp(&new[new_index].path)
        };
        match ordering {
            std::cmp::Ordering::Less => {
                let entry = &old[old_index];
                changes.push(TreeChange {
                    path: entry.path.clone(),
                    old_kind: entry.kind,
                    new_kind: KIND_MISSING,
                    old_id: Some(entry.target),
                    new_id: None,
                });
                old_index += 1;
            }
            std::cmp::Ordering::Greater => {
                let entry = &new[new_index];
                changes.push(TreeChange {
                    path: entry.path.clone(),
                    old_kind: KIND_MISSING,
                    new_kind: entry.kind,
                    old_id: None,
                    new_id: Some(entry.target),
                });
                new_index += 1;
            }
            std::cmp::Ordering::Equal => {
                let old_entry = &old[old_index];
                let new_entry = &new[new_index];
                if old_entry.kind != new_entry.kind || old_entry.target != new_entry.target {
                    changes.push(TreeChange {
                        path: old_entry.path.clone(),
                        old_kind: old_entry.kind,
                        new_kind: new_entry.kind,
                        old_id: Some(old_entry.target),
                        new_id: Some(new_entry.target),
                    });
                }
                old_index += 1;
                new_index += 1;
            }
        }
    }
    changes
}

pub fn flatten(store: &mut Store, tree_id: Id) -> Result<Vec<FlatEntry>> {
    tree::flatten(store, tree_id)
}

fn conflicted_into(
    store: &mut Store,
    tree_id: Id,
    depth: usize,
    cache: &mut HashMap<Id, bool>,
) -> Result<bool> {
    if depth > crate::object::MAX_TREE_DEPTH {
        return Ok(true);
    }
    if let Some(known) = cache.get(&tree_id) {
        return Ok(*known);
    }
    let Some(body) = store.body(tree_id, crate::object::TYPE_TREE)? else {
        cache.insert(tree_id, true);
        return Ok(true);
    };
    let mut found = false;
    let scanned = tree::scan(&body, |_name, kind, target| {
        if found {
            return Ok(());
        }
        if kind == KIND_CONFLICT {
            found = true;
            return Ok(());
        }
        if kind == KIND_SUBTREE && conflicted_into(store, target, depth + 1, cache)? {
            found = true;
        }
        Ok(())
    });
    if scanned.is_err() {
        cache.insert(tree_id, true);
        return Ok(true);
    }
    cache.insert(tree_id, found);
    Ok(found)
}

pub fn tree_conflicted_with(
    store: &mut Store,
    tree_id: Id,
    cache: &mut std::collections::HashMap<Id, bool>,
) -> Result<bool> {
    conflicted_into(store, tree_id, 0, cache)
}

pub fn tree_conflicted(store: &mut Store, tree_id: Id) -> Result<bool> {
    let mut cache = std::collections::HashMap::new();
    conflicted_into(store, tree_id, 0, &mut cache)
}
