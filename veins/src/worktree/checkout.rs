use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::cli::output;
use crate::core;
use crate::error::{Error, Result};
use crate::object::blob::{self, BlobForm};
use crate::object::conflict::{self, Conflict, ConflictValue};
use crate::object::id::Id;
use crate::object::path::valid_checkout_path;
use crate::object::tree::{self, FlatEntry};
use crate::platform;
use crate::protocol::promisor;
use crate::store::Txn;
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::attributes::{self, AttributeEol, AttributeRules, AttributeText};
use crate::worktree::snapshot;
use crate::worktree::stat_cache::{self, CacheEntry};

pub fn run(root: &Path, revision: &str) -> Result<()> {
    let mut store = Store::open(root)?;
    snapshot::run_with(root, &mut store)?;

    let view = ops::current_view(root, &mut store)?
        .ok_or_else(|| Error::new("no operation state; import a repository first"))?;
    let target = graph::resolve_revision(&mut store, &view, revision)?
        .ok_or_else(|| Error::new(format!("unknown revision: {revision}")))?;
    let target_commit =
        graph::load_commit(&mut store, target)?.ok_or_else(|| Error::new("cannot read commit"))?;

    let bookmark_checkout = !revision.is_empty()
        && revision != "@"
        && ops::find_bookmark(&view, revision.as_bytes()).is_some();
    let detach_bookmark = !revision.is_empty() && revision != "@" && !bookmark_checkout;

    let working_copy = ops::working_copy_id(&view);
    let working_commit = match working_copy {
        Some(id) => graph::load_commit(&mut store, id)?,
        None => None,
    };
    let old_root = working_commit.as_ref().map(|commit| commit.root_tree);

    if old_root != Some(target_commit.root_tree) {
        let progress = core::Progress::new("checking out files", 0);
        materialize_with_progress(
            root,
            &mut store,
            old_root,
            target_commit.root_tree,
            Some(&progress),
        )?;
    }

    if working_copy != Some(target) {
        let already_empty_child = working_commit.as_ref().is_some_and(|commit| {
            commit.parents.len() == 1
                && commit.parents[0] == target
                && commit.root_tree == target_commit.root_tree
                && commit.message.is_empty()
        });
        if !already_empty_child {
            let mut txn = Txn::begin(root, &mut store)?;
            if let (Some(old_id), Some(commit)) = (working_copy, working_commit.as_ref()) {
                crate::store::guard::prepare_abandon(
                    &mut store,
                    txn.view_mut(),
                    commit,
                    old_id,
                    "checking out another revision",
                )?;
                ops::remove_head(txn.view_mut(), old_id);
            }
            let child = create_working_copy_commit(&mut txn, &mut store, target)?;
            ops::set_workspace(txn.view_mut(), child);
            ops::rebuild_heads(txn.view_mut());
            txn.finish("checkout")?;
        }
    }
    if bookmark_checkout {
        core::set_current_bookmark(root, revision);
    } else if detach_bookmark {
        core::clear_current_bookmark(root);
    }
    Ok(())
}

fn create_working_copy_commit(txn: &mut Txn, store: &mut Store, parent: Id) -> Result<Id> {
    let loaded = graph::load_commit(store, parent)?
        .ok_or_else(|| Error::new("cannot read parent commit"))?;
    let signature = crate::identity::signature(store.root());
    let commit = crate::object::commit::Commit {
        version: 1,
        parents: vec![parent],
        root_tree: loaded.root_tree,
        change_id: crate::identity::random_change_id(),
        author: signature.clone(),
        committer: signature,
        message: Vec::new(),
        renames_state: crate::object::commit::RENAMES_RECORDED,
        renames: Vec::new(),
        extra: Vec::new(),
    };
    Ok(txn.add_object(
        crate::object::TYPE_COMMIT,
        crate::object::commit::encode(&commit),
    ))
}

