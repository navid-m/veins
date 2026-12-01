use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::core::{self, IgnoreRules};
use crate::error::{Error, Result};
use crate::identity;
use crate::object::blob;
use crate::object::commit::{self, Commit, Rename};
use crate::object::id::Id;
use crate::object::path;
use crate::object::tree::{
    self, FlatEntry, KIND_CONFLICT, KIND_EXECUTABLE, KIND_FILE, KIND_SUBTREE, KIND_SYMLINK,
    TreeEntry,
};
use crate::object::{TYPE_COMMIT, TYPE_TREE};
use crate::store::Txn;
use crate::store::graph;
use crate::store::ops;
use crate::store::reader::Store;
use crate::store::writer::Writer;
use crate::time;
use crate::worktree::attributes::{self, AttributeEol, AttributeRules, AttributeText};
use crate::worktree::stat_cache::{self, Cache, CacheEntry};

pub fn run(root: &Path) -> Result<bool> {
    let mut store = Store::open(root)?;
    run_with(root, &mut store)
}

fn name_ends_with(name: &[u8], suffix: &[u8]) -> bool {
    name.len() >= suffix.len() && &name[name.len() - suffix.len()..] == suffix
}

fn sidecar_base(name: &[u8]) -> Option<Vec<u8>> {
    if name_ends_with(name, b".base") && name.len() > 5 {
        return Some(name[..name.len() - 5].to_vec());
    }
    if name_ends_with(name, b".ours") && name.len() > 5 {
        return Some(name[..name.len() - 5].to_vec());
    }
    if name_ends_with(name, b".theirs") && name.len() > 7 {
        return Some(name[..name.len() - 7].to_vec());
    }
    let mut digits = 0;
    while digits < name.len() && name[name.len() - 1 - digits].is_ascii_digit() {
        digits += 1;
    }
    if digits > 0 {
        let stem = &name[..name.len() - digits];
        if stem.len() > 5 && name_ends_with(stem, b".base") {
            return Some(stem[..stem.len() - 5].to_vec());
        }
        if stem.len() > 7 && name_ends_with(stem, b".theirs") {
            return Some(stem[..stem.len() - 7].to_vec());
        }
    }
    None
}

fn join_rel(base: &[u8], name: &[u8]) -> Vec<u8> {
    path::join(base, name)
}

struct BuildState {
    failed: bool,
    added_files: usize,
    deleted_files: usize,
}

enum PlanKind {
    Conflict,
    Directory,
    Symlink,
    File,
}

struct Plan {
    kind: PlanKind,
    name: Vec<u8>,
    rel: Vec<u8>,
    path: PathBuf,
    info: core::StatInfo,
    target: Option<Id>,
    child_old: Option<Id>,
    executable: bool,
    needs_read: bool,
    trusted: bool,
    tracked: bool,
}

fn build_dir(
    txn: &mut Txn,
    store: &mut Store,
    root: &Path,
    base: &[u8],
    old_tree_id: Option<Id>,
    base_rules: &IgnoreRules,
    attributes: &AttributeRules,
    cache_valid: bool,
    cache: &Cache,
    new_cache: &mut Vec<CacheEntry>,
    now_ms: i64,
    state: &mut BuildState,
    include_untracked: bool,
    readonly: bool,
    depth: usize,
) -> Result<Option<Id>> {
    if depth > crate::object::MAX_TREE_DEPTH {
        state.failed = true;
        return Ok(None);
    }

    let mut local = base_rules.clone();
    let base_text = String::from_utf8_lossy(base);
    core::ignore_load_file(&mut local, root, &base_text, ".vnexclude");
    core::ignore_load_file(&mut local, root, &base_text, ".gitignore");

    let old_tree = match old_tree_id {
        Some(id) => {
            let body = store.body(id, TYPE_TREE)?.ok_or_else(|| {
                Error::new(format!(
                    "missing tree {} at {}",
                    id.to_hex(),
                    String::from_utf8_lossy(base)
                ))
            })?;
            match tree::decode(&body).ok() {
                Some(tree) => Some(tree),
                None => {
                    state.failed = true;
                    return Ok(None);
                }
            }
        }
        None => None,
    };

    let directory = if base.is_empty() {
        root.to_path_buf()
    } else {
        root.join(core::path_from_bytes(base))
    };
    if !directory.is_dir() {
        state.failed = true;
        return Ok(None);
    }

    let mut names = core::list_directory(&directory);
    names.sort();

    // Parallel stat pays off well before the hashing threshold below; most
    // repositories keep directories in the tens-to-hundreds of entries. Keep
    // each path alongside its metadata so the plan below can reuse it.
    let infos: Vec<(Option<core::StatInfo>, PathBuf)> = if names.len() >= 64 {
        names
            .par_iter()
            .map(|name| {
                let path = directory.join(core::path_from_bytes(name));
                (core::stat_path(&path), path)
            })
            .collect()
    } else {
        names
            .iter()
            .map(|name| {
                let path = directory.join(core::path_from_bytes(name));
                (core::stat_path(&path), path)
            })
            .collect()
    };

    let mut plans: Vec<Plan> = Vec::with_capacity(names.len());
    for (name, (info, path)) in names.iter().zip(infos) {
        if name == b".veins" || name == b".git" {
            continue;
        }
        let Some(info) = info else {
            continue;
        };
        if let Some(tree) = &old_tree
            && let Some(sidecar) = sidecar_base(name)
        {
            if let Some(found) = tree::find_entry(tree, &sidecar) {
                if tree.entries[found].kind == KIND_CONFLICT {
                    continue;
                }
            }
        }
        let relative = join_rel(base, name);
        let relative_text = String::from_utf8_lossy(&relative);
        let is_dir = info.kind == 2;
        let ignored = core::ignore_ignored(&local, &relative_text, is_dir);
        let old_index = old_tree
            .as_ref()
            .and_then(|tree| tree::find_entry(tree, name));
        if let (Some(found), Some(tree)) = (old_index, old_tree.as_ref())
            && tree.entries[found].kind == KIND_CONFLICT
        {
            plans.push(Plan {
                kind: PlanKind::Conflict,
                name: name.clone(),
                rel: relative,
                path,
                info,
                target: Some(tree.entries[found].target),
                child_old: None,
                executable: false,
                needs_read: false,
                trusted: false,
                tracked: true,
            });
            continue;
        }
        if ignored && old_index.is_none() {
            continue;
        }
        if !include_untracked && old_index.is_none() {
            continue;
        }
        let tracked = old_index.is_some();
        let mut plan = Plan {
            kind: if is_dir {
                PlanKind::Directory
            } else if info.kind == 3 {
                PlanKind::Symlink
            } else {
                PlanKind::File
            },
            name: name.clone(),
            rel: relative,
            path,
            info,
            target: None,
            child_old: None,
            executable: info.executable,
            needs_read: false,
            trusted: false,
            tracked,
        };
        if is_dir {
            if let (Some(found), Some(tree)) = (old_index, old_tree.as_ref()) {
                let entry = &tree.entries[found];
                if entry.kind == KIND_SUBTREE {
                    plan.child_old = Some(entry.target);
                }
            }
        } else if info.kind == 3 {
            if !tracked {
                state.added_files += 1;
            }
        } else if info.kind == 1 {
            if !tracked {
                state.added_files += 1;
            }
            if readonly && !tracked {
                plan.target = Some(Id::default());
            } else if cache_valid
                && let Some(entry) = stat_cache::lookup(cache, &plan.rel)
                && stat_cache::matches(entry, &plan.info, plan.executable, now_ms, cache.written_ms)
            {
                plan.target = Some(entry.target);
                plan.trusted = entry.trusted;
            }
            plan.needs_read = plan.target.is_none();
        }
        plans.push(plan);
    }

    if let Some(tree) = &old_tree {
        for entry in &tree.entries {
            if matches!(entry.kind, KIND_FILE | KIND_EXECUTABLE | KIND_SYMLINK)
                && !plans.iter().any(|plan| plan.name == entry.name)
            {
                state.deleted_files += 1;
            }
        }
    }

    let jobs: Vec<usize> = plans
        .iter()
        .enumerate()
        .filter(|(_, plan)| matches!(plan.kind, PlanKind::File) && plan.needs_read)
        .map(|(index, _)| index)
        .collect();
    let job_bytes: u64 = jobs.iter().map(|index| plans[*index].info.size).sum();

    // Spinning up rayon costs more than it saves for the small, common case;
    // only parallelise once there is enough hashing work to amortise it.
    const PARALLEL_HASH_MIN_BYTES: u64 = 32 * 1024 * 1024;
    let built: Vec<Option<(blob::BlobBuild, bool)>> = if job_bytes >= PARALLEL_HASH_MIN_BYTES {
        jobs.par_iter()
            .map(|index| read_build(&plans[*index], attributes))
            .collect()
    } else {
        jobs.iter()
            .map(|index| read_build(&plans[*index], attributes))
            .collect()
    };

    for (job, build) in jobs.iter().zip(built) {
        let Some((build, trusted)) = build else {
            state.failed = true;
            return Ok(None);
        };
        for object in build.objects {
            txn.add_known(object.kind, object.id, object.body);
        }
        plans[*job].target = Some(build.root);
        plans[*job].trusted = plans[*job].trusted || trusted;
    }

    let mut entries = Vec::with_capacity(plans.len());
    for plan in plans {
        match plan.kind {
            PlanKind::Conflict => {
                if let Some(target) = plan.target {
                    entries.push(TreeEntry {
                        name: plan.name,
                        kind: KIND_CONFLICT,
                        target,
                    });
                }
            }
            PlanKind::Directory => {
                let child = build_dir(
                    txn,
                    store,
                    root,
                    &plan.rel,
                    plan.child_old,
                    &local,
                    attributes,
                    cache_valid,
                    cache,
                    new_cache,
                    now_ms,
                    state,
                    include_untracked,
                    readonly,
                    depth + 1,
                )?;
                if state.failed {
                    return Ok(None);
                }
                if let Some(child) = child {
                    entries.push(TreeEntry {
                        name: plan.name,
                        kind: KIND_SUBTREE,
                        target: child,
                    });
                }
            }
            PlanKind::Symlink => {
                let placeholder = readonly && !plan.tracked;
                let target = if placeholder {
                    Id::default()
                } else {
                    let Some(target) = core::path_read_symlink(&plan.path) else {
                        state.failed = true;
                        return Ok(None);
                    };
                    let Some(build) = read_blob_from_bytes(txn, &target) else {
                        state.failed = true;
                        return Ok(None);
                    };
                    build
                };
                entries.push(TreeEntry {
                    name: plan.name,
                    kind: tree::KIND_SYMLINK,
                    target,
                });
                if !placeholder {
                    new_cache.push(CacheEntry {
                        path: plan.rel,
                        size: plan.info.size,
                        mtime_ns: plan.info.mtime_ns,
                        inode: plan.info.inode,
                        kind: plan.info.kind,
                        executable: false,
                        target,
                        trusted: false,
                    });
                }
            }
            PlanKind::File => {
                let Some(target) = plan.target else {
                    state.failed = true;
                    return Ok(None);
                };
                let placeholder = readonly && !plan.tracked;
                if !placeholder {
                    new_cache.push(CacheEntry {
                        path: plan.rel,
                        size: plan.info.size,
                        mtime_ns: plan.info.mtime_ns,
                        inode: plan.info.inode,
                        kind: plan.info.kind,
                        executable: plan.executable,
                        target,
                        trusted: plan.trusted,
                    });
                }
                entries.push(TreeEntry {
                    name: plan.name,
                    kind: if plan.executable {
                        tree::KIND_EXECUTABLE
                    } else {
                        tree::KIND_FILE
                    },
                    target,
                });
            }
        }
    }

    if entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(txn.add_object(TYPE_TREE, tree::encode(&entries)?)))
}