fn sidecar_suffixes() -> Vec<String> {
    let mut suffixes = vec![
        ".base".to_string(),
        ".ours".to_string(),
        ".theirs".to_string(),
    ];
    for number in 2..=64 {
        suffixes.push(format!(".base{number}"));
        suffixes.push(format!(".theirs{number}"));
    }
    suffixes
}

fn remove_any(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn prune_empty_parents(root: &Path, relative: &[u8]) -> Result<()> {
    let mut end = relative.len();
    while end > 0 {
        let Some(position) = relative[..end].iter().rposition(|byte| *byte == b'/') else {
            break;
        };
        let path = root.join(core::path_from_bytes(&relative[..position]));
        if fs::remove_dir(&path).is_err() {
            break;
        }
        end = position;
    }
    Ok(())
}

fn remove_tracked_path(root: &Path, relative: &[u8]) -> Result<()> {
    let path = root.join(core::path_from_bytes(relative));
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            remove_any(&path)?;
            prune_empty_parents(root, relative)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn delete_sidecars(root: &Path, path: &[u8]) -> Result<()> {
    for suffix in sidecar_suffixes() {
        let mut full = path.to_vec();
        full.extend_from_slice(suffix.as_bytes());
        remove_tracked_path(root, &full)?;
    }
    Ok(())
}

fn has_symlink_component(root: &Path, relative: &[u8]) -> bool {
    let mut current = root.to_path_buf();
    let mut start = 0;
    for index in 0..relative.len() {
        if relative[index] != b'/' {
            continue;
        }
        if index == start {
            return true;
        }
        current = current.join(core::path_from_bytes(&relative[start..index]));
        if core::stat_path(&current).is_some_and(|info| info.kind == 3) {
            return true;
        }
        start = index + 1;
    }
    false
}

fn ensure_safe_dirs(root: &Path, relative: &[u8]) -> Result<()> {
    if relative.is_empty() {
        return Ok(());
    }
    let mut current = root.to_path_buf();
    let mut start = 0;
    for index in 0..=relative.len() {
        let at_end = index == relative.len();
        if !at_end && relative[index] != b'/' {
            continue;
        }
        let component = &relative[start..index];
        if component.is_empty() {
            return Err(Error::new("empty path component"));
        }
        if at_end {
            break;
        }
        current = current.join(core::path_from_bytes(component));
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(Error::new("unsafe path component"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(create_error)
                        if create_error.kind() == std::io::ErrorKind::AlreadyExists =>
                    {
                        if !fs::symlink_metadata(&current).is_ok_and(|metadata| {
                            metadata.is_dir() && !metadata.file_type().is_symlink()
                        }) {
                            return Err(Error::new("unsafe path component"));
                        }
                    }
                    Err(create_error) => return Err(create_error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
        start = index + 1;
    }
    Ok(())
}

fn write_bytes(root: &Path, relative: &[u8], data: &[u8], executable: bool) -> Result<()> {
    let display = String::from_utf8_lossy(relative);
    if !valid_checkout_path(relative) {
        return Err(Error::new(format!(
            "checkout failed at: {display}: invalid path"
        )));
    }
    if has_symlink_component(root, relative) {
        return Err(Error::new(format!(
            "checkout failed at: {display}: path traverses a symlink"
        )));
    }
    ensure_safe_dirs(root, relative).map_err(|error| {
        Error::new(format!(
            "checkout failed at: {display}: cannot create parent directory: {error}"
        ))
    })?;
    let path = root.join(core::path_from_bytes(relative));
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            return Err(Error::new(format!(
                "checkout failed at: {display}: destination is a directory"
            )));
        }
        if metadata.file_type().is_symlink() {
            fs::remove_file(&path)?;
        }
    }
    if !core::write_file(&path, data) {
        return Err(Error::new(format!(
            "checkout failed at: {display}: cannot write file"
        )));
    }
    let mode = if executable { 0o755 } else { 0o644 };
    platform::set_mode(&path, mode).map_err(|error| {
        Error::new(format!(
            "checkout failed at: {display}: cannot set file mode: {error}"
        ))
    })?;
    Ok(())
}

fn write_symlink(root: &Path, relative: &[u8], target: &[u8]) -> Result<()> {
    let display = String::from_utf8_lossy(relative);
    if !valid_checkout_path(relative) {
        return Err(Error::new(format!(
            "checkout failed at: {display}: invalid path"
        )));
    }
    if has_symlink_component(root, relative) {
        return Err(Error::new(format!(
            "checkout failed at: {display}: path traverses a symlink"
        )));
    }
    ensure_safe_dirs(root, relative).map_err(|error| {
        Error::new(format!(
            "checkout failed at: {display}: cannot create parent directory: {error}"
        ))
    })?;
    let path = root.join(core::path_from_bytes(relative));
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            return Err(Error::new(format!(
                "checkout failed at: {display}: destination is a directory"
            )));
        }
        remove_any(&path)?;
    }
    platform::create_symlink(&core::path_from_bytes(target), &path).map_err(|error| {
        Error::new(format!(
            "checkout failed at: {display}: cannot create symlink: {error}"
        ))
    })?;
    Ok(())
}

fn write_entry(
    store: &Store,
    root: &Path,
    entry: &FlatEntry,
    attributes: &AttributeRules,
) -> Result<()> {
    let path = String::from_utf8_lossy(&entry.path);
    let data = graph::read_blob_loaded(store, entry.target)?.ok_or_else(|| {
        Error::new(format!(
            "checkout failed at: {path}: cannot read blob {}",
            entry.target.to_hex()
        ))
    })?;
    if entry.kind == tree::KIND_SYMLINK {
        return write_symlink(root, &entry.path, &data);
    }
    let path_attributes = attributes.lookup(&String::from_utf8_lossy(&entry.path));
    if path_attributes.eol != AttributeEol::None && path_attributes.text != AttributeText::Binary {
        let normalized = attributes::normalize_eol(&data, path_attributes.eol);
        write_bytes(
            root,
            &entry.path,
            &normalized,
            entry.kind == tree::KIND_EXECUTABLE,
        )
    } else {
        write_bytes(
            root,
            &entry.path,
            &data,
            entry.kind == tree::KIND_EXECUTABLE,
        )
    }
}

pub(crate) fn collect_blob_chunks(
    store: &Store,
    id: Id,
    seen: &mut std::collections::HashSet<Id>,
    output: &mut Vec<Id>,
) -> Result<()> {
    if !seen.insert(id) {
        return Ok(());
    }
    let Some(body) = store.body_loaded(id, crate::object::TYPE_BLOB)? else {
        return Ok(());
    };
    let Ok(blob) = blob::decode(&body) else {
        return Ok(());
    };
    match blob.form {
        BlobForm::Leaf => {
            for entry in blob.entries {
                output.push(entry.id);
            }
        }
        BlobForm::Interior => {
            for entry in blob.entries {
                collect_blob_chunks(store, entry.id, seen, output)?;
            }
        }
        BlobForm::Inline => {}
    }
    Ok(())
}

fn collect_conflict_chunks(
    store: &mut Store,
    id: Id,
    seen_conflicts: &mut std::collections::HashSet<Id>,
    seen_blobs: &mut std::collections::HashSet<Id>,
    output: &mut Vec<Id>,
) -> Result<()> {
    if !seen_conflicts.insert(id) {
        return Ok(());
    }
    let Some(body) = store.body_loaded(id, crate::object::TYPE_CONFLICT)? else {
        return Ok(());
    };
    let Ok(conflict) = conflict::decode(&body) else {
        return Ok(());
    };
    for value in conflict.adds.iter().chain(conflict.removes.iter()) {
        let Some(target) = value.target else {
            continue;
        };
        match value.kind {
            tree::KIND_SUBTREE => {
                for entry in tree::flatten(store, target)? {
                    collect_entry_chunks(store, &entry, seen_conflicts, seen_blobs, output)?;
                }
            }
            tree::KIND_CONFLICT => {
                collect_conflict_chunks(store, target, seen_conflicts, seen_blobs, output)?;
            }
            tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK => {
                collect_blob_chunks(store, target, seen_blobs, output)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_entry_chunks(
    store: &mut Store,
    entry: &FlatEntry,
    seen_conflicts: &mut std::collections::HashSet<Id>,
    seen_blobs: &mut std::collections::HashSet<Id>,
    output: &mut Vec<Id>,
) -> Result<()> {
    match entry.kind {
        tree::KIND_CONFLICT => {
            collect_conflict_chunks(store, entry.target, seen_conflicts, seen_blobs, output)?;
        }
        tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK => {
            collect_blob_chunks(store, entry.target, seen_blobs, output)?;
        }
        _ => {}
    }
    Ok(())
}

fn delete_stale(root: &Path, old_entries: &[FlatEntry], new_entries: &[FlatEntry]) -> Result<()> {
    for entry in old_entries {
        if entry.kind == tree::KIND_SUBMODULE {
            continue;
        }
        if tree::find_flat(new_entries, &entry.path).is_some() {
            continue;
        }
        remove_tracked_path(root, &entry.path)?;
        if entry.kind == tree::KIND_CONFLICT {
            delete_sidecars(root, &entry.path)?;
        }
    }
    Ok(())
}

fn load_conflict(store: &mut Store, id: Id) -> Result<Option<Conflict>> {
    let Some(body) = store.body(id, crate::object::TYPE_CONFLICT)? else {
        return Ok(None);
    };
    Ok(Some(conflict::decode(&body)?))
}

fn write_tree_side(
    store: &mut Store,
    root: &Path,
    tree_id: Id,
    prefix: &[u8],
    attributes: &AttributeRules,
) -> Result<()> {
    let entries = tree::flatten(store, tree_id)?;
    for entry in entries {
        if entry.kind == tree::KIND_CONFLICT || entry.kind == tree::KIND_SUBMODULE {
            continue;
        }
        let path = crate::object::path::join(prefix, &entry.path);
        write_entry(store, root, &FlatEntry { path, ..entry }, attributes)?;
    }
    Ok(())
}

fn materialize_value(
    store: &mut Store,
    root: &Path,
    path: &[u8],
    value: &ConflictValue,
    attributes: &AttributeRules,
) -> Result<()> {
    if value.kind == 0 {
        return remove_tracked_path(root, path);
    }
    let target = value
        .target
        .ok_or_else(|| Error::new("conflict value has no target"))?;
    if value.kind == tree::KIND_SUBTREE {
        remove_tracked_path(root, path)?;
        return write_tree_side(store, root, target, path, attributes);
    }
    write_entry(
        store,
        root,
        &FlatEntry {
            path: path.to_vec(),
            kind: value.kind,
            target,
        },
        attributes,
    )
}

fn materialize_conflict(
    store: &mut Store,
    root: &Path,
    path: &[u8],
    target: Id,
    attributes: &AttributeRules,
) -> Result<()> {
    let conflict =
        load_conflict(store, target)?.ok_or_else(|| Error::new("cannot read conflict value"))?;
    for (index, value) in conflict.removes.iter().enumerate() {
        let suffix = if index == 0 {
            ".base".to_string()
        } else {
            format!(".base{}", index + 1)
        };
        let mut full = path.to_vec();
        full.extend_from_slice(suffix.as_bytes());
        materialize_value(store, root, &full, value, attributes)?;
    }
    for (index, value) in conflict.adds.iter().enumerate() {
        let suffix = match index {
            0 => ".ours".to_string(),
            1 => ".theirs".to_string(),
            _ => format!(".theirs{}", index + 1),
        };
        let mut full = path.to_vec();
        full.extend_from_slice(suffix.as_bytes());
        materialize_value(store, root, &full, value, attributes)?;
    }
    if let Some(first) = conflict.adds.first() {
        materialize_value(store, root, path, first, attributes)?;
    } else {
        remove_tracked_path(root, path)?;
    }
    Ok(())
}

fn save_checkout_cache(root: &Path, entries: &[FlatEntry]) -> Result<()> {
    let now_ms = crate::time::now_millis();
    let mut cache = Vec::new();
    for entry in entries {
        if !matches!(
            entry.kind,
            tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK
        ) {
            continue;
        }
        let Some(info) = core::stat_path(&root.join(core::path_from_bytes(&entry.path))) else {
            continue;
        };
        cache.push(CacheEntry {
            path: entry.path.clone(),
            size: info.size,
            mtime_ns: info.mtime_ns,
            inode: info.inode,
            kind: info.kind,
            executable: info.executable,
            target: entry.target,
            trusted: true,
        });
    }
    stat_cache::save(root, &mut cache, now_ms)
}

pub fn materialize(
    root: &Path,
    store: &mut Store,
    old_root: Option<Id>,
    new_root: Id,
) -> Result<()> {
    materialize_with_progress(root, store, old_root, new_root, None)
}

pub fn materialize_with_progress(
    root: &Path,
    store: &mut Store,
    old_root: Option<Id>,
    new_root: Id,
    progress: Option<&core::Progress>,
) -> Result<()> {
    if old_root == Some(new_root) {
        return Ok(());
    }
    let old_entries = match old_root {
        Some(id) => tree::flatten(store, id)?,
        None => Vec::new(),
    };
    let attributes = AttributeRules::load(root);
    let new_entries = tree::flatten(store, new_root)?;
    let old_by_path: HashMap<&[u8], &FlatEntry> = old_entries
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();

    let mut directories: Vec<Vec<u8>> = Vec::new();
    let mut files: Vec<FlatEntry> = Vec::new();
    let mut conflicts: Vec<FlatEntry> = Vec::new();
    for entry in &new_entries {
        if !valid_checkout_path(&entry.path) {
            return Err(Error::new(format!(
                "checkout tree validation failed at: {}",
                String::from_utf8_lossy(&entry.path)
            )));
        }
        for index in 0..entry.path.len() {
            if entry.path[index] == b'/' {
                directories.push(entry.path[..index].to_vec());
            }
        }
        match entry.kind {
            tree::KIND_CONFLICT => conflicts.push(entry.clone()),
            tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK => {
                let unchanged = old_by_path
                    .get(entry.path.as_slice())
                    .is_some_and(|old| old.kind == entry.kind && old.target == entry.target);
                if !unchanged {
                    files.push(entry.clone());
                }
            }
            _ => {}
        }
    }

    let suffixes = sidecar_suffixes();
    for conflict in &conflicts {
        for suffix in &suffixes {
            let mut full = conflict.path.clone();
            full.extend_from_slice(suffix.as_bytes());
            if tree::find_flat(&old_entries, &full).is_some() {
                return Err(Error::new(format!(
                    "conflict sidecar would overwrite a tracked path: {}",
                    String::from_utf8_lossy(&full)
                )));
            }
        }
    }

    for entry in &old_entries {
        if entry.kind == tree::KIND_CONFLICT {
            delete_sidecars(root, &entry.path)?;
        }
    }

    delete_stale(root, &old_entries, &new_entries)?;
    directories.sort();
    directories.dedup();
    for directory in &directories {
        ensure_safe_dirs(root, directory)?;
    }
    ensure_safe_dirs(root, b"")?;

    store.preload()?;
    if store.has_promisor() {
        let mut seen_conflicts = std::collections::HashSet::new();
        let mut seen_blobs = std::collections::HashSet::new();
        let mut chunks = Vec::new();
        for entry in files.iter().chain(conflicts.iter()) {
            collect_entry_chunks(
                store,
                entry,
                &mut seen_conflicts,
                &mut seen_blobs,
                &mut chunks,
            )?;
        }
        let mut missing = Vec::new();
        for id in chunks {
            if !store.contains(id) {
                missing.push(id);
            }
        }
        if !missing.is_empty() {
            promisor::fetch_chunks(root, &missing)?;
            store.refresh()?;
            store.preload()?;
        }
    }
    if let Some(progress) = progress
        && (!files.is_empty() || !conflicts.is_empty())
    {
        progress.set_total(files.len() + conflicts.len());
    }
    let write_all = |entry: &FlatEntry| -> Result<()> {
        write_entry(store, root, entry, &attributes)?;
        if let Some(progress) = progress {
            progress.advance(1);
        }
        Ok(())
    };
    let written = if std::thread::available_parallelism().map_or(false, |n| n.get() > 1) {
        files.par_iter().try_for_each(write_all)
    } else {
        files.iter().try_for_each(write_all)
    };
    if let Err(error) = written {
        if let Some(progress) = progress {
            progress.clear();
        }
        return Err(error);
    }
    for conflict in &conflicts {
        if let Err(error) =
            materialize_conflict(store, root, &conflict.path, conflict.target, &attributes)
        {
            if let Some(progress) = progress {
                progress.clear();
            }
            return Err(error);
        }
        if let Some(progress) = progress {
            progress.advance(1);
        }
    }

    save_checkout_cache(root, &new_entries)?;
    if let Some(progress) = progress {
        progress.finish();
    }
    output::info_prefix();
    println!("checked out {} files", files.len());
    Ok(())
}

pub fn materialize_optional(
    root: &Path,
    store: &mut Store,
    old_root: Option<Id>,
    new_root: Option<Id>,
) -> Result<()> {
    match new_root {
        Some(new_root) => materialize(root, store, old_root, new_root),
        None => {
            let old_entries = match old_root {
                Some(id) => tree::flatten(store, id)?,
                None => Vec::new(),
            };
            delete_stale(root, &old_entries, &[])?;
            clear_stat_cache(root);
            Ok(())
        }
    }
}

/// Write selected tree entries into the working directory without touching any
/// path that was not selected.
pub fn restore_entries(root: &Path, store: &mut Store, entries: &[FlatEntry]) -> Result<usize> {
    if entries.is_empty() {
        return Ok(0);
    }
    let attributes = AttributeRules::load(root);
    store.preload()?;
    if store.has_promisor() {
        let mut seen_conflicts = std::collections::HashSet::new();
        let mut seen_blobs = std::collections::HashSet::new();
        let mut chunks = Vec::new();
        for entry in entries {
            collect_entry_chunks(
                store,
                entry,
                &mut seen_conflicts,
                &mut seen_blobs,
                &mut chunks,
            )?;
        }
        let mut missing = Vec::new();
        for id in chunks {
            if !store.contains(id) {
                missing.push(id);
            }
        }
        if !missing.is_empty() {
            promisor::fetch_chunks(root, &missing)?;
            store.refresh()?;
            store.preload()?;
        }
    }
    let mut restored = 0usize;
    for entry in entries {
        match entry.kind {
            tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK => {
                write_entry(store, root, entry, &attributes)?;
                restored += 1;
            }
            tree::KIND_CONFLICT => {
                materialize_conflict(store, root, &entry.path, entry.target, &attributes)?;
                restored += 1;
            }
            _ => {}
        }
    }
    if restored > 0 {
        clear_stat_cache(root);
    }
    Ok(restored)
}

pub fn clear_stat_cache(root: &Path) {
    let _ = fs::remove_file(layout::working_copy_dir(root).join("stat-cache"));
}

pub fn path_buf(bytes: &[u8]) -> PathBuf {
    core::path_from_bytes(bytes)
}