fn read_build(plan: &Plan, attributes: &AttributeRules) -> Option<(blob::BlobBuild, bool)> {
    let data = core::read_file_opt(&plan.path, 0)?;
    let path_attributes = attributes.lookup(&String::from_utf8_lossy(&plan.rel));
    let build = if path_attributes.eol != AttributeEol::None
        && path_attributes.text != AttributeText::Binary
    {
        blob::build(&attributes::normalize_eol(&data, path_attributes.eol))
    } else {
        blob::build(&data)
    };
    let trusted = plan.info.mtime_ns % 1_000_000 != 0
        && core::stat_path(&plan.path).is_some_and(|again| {
            again.size == plan.info.size
                && again.mtime_ns == plan.info.mtime_ns
                && again.inode == plan.info.inode
                && again.kind == plan.info.kind
                && again.executable == plan.info.executable
        });
    Some((build, trusted))
}

fn read_blob_from_bytes(txn: &mut Txn, data: &[u8]) -> Option<Id> {
    let build = blob::build(data);
    for object in build.objects {
        txn.add_known(object.kind, object.id, object.body);
    }
    Some(build.root)
}

#[derive(Default)]
struct FastState {
    ok: bool,
    changed_files: HashMap<Vec<u8>, (Id, bool)>,
    changed_dirs: HashSet<Vec<u8>>,
    updates: Vec<(usize, CacheEntry)>,
    cache_dirty: bool,
}

#[derive(Default)]
struct DirChildren {
    files: HashSet<Vec<u8>>,
    dirs: HashSet<Vec<u8>>,
}

fn cache_children(cache: &Cache) -> HashMap<Vec<u8>, DirChildren> {
    let mut children: HashMap<Vec<u8>, DirChildren> = HashMap::new();
    for entry in &cache.entries {
        let path = &entry.path;
        if let Some(slash) = path.iter().rposition(|byte| *byte == b'/') {
            let parent = path[..slash].to_vec();
            children
                .entry(parent)
                .or_default()
                .files
                .insert(path[slash + 1..].to_vec());
            let mut prefix = Vec::new();
            let mut start = 0;
            for position in 0..=slash {
                if position == slash || path[position] == b'/' {
                    if position > start {
                        let component = path[start..position].to_vec();
                        children
                            .entry(prefix.clone())
                            .or_default()
                            .dirs
                            .insert(component.clone());
                        if !prefix.is_empty() {
                            prefix.push(b'/');
                        }
                        prefix.extend_from_slice(&component);
                    }
                    start = position + 1;
                }
            }
        } else {
            children
                .entry(Vec::new())
                .or_default()
                .files
                .insert(path.clone());
        }
    }
    children
}

fn fast_scan_dir(
    txn: &mut Txn,
    root: &Path,
    base: &[u8],
    cache: &Cache,
    expected: &HashMap<Vec<u8>, DirChildren>,
    now_ms: i64,
    state: &mut FastState,
    depth: usize,
) -> Result<bool> {
    if depth > crate::object::MAX_TREE_DEPTH {
        state.ok = false;
        return Ok(false);
    }
    let directory = if base.is_empty() {
        root.to_path_buf()
    } else {
        root.join(core::path_from_bytes(base))
    };
    if !directory.is_dir() {
        state.ok = false;
        return Ok(false);
    }
    let mut names = core::list_directory(&directory);
    names.sort();
    let infos: Vec<(Option<crate::core::StatInfo>, PathBuf)> = if names.len() >= 64 {
        names
            .par_iter()
            .map(|name| {
                let path = directory.join(core::path_from_bytes(name));
                (core::stat_path(&path), path)
            })
            .collect()
    } else {
        names
            .iter()
            .map(|name| {
                let path = directory.join(core::path_from_bytes(name));
                (core::stat_path(&path), path)
            })
            .collect()
    };
    let mut visible_files = HashSet::new();
    let mut visible_dirs = HashSet::new();
    for (name, (info, _)) in names.iter().zip(&infos) {
        if name == b".veins" || name == b".git" {
            continue;
        }
        let Some(info) = info else {
            state.ok = false;
            return Ok(false);
        };
        if info.kind == 2 {
            visible_dirs.insert(name.clone());
        } else if info.kind == 1 {
            visible_files.insert(name.clone());
        } else {
            state.ok = false;
            return Ok(false);
        }
    }
    let empty = DirChildren::default();
    let children = expected.get(base).unwrap_or(&empty);
    if visible_files != children.files || visible_dirs != children.dirs {
        state.ok = false;
        return Ok(false);
    }

    let mut changed = false;
    for (name, (info, path)) in names.iter().zip(infos) {
        if name == b".veins" || name == b".git" {
            continue;
        }
        let Some(info) = info else {
            state.ok = false;
            return Ok(false);
        };
        let rel = join_rel(base, name);
        if info.kind == 2 {
            if fast_scan_dir(txn, root, &rel, cache, expected, now_ms, state, depth + 1)? {
                changed = true;
            }
            if !state.ok {
                return Ok(false);
            }
            continue;
        }
        let Some(index) = stat_cache::lookup_index(cache, &rel) else {
            state.ok = false;
            return Ok(false);
        };
        let cached = &cache.entries[index];
        if stat_cache::matches(cached, &info, info.executable, now_ms, cache.written_ms) {
            continue;
        }
        let Some(data) = core::read_file_opt(&path, 0) else {
            state.ok = false;
            return Ok(false);
        };
        let build = blob::build(&data);
        for object in build.objects {
            txn.add_known(object.kind, object.id, object.body);
        }
        let trusted = info.mtime_ns % 1_000_000 != 0
            && core::stat_path(&path).is_some_and(|again| {
                again.size == info.size
                    && again.mtime_ns == info.mtime_ns
                    && again.inode == info.inode
                    && again.kind == info.kind
                    && again.executable == info.executable
            });
        if build.root != cached.target || info.executable != cached.executable {
            state
                .changed_files
                .insert(rel.clone(), (build.root, info.executable));
            changed = true;
        }
        let updated = CacheEntry {
            path: rel,
            size: info.size,
            mtime_ns: info.mtime_ns,
            inode: info.inode,
            kind: info.kind,
            executable: info.executable,
            target: build.root,
            trusted,
        };
        if updated.size != cached.size
            || updated.mtime_ns != cached.mtime_ns
            || updated.inode != cached.inode
            || updated.kind != cached.kind
            || updated.executable != cached.executable
            || updated.target != cached.target
            || updated.trusted != cached.trusted
        {
            state.updates.push((index, updated));
            state.cache_dirty = true;
        }
    }
    if changed {
        state.changed_dirs.insert(base.to_vec());
    }
    Ok(changed)
}

fn fast_build_dir(
    txn: &mut Txn,
    store: &mut Store,
    base: &[u8],
    old_tree: Id,
    state: &FastState,
    depth: usize,
) -> Result<Option<Id>> {
    if depth > crate::object::MAX_TREE_DEPTH {
        return Ok(None);
    }
    if !state.changed_dirs.contains(base) {
        return Ok(Some(old_tree));
    }
    let Some(body) = store.body(old_tree, TYPE_TREE)? else {
        return Ok(None);
    };
    let mut tree = tree::decode(&body)?;
    let mut rel = Vec::new();
    for entry in &mut tree.entries {
        rel.clear();
        rel.extend_from_slice(base);
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(&entry.name);
        if entry.kind == KIND_SUBTREE {
            let Some(child) = fast_build_dir(txn, store, &rel, entry.target, state, depth + 1)?
            else {
                return Ok(None);
            };
            entry.target = child;
        } else if let Some((target, executable)) = state.changed_files.get(&rel) {
            entry.target = *target;
            entry.kind = if *executable {
                KIND_EXECUTABLE
            } else {
                KIND_FILE
            };
        }
    }
    Ok(Some(
        txn.add_object(TYPE_TREE, tree::encode(&tree.entries)?),
    ))
}

struct ScanOutcome {
    new_tree: Id,
    used_fast: bool,
    fast_cache_dirty: bool,
    cache_entries: Vec<CacheEntry>,
    added_files: usize,
    deleted_files: usize,
    now_ms: i64,
}

fn scan_worktree(
    root: &Path,
    store: &mut Store,
    txn: &mut Txn,
    old_tree: Option<Id>,
    include_untracked: bool,
    readonly: bool,
) -> Result<ScanOutcome> {
    let mut rules = core::ignore_empty();
    core::ignore_load_root(&mut rules, root);
    let mut cache = stat_cache::load(root);
    let attributes = AttributeRules::load(root);
    let cache_valid = !attributes.changed_since(cache.written_ms);
    let now_ms = time::now_millis();
    let mut used_fast = false;
    let mut fast_cache_dirty = false;
    let mut fast_root = None;
    if let Some(old) = old_tree
        && cache_valid
        && attributes.is_empty()
        && rules.items.is_empty()
    {
        let mut fast = FastState {
            ok: true,
            ..FastState::default()
        };
        let expected = cache_children(&cache);
        let changed = fast_scan_dir(txn, root, b"", &cache, &expected, now_ms, &mut fast, 0)?;
        if fast.ok {
            let root_id = if changed {
                fast_build_dir(txn, store, b"", old, &fast, 0)?
            } else {
                Some(old)
            };
            if let Some(root_id) = root_id {
                for (index, entry) in fast.updates {
                    cache.entries[index] = entry;
                }
                fast_cache_dirty = fast.cache_dirty;
                used_fast = true;
                fast_root = Some(root_id);
            }
        }
    }
    let mut new_cache = Vec::new();
    let mut state = BuildState {
        failed: false,
        added_files: 0,
        deleted_files: 0,
    };
    let new_tree = if let Some(root_id) = fast_root {
        root_id
    } else {
        let built = build_dir(
            txn,
            store,
            root,
            b"",
            old_tree,
            &rules,
            &attributes,
            cache_valid,
            &cache,
            &mut new_cache,
            now_ms,
            &mut state,
            include_untracked,
            readonly,
            0,
        )?;
        match built {
            Some(id) => id,
            None if !state.failed => txn.add_object(TYPE_TREE, tree::encode(&[])?),
            None => return Err(Error::new("failed to build working-copy tree")),
        }
    };
    let cache_entries = if used_fast { cache.entries } else { new_cache };
    Ok(ScanOutcome {
        new_tree,
        used_fast,
        fast_cache_dirty,
        cache_entries,
        added_files: state.added_files,
        deleted_files: state.deleted_files,
        now_ms,
    })
}

fn save_scan_cache(root: &Path, scan: &mut ScanOutcome) -> Result<()> {
    if scan.used_fast {
        if scan.fast_cache_dirty {
            stat_cache::save(root, &mut scan.cache_entries, scan.now_ms)?;
        }
    } else {
        stat_cache::save(root, &mut scan.cache_entries, scan.now_ms)?;
    }
    Ok(())
}

pub fn run_with(root: &Path, store: &mut Store) -> Result<bool> {
    run_with_mode(root, store, true)
}

pub fn run_tracked_with(root: &Path, store: &mut Store) -> Result<bool> {
    run_with_mode(root, store, false)
}

fn run_with_mode(root: &Path, store: &mut Store, include_untracked: bool) -> Result<bool> {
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
    let old_empty = match &old_commit {
        Some(commit) if commit.parents.len() == 1 => graph::load_commit(store, commit.parents[0])?
            .is_some_and(|parent| parent.root_tree == commit.root_tree),
        _ => false,
    };

    let mut scan = scan_worktree(root, store, &mut txn, old_tree, include_untracked, false)?;
    if old_tree == Some(scan.new_tree) {
        save_scan_cache(root, &mut scan)?;
        return Ok(false);
    }

    let committer = identity::signature(root);
    let (parents, change_id, message, author, extra) = match &old_commit {
        Some(commit) => (
            commit.parents.clone(),
            commit.change_id,
            commit.message.clone(),
            if old_empty {
                committer.clone()
            } else {
                commit.author.clone()
            },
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

    let mut renames = old_commit
        .as_ref()
        .map(|commit| commit.renames.clone())
        .unwrap_or_default();
    if !scan.used_fast
        && scan.added_files > 0
        && scan.deleted_files > 0
        && let Some(old) = old_tree
    {
        let mut detected = detect_renames(store, txn.writer(), old, scan.new_tree)?;
        renames.append(&mut detected);
    }
    renames.sort_by(|left, right| {
        left.parent_index
            .cmp(&right.parent_index)
            .then_with(|| left.to_path.cmp(&right.to_path))
    });

    let new_commit = Commit {
        version: 1,
        parents,
        root_tree: scan.new_tree,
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
        ops::move_tags(txn.view_mut(), old_id, commit_id);
    }
    if let Some(current) = core::current_bookmark_name(root)
        && ops::find_bookmark(txn.view(), current.as_bytes()).is_some()
    {
        ops::set_bookmark_target(txn.view_mut(), current.as_bytes(), commit_id);
    }
    ops::set_workspace(txn.view_mut(), commit_id);
    ops::rebuild_heads(txn.view_mut());
    txn.finish("snapshot")?;
    store.refresh()?;
    mark_native(root, commit_id)?;
    save_scan_cache(root, &mut scan)?;
    Ok(true)
}

pub struct WorkTreeScan {
    pub entries: Vec<FlatEntry>,
    pub renames: Vec<Rename>,
}

/// Builds the working-copy tree in memory without writing objects or operations.
pub fn scan_working_copy(root: &Path, store: &mut Store) -> Result<WorkTreeScan> {
    let mut txn = Txn::begin(root, store)?;
    let old_commit = match ops::working_copy_id(txn.view()) {
        Some(working_copy) => Some(
            graph::load_commit(store, working_copy)?
                .ok_or_else(|| Error::new("missing working-copy commit"))?,
        ),
        None => None,
    };
    let old_tree = old_commit.as_ref().map(|commit| commit.root_tree);
    let scan = scan_worktree(root, store, &mut txn, old_tree, true, true)?;
    let mut entries = Vec::new();
    flatten_any(
        store,
        Some(txn.writer()),
        scan.new_tree,
        &mut Vec::new(),
        &mut entries,
        0,
    )?;
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(WorkTreeScan {
        entries,
        renames: old_commit.map(|commit| commit.renames).unwrap_or_default(),
    })
}

fn flatten_any(
    store: &mut Store,
    writer: Option<&Writer>,
    tree_id: Id,
    prefix: &mut Vec<u8>,
    output: &mut Vec<FlatEntry>,
    depth: usize,
) -> Result<()> {
    if depth > crate::object::MAX_TREE_DEPTH {
        return Err(Error::new("tree nesting too deep"));
    }
    let body = match writer.and_then(|writer| writer.find_cached(TYPE_TREE, tree_id)) {
        Some(body) => body.to_vec(),
        None => store
            .body(tree_id, TYPE_TREE)?
            .ok_or_else(|| Error::new(format!("missing tree {}", tree_id.to_hex())))?,
    };
    let tree = tree::decode(&body)?;
    for entry in tree.entries {
        let old_length = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(&entry.name);
        if entry.kind == KIND_SUBTREE {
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

fn detect_renames(
    store: &mut Store,
    writer: &Writer,
    old_tree: Id,
    new_tree: Id,
) -> Result<Vec<Rename>> {
    if let Some(found) = crate::merge::rename::detect(store, writer, old_tree, new_tree)? {
        return Ok(found);
    }
    let mut old_entries = Vec::new();
    flatten_any(store, None, old_tree, &mut Vec::new(), &mut old_entries, 0)?;
    let mut new_entries = Vec::new();
    flatten_any(
        store,
        Some(writer),
        new_tree,
        &mut Vec::new(),
        &mut new_entries,
        0,
    )?;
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
    if core::append_file(&path, format!("{}\n", id.to_hex()).as_bytes()) {
        Ok(())
    } else {
        Err(Error::new("cannot write native marker"))
    }
}

pub fn path_to_os_string(bytes: &[u8]) -> PathBuf {
    core::path_from_bytes(bytes)
}
