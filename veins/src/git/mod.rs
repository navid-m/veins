use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::core;
use crate::error::{Error, Result};
use crate::identity;
use crate::object::blob;
use crate::object::commit::{self, Commit};
use crate::object::id::Id;
use crate::object::tree::{self, TreeEntry};
use crate::object::view::{self, Bookmark, TagRef};
use crate::object::{TYPE_COMMIT, TYPE_CONFLICT, TYPE_TREE};
use crate::protocol::promisor;
use crate::store::Txn;
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::checkout;

pub mod object;

pub use object::{Oid, lazy_blob_id, lazy_blob_oid};

use object::{
    IdMap, ObjectKind, ParsedCommit, Repo, load_map, load_raw, save_map, save_raw, write_loose,
    write_ref,
};

fn mirror_dir(root: &Path) -> PathBuf {
    layout::git_dir(root)
}

fn run_git(arguments: &[&str], cwd: Option<&Path>, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    command.args(arguments);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().map_err(Error::from)?;
    if let Some(data) = stdin {
        use std::io::Write;
        let mut pipe = child
            .stdin
            .take()
            .ok_or_else(|| Error::new("cannot open git stdin"))?;
        pipe.write_all(data).map_err(Error::from)?;
    }
    let output = child.wait_with_output().map_err(Error::from)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        return Err(Error::new(if message.is_empty() {
            format!("git exited with status {}", output.status)
        } else {
            message.to_string()
        }));
    }
    Ok(output.stdout)
}

fn report_error(context: &str, error: Error) -> i32 {
    crate::cli::output::error_prefix();
    println!("{context}: {error}");
    1
}

fn git_dir_command(arguments: &[&str], mirror: &Path, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut full = vec!["--git-dir", mirror.to_str().unwrap_or("")];
    full.extend_from_slice(arguments);
    run_git(&full, None, stdin)
}

pub fn prepare_mirror(root: &Path, source: &str) -> i32 {
    object::prepare_mirror(root, Path::new(source))
}

pub fn configure_remote(root: &Path, url: &str, name: &str) {
    if url.is_empty() {
        crate::cli::output::warning_prefix();
        println!(
            "no native remote configured; set one with 'vn remote add o <url>' and push with 'vn psh o'"
        );
        return;
    }
    core::repo_config_set(root, &format!("remote.{name}.url"), url);
    core::repo_config_set(root, "remote.default", name);
}

fn working_tree_empty(root: &Path) -> bool {
    core::list_directory(root)
        .iter()
        .all(|name| name.as_slice() == b".veins")
}

fn derive_change_id(oid: Oid) -> [u8; 16] {
    let mut input = b"veins/change".to_vec();
    input.extend_from_slice(&oid.0);
    let hash = blake3::hash(&input);
    let mut out = [0u8; 16];
    out.copy_from_slice(&hash.as_bytes()[..16]);
    out
}

fn peel_to_commit(repo: &Repo, start: Oid) -> Option<Oid> {
    let mut current = start;
    for _ in 0..4096 {
        let object = repo.read_object(current, false)?;
        if object.kind == ObjectKind::Commit as u8 {
            return Some(current);
        }
        if object.kind != ObjectKind::Tag as u8 {
            return None;
        }
        let tag = object::parse_tag(&object.body)?;
        current = tag.target;
    }
    None
}

fn set_bookmark(view: &mut view::View, name: &str, target: Id) {
    if let Some(index) = ops::find_bookmark(view, name.as_bytes()) {
        view.bookmarks[index].targets.adds = vec![Some(target)];
        view.bookmarks[index].targets.removes.clear();
        return;
    }
    view.bookmarks.push(Bookmark {
        name: name.as_bytes().to_vec(),
        targets: crate::object::view::TargetSet {
            adds: vec![Some(target)],
            removes: Vec::new(),
        },
    });
}

fn set_tag(view: &mut view::View, name: &str, target: Id) {
    if let Some(existing) = view.tags.iter_mut().find(|tag| tag.name == name.as_bytes()) {
        existing.target = target;
        return;
    }
    view.tags.push(TagRef {
        name: name.as_bytes().to_vec(),
        target,
    });
}

fn set_remote_ref(view: &mut view::View, remote: &str, name: &str, target: Id) {
    if let Some(existing) = view.remote_refs.iter_mut().find(|reference| {
        reference.remote == remote.as_bytes() && reference.name == name.as_bytes()
    }) {
        existing.target = target;
        return;
    }
    view.remote_refs.push(crate::object::view::RemoteRef {
        remote: remote.as_bytes().to_vec(),
        name: name.as_bytes().to_vec(),
        target,
    });
}

fn split_remote(name: &str) -> (String, String) {
    match name.split_once('/') {
        Some((remote, branch)) => (remote.to_string(), branch.to_string()),
        None => (name.to_string(), "main".to_string()),
    }
}

pub fn import(root: &Path) -> i32 {
    match import_inner(root) {
        Ok(()) => 0,
        Err(error) => {
            crate::cli::output::error_prefix();
            println!("git import failed: {error}");
            1
        }
    }
}

struct CommitRecord {
    oid: Oid,
    body: Vec<u8>,
    parsed: ParsedCommit,
}

fn import_tree(
    txn: &mut Txn,
    repo: &Repo,
    trees: &mut IdMap,
    blobs: &mut IdMap,
    oid: Oid,
    raw_saves: &mut Vec<(Id, Vec<u8>)>,
    new_trees: &mut usize,
    new_blobs: &mut usize,
    depth: usize,
) -> Result<()> {
    if depth > object::MAX_TREE_DEPTH {
        return Err(Error::new("git tree nesting too deep"));
    }
    if trees.get(oid).is_some() {
        return Ok(());
    }
    let object = repo
        .read_object(oid, false)
        .ok_or_else(|| Error::new("missing git tree object"))?;
    if object.kind != ObjectKind::Tree as u8 {
        return Err(Error::new("git object is not a tree"));
    }
    let parsed = object::parse_tree(&object.body).ok_or_else(|| Error::new("corrupt git tree"))?;
    let mut raw_entries = parsed.entries;
    raw_entries.sort_by(|left, right| left.name.cmp(&right.name));
    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        let kind = object::mode_kind(raw.mode.as_bytes());
        let target = if kind == tree::KIND_SUBTREE {
            import_tree(
                txn,
                repo,
                trees,
                blobs,
                raw.oid,
                raw_saves,
                new_trees,
                new_blobs,
                depth + 1,
            )?;
            trees
                .get(raw.oid)
                .ok_or_else(|| Error::new("git subtree import failed"))?
        } else if kind == tree::KIND_SUBMODULE {
            let mut id = [0u8; 32];
            id[..20].copy_from_slice(&raw.oid.0);
            Id(id)
        } else if let Some(existing) = blobs.get(raw.oid) {
            existing
        } else {
            let lazy = lazy_blob_id(raw.oid);
            blobs.put(raw.oid, lazy);
            *new_blobs += 1;
            lazy
        };
        entries.push(TreeEntry {
            name: raw.name,
            kind,
            target,
        });
    }
    let body = tree::encode(&entries)?;
    let id = txn.add_object(TYPE_TREE, body);
    trees.put(oid, id);
    *new_trees += 1;
    if !parsed.canonical {
        raw_saves.push((id, object.body));
    }
    Ok(())
}

fn import_inner(root: &Path) -> Result<()> {
    let checkout_after = working_tree_empty(root);
    let view_from_store = !ops::read_heads(root)?.is_empty();
    let mirror = mirror_dir(root);
    let repo = Repo::open(&mirror).map_err(|_| Error::new("cannot open git mirror"))?;
    let mut commits_map = load_map(root, "commits")?;
    let mut trees_map = load_map(root, "trees")?;
    let mut blobs_map = load_map(root, "blobs")?;
    let refset = object::read_refs(&mirror);

    let mut store = Store::open(root)?;
    let mut txn = Txn::begin(root, &mut store)?;
    let before = txn.view().clone();
    let mut raw_saves: Vec<(Id, Vec<u8>)> = Vec::new();
    let mut new_commits = 0usize;
    let mut new_trees = 0usize;
    let mut new_blobs = 0usize;

    let mut branches = Vec::new();
    let mut tags = Vec::new();
    let mut remotes = Vec::new();
    let mut tips = Vec::new();
    for reference in &refset.branches {
        if let Some(peeled) = peel_to_commit(&repo, reference.oid) {
            branches.push((reference.name.clone(), peeled));
            tips.push(peeled);
        }
    }
    for reference in &refset.tags {
        if let Some(peeled) = peel_to_commit(&repo, reference.oid) {
            tags.push((reference.name.clone(), peeled));
            tips.push(peeled);
        }
    }
    for reference in &refset.remotes {
        if let Some(peeled) = peel_to_commit(&repo, reference.oid) {
            remotes.push((reference.name.clone(), peeled));
            tips.push(peeled);
        }
    }
    let head_commit = refset.head.and_then(|oid| peel_to_commit(&repo, oid));
    if let Some(head) = head_commit {
        tips.push(head);
    }
    let mut current_branch: Option<String> = None;
    if let Some(head) = head_commit {
        let mut matched = None;
        for (name, oid) in &branches {
            if *oid != head {
                continue;
            }
            if name == "main" || name == "master" {
                matched = Some(name.clone());
            } else if matched.is_none() {
                matched = Some(name.clone());
            }
        }
        current_branch = matched;
    }
    if current_branch.is_none() {
        current_branch = branches
            .iter()
            .find(|(name, _)| name == "main" || name == "master")
            .map(|(name, _)| name.clone());
    }
    if current_branch.is_none() {
        current_branch = branches.first().map(|(name, _)| name.clone());
    }

    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<Oid> = tips.into_iter().rev().collect();
    let progress = core::Progress::new("reading git history", 0);
    while let Some(oid) = stack.pop() {
        if commits_map.get(oid).is_some() || !seen.insert(oid) {
            continue;
        }
        let Some(object) = repo.read_object(oid, false) else {
            continue;
        };
        if object.kind != ObjectKind::Commit as u8 {
            continue;
        }
        let Some(parsed) = object::parse_commit(&object.body) else {
            continue;
        };
        for parent in &parsed.parents {
            stack.push(*parent);
        }
        records.push(CommitRecord {
            oid,
            body: object.body,
            parsed,
        });
        progress.update(seen.len(), false);
    }
    progress.finish();

    let mut index = HashMap::new();
    for (position, record) in records.iter().enumerate() {
        index.insert(record.oid, position);
    }
    let mut indegree = vec![0usize; records.len()];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); records.len()];
    let mut topo_failed = false;
    for (position, record) in records.iter().enumerate() {
        for parent in &record.parsed.parents {
            if commits_map.get(*parent).is_some() {
                continue;
            }
            let Some(&parent_position) = index.get(parent) else {
                topo_failed = true;
                continue;
            };
            indegree[position] += 1;
            children[parent_position].push(position);
        }
    }
    let mut queue: Vec<usize> = (0..records.len())
        .filter(|position| indegree[*position] == 0)
        .collect();
    let mut order = Vec::with_capacity(records.len());
    let mut head = 0usize;
    while head < queue.len() {
        let current = queue[head];
        head += 1;
        order.push(current);
        for &child in &children[current] {
            if indegree[child] > 0 {
                indegree[child] -= 1;
                if indegree[child] == 0 {
                    queue.push(child);
                }
            }
        }
    }
    if topo_failed || order.len() != records.len() {
        return Err(Error::new("git commit graph is incomplete or cyclic"));
    }

    let progress = core::Progress::new("importing trees", order.len());
    for &position in &order {
        import_tree(
            &mut txn,
            &repo,
            &mut trees_map,
            &mut blobs_map,
            records[position].parsed.tree,
            &mut raw_saves,
            &mut new_trees,
            &mut new_blobs,
            0,
        )?;
        progress.advance(1);
    }
    progress.finish();

    let progress = core::Progress::new("importing commits", order.len());
    for &position in &order {
        let record = &records[position];
        let Some(root_tree) = trees_map.get(record.parsed.tree) else {
            return Err(Error::new("referenced git tree is missing"));
        };
        let mut parents = Vec::with_capacity(record.parsed.parents.len());
        for parent in &record.parsed.parents {
            let Some(mapped) = commits_map.get(*parent) else {
                return Err(Error::new("referenced git commit is missing"));
            };
            parents.push(mapped);
        }
        let commit = Commit {
            version: 1,
            parents,
            root_tree,
            change_id: record
                .parsed
                .change_id
                .unwrap_or_else(|| derive_change_id(record.oid)),
            author: record.parsed.author.clone(),
            committer: record.parsed.committer.clone(),
            message: record.parsed.message.clone(),
            renames_state: commit::RENAMES_UNKNOWN,
            renames: Vec::new(),
            extra: record.parsed.extras.clone(),
        };
        let id = txn.add_object(TYPE_COMMIT, commit::encode(&commit));
        commits_map.put(record.oid, id);
        new_commits += 1;
        let canonical = object::serialize_commit(&record.parsed);
        if !record.parsed.canonical || canonical != record.body {
            raw_saves.push((id, record.body.clone()));
        }
        progress.advance(1);
    }
    progress.finish();

    for (name, oid) in &branches {
        if let Some(id) = commits_map.get(*oid) {
            set_bookmark(txn.view_mut(), name, id);
        }
    }
    for (name, oid) in &tags {
        if let Some(id) = commits_map.get(*oid) {
            set_tag(txn.view_mut(), name, id);
        }
    }
    for (name, oid) in &remotes {
        if let Some(id) = commits_map.get(*oid) {
            let (remote, branch) = split_remote(name);
            set_remote_ref(txn.view_mut(), &remote, &branch, id);
            if ops::find_bookmark(txn.view(), branch.as_bytes()).is_none() {
                set_bookmark(txn.view_mut(), &branch, id);
            }
        }
    }

    txn.view_mut().heads.clear();
    for (_, oid) in &branches {
        if let Some(id) = commits_map.get(*oid) {
            ops::add_unique_head(txn.view_mut(), id);
        }
    }
    for (_, oid) in &remotes {
        if let Some(id) = commits_map.get(*oid) {
            ops::add_unique_head(txn.view_mut(), id);
        }
    }
    if txn.view().heads.is_empty() {
        for (_, oid) in &tags {
            if let Some(id) = commits_map.get(*oid) {
                ops::add_unique_head(txn.view_mut(), id);
            }
        }
    }
    let head_id = head_commit.and_then(|oid| commits_map.get(oid));
    if txn.view().heads.is_empty()
        && let Some(head) = head_id
    {
        ops::add_unique_head(txn.view_mut(), head);
    }
    txn.view_mut().heads.sort();

    if checkout_after || !view_from_store {
        if let Some(head) = head_id {
            ops::set_workspace(txn.view_mut(), head);
        } else if let Some(first) = txn.view().heads.first().copied() {
            ops::set_workspace(txn.view_mut(), first);
        }
    }

    let unchanged = view::encode_view(&before) == view::encode_view(txn.view());
    let has_new_objects = new_commits > 0 || new_trees > 0 || new_blobs > 0;
    if unchanged && !has_new_objects {
        if let Some(branch) = &current_branch {
            core::set_current_bookmark(root, branch);
        } else {
            core::clear_current_bookmark(root);
        }
        crate::cli::output::info_prefix();
        println!("already up to date");
        return Ok(());
    }

    txn.finish("git import")?;
    if let Some(branch) = &current_branch {
        core::set_current_bookmark(root, branch);
    } else {
        core::clear_current_bookmark(root);
    }
    for (id, body) in raw_saves {
        save_raw(root, id, &body);
    }
    save_map(root, "commits", &commits_map)?;
    save_map(root, "trees", &trees_map)?;
    save_map(root, "blobs", &blobs_map)?;
    crate::cli::output::info_prefix();
    println!("imported {new_commits} commits, {new_trees} trees, {new_blobs} blobs");

    if checkout_after && let Some(head) = head_id {
        let mut checkout_store = Store::open(root)?;
        let mut checkout_txn = Txn::begin(root, &mut checkout_store)?;
        let child = create_working_copy(&mut checkout_txn, &mut checkout_store, head)?;
        ops::set_workspace(checkout_txn.view_mut(), child);
        ops::rebuild_heads(checkout_txn.view_mut());
        checkout_txn.finish("checkout")?;
        checkout_store.refresh()?;
        let tree = head_tree(&mut checkout_store, head)?;
        let progress = core::Progress::new("checking out files", 0);
        checkout::materialize_with_progress(
            root,
            &mut checkout_store,
            None,
            tree,
            Some(&progress),
        )?;
    }
    Ok(())
}

fn head_tree(store: &mut Store, commit: Id) -> Result<Id> {
    graph::load_commit(store, commit)?
        .map(|commit| commit.root_tree)
        .ok_or_else(|| Error::new("cannot read imported head commit"))
}

fn create_working_copy(txn: &mut Txn, store: &mut Store, parent: Id) -> Result<Id> {
    let loaded = graph::load_commit(store, parent)?
        .ok_or_else(|| Error::new("cannot read parent commit"))?;
    let signature = identity::signature(store.root());
    let commit = Commit {
        version: 1,
        parents: vec![parent],
        root_tree: loaded.root_tree,
        change_id: identity::random_change_id(),
        author: signature.clone(),
        committer: signature,
        message: Vec::new(),
        renames_state: commit::RENAMES_RECORDED,
        renames: Vec::new(),
        extra: Vec::new(),
    };
    Ok(txn.add_object(TYPE_COMMIT, commit::encode(&commit)))
}

fn load_native(root: &Path) -> HashSet<Id> {
    let mut out = HashSet::new();
    let Ok(data) = std::fs::read(layout::git_map_dir(root).join("native")) else {
        return out;
    };
    for line in data.split(|byte| *byte == b'\n') {
        if line.len() >= 64
            && let Ok(text) = std::str::from_utf8(&line[..64])
            && let Ok(id) = Id::from_hex(text)
        {
            out.insert(id);
        }
    }
    out
}

fn exportable_target(store: &mut Store, start: Id) -> Result<Option<Id>> {
    let mut current = start;
    for _ in 0..100000 {
        let Some(loaded) = graph::load_commit(store, current)? else {
            return Ok(None);
        };
        if !graph::tree_conflicted(store, loaded.root_tree)? {
            return Ok(Some(current));
        }
        let Some(parent) = loaded.parents.first().copied() else {
            return Ok(None);
        };
        current = parent;
    }
    Ok(None)
}

fn ordered_commits(store: &mut Store, roots: &[Id]) -> Result<Vec<Id>> {
    let collected = graph::collect_commits(store, roots)?;
    let mut nodes = Vec::new();
    for id in collected {
        if let Some(commit) = graph::load_commit(store, id)? {
            nodes.push(graph::LogNode {
                id,
                seconds: commit.committer.seconds,
                parents: commit.parents,
            });
        }
    }
    let order = graph::order_log_nodes(&nodes);
    let mut output = Vec::with_capacity(order.len());
    for index in order.into_iter().rev() {
        output.push(nodes[index].id);
    }
    Ok(output)
}

fn export_tree(
    root: &Path,
    store: &mut Store,
    trees: &mut IdMap,
    blobs: &mut IdMap,
    id: Id,
    out: &mut Oid,
    depth: usize,
    error: &mut Option<String>,
) -> bool {
    if depth > object::MAX_TREE_DEPTH {
        *error = Some(format!("tree nesting too deep at {}", id.short()));
        return false;
    }
    if let Some(existing) = trees.reverse(id) {
        *out = existing;
        return true;
    }
    let mirror = mirror_dir(root);
    if let Some(raw) = load_raw(root, id) {
        if let Some(oid) = object::object_hash(ObjectKind::Tree as u8, &raw) {
            if write_loose(&mirror, ObjectKind::Tree as u8, oid, &raw) {
                trees.put(oid, id);
                *out = oid;
                return true;
            }
        }
        *error = Some(format!("cannot write raw git tree for {}", id.short()));
        return false;
    }
    let Some(body) = store.body(id, TYPE_TREE).ok().flatten() else {
        *error = Some(format!("cannot read tree {}", id.short()));
        return false;
    };
    let Ok(tree) = tree::decode(&body) else {
        *error = Some(format!("cannot decode tree {}", id.short()));
        return false;
    };
    struct GitEntry {
        mode: &'static str,
        name: Vec<u8>,
        oid: Oid,
        dir: bool,
    }
    let mut entries = Vec::with_capacity(tree.entries.len());
    for entry in &tree.entries {
        let mut git_entry = GitEntry {
            mode: object::mode_for_kind(entry.kind),
            name: entry.name.clone(),
            oid: Oid([0; 20]),
            dir: entry.kind == tree::KIND_SUBTREE,
        };
        if entry.kind == tree::KIND_SUBTREE {
            if !export_tree(
                root,
                store,
                trees,
                blobs,
                entry.target,
                &mut git_entry.oid,
                depth + 1,
                error,
            ) {
                return false;
            }
        } else if entry.kind == tree::KIND_SUBMODULE {
            git_entry.oid.0.copy_from_slice(&entry.target.0[..20]);
        } else if entry.kind == tree::KIND_CONFLICT {
            *error = Some(format!(
                "tree {} has an unresolved conflict at {}",
                id.short(),
                String::from_utf8_lossy(&entry.name)
            ));
            return false;
        } else {
            if let Some(lazy) = lazy_blob_oid(entry.target) {
                git_entry.oid = lazy;
                blobs.put(lazy, entry.target);
            } else if let Some(existing) = blobs.reverse(entry.target) {
                git_entry.oid = existing;
            } else {
                let Some(data) = graph::read_blob(store, entry.target).ok().flatten() else {
                    *error = Some(format!(
                        "cannot read blob {} for {}",
                        entry.target.to_hex(),
                        String::from_utf8_lossy(&entry.name)
                    ));
                    return false;
                };
                let Some(oid) = object::object_hash(ObjectKind::Blob as u8, &data) else {
                    *error = Some(format!(
                        "cannot hash blob for {}",
                        String::from_utf8_lossy(&entry.name)
                    ));
                    return false;
                };
                if !write_loose(&mirror, ObjectKind::Blob as u8, oid, &data) {
                    *error = Some(format!(
                        "cannot write git blob for {}",
                        String::from_utf8_lossy(&entry.name)
                    ));
                    return false;
                }
                blobs.put(oid, entry.target);
                git_entry.oid = oid;
            }
        }
        entries.push(git_entry);
    }
    entries.sort_by(|left, right| {
        let mut left_name = left.name.clone();
        let mut right_name = right.name.clone();
        if left.dir {
            left_name.push(b'/');
        }
        if right.dir {
            right_name.push(b'/');
        }
        left_name.cmp(&right_name)
    });
    let mut git_body = Vec::new();
    for entry in entries {
        git_body.extend_from_slice(entry.mode.as_bytes());
        git_body.push(b' ');
        git_body.extend_from_slice(&entry.name);
        git_body.push(0);
        git_body.extend_from_slice(&entry.oid.0);
    }
    let Some(oid) = object::object_hash(ObjectKind::Tree as u8, &git_body) else {
        *error = Some(format!("cannot hash git tree for {}", id.short()));
        return false;
    };
    if !write_loose(&mirror, ObjectKind::Tree as u8, oid, &git_body) {
        *error = Some(format!("cannot write git tree for {}", id.short()));
        return false;
    }
    trees.put(oid, id);
    *out = oid;
    true
}

fn export_commit(
    root: &Path,
    store: &mut Store,
    commits: &mut IdMap,
    trees: &mut IdMap,
    blobs: &mut IdMap,
    native: &HashSet<Id>,
    id: Id,
    out: &mut Oid,
    error: &mut Option<String>,
) -> bool {
    if let Some(existing) = commits.reverse(id) {
        *out = existing;
        return true;
    }
    let Some(loaded) = graph::load_commit(store, id).ok().flatten() else {
        *error = Some(format!("cannot load commit {}", id.short()));
        return false;
    };
    let mut tree_oid = Oid([0; 20]);
    if !export_tree(
        root,
        store,
        trees,
        blobs,
        loaded.root_tree,
        &mut tree_oid,
        0,
        error,
    ) {
        let prefix = format!("commit {}: ", id.short());
        if let Some(reason) = error.as_mut() {
            *reason = prefix + reason;
        }
        return false;
    }
    let mut parents = Vec::new();
    for parent in &loaded.parents {
        let Some(oid) = commits.reverse(*parent) else {
            *error = Some(format!(
                "parent {} of commit {} was not exported",
                parent.short(),
                id.short()
            ));
            return false;
        };
        parents.push(oid);
    }
    let mirror = mirror_dir(root);
    let mut body = None;
    if let Some(raw) = load_raw(root, id)
        && let Some(parsed) = object::parse_commit(&raw)
    {
        let mut matches = parsed.tree == tree_oid && parsed.parents.len() == parents.len();
        for index in 0..parents.len() {
            if matches {
                matches = parsed.parents[index] == parents[index];
            }
        }
        if matches {
            body = Some(raw);
        }
    }
    let body = body.unwrap_or_else(|| {
        let mut parsed = ParsedCommit {
            tree: tree_oid,
            parents: parents.clone(),
            author: loaded.author.clone(),
            committer: loaded.committer.clone(),
            message: loaded.message.clone(),
            extras: loaded.extra.clone(),
            change_id: None,
            canonical: true,
        };
        if native.contains(&id) {
            let mut value = String::with_capacity(32);
            for byte in loaded.change_id {
                value.push_str(&format!("{byte:02x}"));
            }
            parsed
                .extras
                .push((b"veins-change-id".to_vec(), value.into_bytes()));
        }
        object::serialize_commit(&parsed)
    });
    let Some(oid) = object::object_hash(ObjectKind::Commit as u8, &body) else {
        *error = Some(format!("cannot hash git commit for {}", id.short()));
        return false;
    };
    if !write_loose(&mirror, ObjectKind::Commit as u8, oid, &body) {
        *error = Some(format!("cannot write git commit for {}", id.short()));
        return false;
    }
    commits.put(oid, id);
    *out = oid;
    true
}

pub fn export(root: &Path) -> i32 {
    match export_inner(root) {
        Ok(()) => 0,
        Err(error) => {
            crate::cli::output::error_prefix();
            println!("git export failed: {error}");
            1
        }
    }
}

fn export_inner(root: &Path) -> Result<()> {
    if !object::ensure_mirror(root) {
        return Err(Error::new("cannot create git mirror"));
    }
    let mut commits = load_map(root, "commits")?;
    let mut trees = load_map(root, "trees")?;
    let mut blobs = load_map(root, "blobs")?;
    let native = load_native(root);
    let mut store = Store::open(root)?;
    let view =
        ops::current_view(root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let mut roots = Vec::new();
    let mut bookmarks = Vec::new();
    let mut tags = Vec::new();
    let mut skipped = 0usize;
    for bookmark in &view.bookmarks {
        let Some(target) = bookmark.targets.adds.first().copied().flatten() else {
            continue;
        };
        let Some(resolved) = exportable_target(&mut store, target)? else {
            skipped += 1;
            continue;
        };
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
        bookmarks.push((bookmark.name.clone(), resolved));
    }
    for tag in &view.tags {
        let Some(resolved) = exportable_target(&mut store, tag.target)? else {
            skipped += 1;
            continue;
        };
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
        tags.push((tag.name.clone(), resolved));
    }
    let ordered = ordered_commits(&mut store, &roots)?;
    if store.has_promisor() {
        store.preload()?;
        let mut seen_blobs = HashSet::new();
        let mut chunks = Vec::new();
        for id in &ordered {
            let Some(commit) = graph::load_commit(&mut store, *id)? else {
                continue;
            };
            for entry in tree::flatten(&mut store, commit.root_tree)? {
                if matches!(
                    entry.kind,
                    tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK
                ) {
                    checkout::collect_blob_chunks(
                        &store,
                        entry.target,
                        &mut seen_blobs,
                        &mut chunks,
                    )?;
                }
            }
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
        }
    }
    let mut exported = 0usize;
    for id in &ordered {
        if commits.reverse(*id).is_some() {
            continue;
        }
        let mut oid = Oid([0; 20]);
        let mut reason = None;
        if !export_commit(
            root,
            &mut store,
            &mut commits,
            &mut trees,
            &mut blobs,
            &native,
            *id,
            &mut oid,
            &mut reason,
        ) {
            let mut detail = format!("commit {}", id.short());
            if let Some(commit) = graph::load_commit(&mut store, *id)? {
                let mut message = String::from_utf8_lossy(&commit.message).into_owned();
                if let Some(newline) = message.find('\n') {
                    message.truncate(newline);
                }
                if !message.is_empty() {
                    detail.push_str(&format!(" ({message})"));
                }
            }
            if let Some(reason) = reason {
                detail.push_str(": ");
                detail.push_str(&reason);
            }
            return Err(Error::new(detail));
        }
        exported += 1;
    }
    let mirror = mirror_dir(root);
    for (name, id) in &bookmarks {
        if let Some(oid) = commits.reverse(*id) {
            write_ref(
                &mirror,
                &format!("refs/heads/{}", String::from_utf8_lossy(name)),
                oid,
            );
        }
    }
    for (name, id) in &tags {
        if let Some(oid) = commits.reverse(*id) {
            write_ref(
                &mirror,
                &format!("refs/tags/{}", String::from_utf8_lossy(name)),
                oid,
            );
        }
    }
    save_map(root, "commits", &commits)?;
    save_map(root, "trees", &trees)?;
    save_map(root, "blobs", &blobs)?;
    if skipped > 0 {
        crate::cli::output::warning_prefix();
        println!("skipped {skipped} conflicted ref(s)");
    }
    crate::cli::output::info_prefix();
    println!("exported {exported} commits");
    Ok(())
}

pub fn read_lazy_blob(root: &Path, id: Id) -> Option<Vec<u8>> {
    let oid = lazy_blob_oid(id)?;
    let repo = object::repo_for_lazy(root)?;
    let object = repo.read_object(oid, false)?;
    if object.kind == ObjectKind::Blob as u8 {
        Some(object.body)
    } else {
        None
    }
}

pub fn materialize(root: &Path) -> i32 {
    match materialize_inner(root) {
        Ok(()) => 0,
        Err(error) => {
            crate::cli::output::error_prefix();
            println!("git materialize failed: {error}");
            1
        }
    }
}

fn materialize_inner(root: &Path) -> Result<()> {
    let mut commits_map = load_map(root, "commits")?;
    let mut trees_map = load_map(root, "trees")?;
    let mut blobs_map = load_map(root, "blobs")?;
    let mut store = Store::open(root)?;
    let view =
        ops::current_view(root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let roots = graph::view_roots(&view);
    let ordered = ordered_commits(&mut store, &roots)?;
    let mut txn = Txn::begin(root, &mut store)?;
    let mut ctx = MaterializeContext {
        root,
        store: &mut store,
        txn: &mut txn,
        commits: HashMap::new(),
        trees: HashMap::new(),
        blobs: HashMap::new(),
        conflicts: HashMap::new(),
        raw_saves: Vec::new(),
        new_commits: 0,
        new_trees: 0,
        new_blobs: 0,
        changed: false,
    };
    let progress = core::Progress::new("materializing commits", ordered.len());
    for old_id in &ordered {
        let Some(loaded) = graph::load_commit(ctx.store, *old_id)? else {
            return Err(Error::new("missing or corrupt object"));
        };
        let mapped_root = materialize_tree(&mut ctx, loaded.root_tree, 0)?
            .ok_or_else(|| Error::new("missing or corrupt object"))?;
        let mut changed = mapped_root != loaded.root_tree;
        let mut parents = Vec::with_capacity(loaded.parents.len());
        for parent in &loaded.parents {
            let Some(mapped) = ctx.commits.get(parent).copied() else {
                return Err(Error::new("missing or corrupt object"));
            };
            parents.push(mapped);
            changed |= mapped != *parent;
        }
        if !changed {
            ctx.commits.insert(*old_id, *old_id);
            progress.advance(1);
            continue;
        }
        let mut commit = loaded.clone();
        commit.root_tree = mapped_root;
        commit.parents = parents;
        let new_id = ctx.txn.add_object(TYPE_COMMIT, commit::encode(&commit));
        ctx.commits.insert(*old_id, new_id);
        ctx.new_commits += 1;
        ctx.changed = true;
        if let Some(raw) = load_raw(root, *old_id) {
            ctx.raw_saves.push((new_id, raw));
        }
        progress.advance(1);
    }
    if ctx.commits.len() != ordered.len() {
        return Err(Error::new("missing or corrupt object"));
    }
    if !ctx.changed {
        crate::cli::output::info_prefix();
        println!("already materialized");
        return Ok(());
    }
    let raw_saves = std::mem::take(&mut ctx.raw_saves);
    let new_commits = ctx.new_commits;
    let new_trees = ctx.new_trees;
    let new_blobs = ctx.new_blobs;
    let commits = std::mem::take(&mut ctx.commits);
    let trees = std::mem::take(&mut ctx.trees);
    let blobs = std::mem::take(&mut ctx.blobs);
    drop(ctx);
    let remap = |id: Id| commits.get(&id).copied().unwrap_or(id);
    let updated = txn.view_mut();
    for head in &mut updated.heads {
        *head = remap(*head);
    }
    for bookmark in &mut updated.bookmarks {
        for target in bookmark.targets.adds.iter_mut().flatten() {
            *target = remap(*target);
        }
        for target in bookmark.targets.removes.iter_mut().flatten() {
            *target = remap(*target);
        }
    }
    for tag in &mut updated.tags {
        tag.target = remap(tag.target);
    }
    for reference in &mut updated.remote_refs {
        reference.target = remap(reference.target);
    }
    for workspace in &mut updated.working_copies {
        workspace.target = remap(workspace.target);
    }
    updated.heads.sort();
    txn.finish("git materialize")?;
    for (id, body) in raw_saves {
        save_raw(root, id, &body);
    }
    for (old, new) in &commits {
        if old != new
            && let Some(oid) = commits_map.reverse(*old)
        {
            commits_map.put(oid, *new);
        }
    }
    for (old, new) in &trees {
        if old != new
            && let Some(oid) = trees_map.reverse(*old)
        {
            trees_map.put(oid, *new);
        }
    }
    for (old, new) in &blobs {
        if old != new
            && let Some(oid) = lazy_blob_oid(*old)
        {
            blobs_map.put(oid, *new);
        }
    }
    save_map(root, "commits", &commits_map)?;
    save_map(root, "trees", &trees_map)?;
    save_map(root, "blobs", &blobs_map)?;
    checkout::clear_stat_cache(root);
    crate::cli::output::info_prefix();
    println!("materialized {new_commits} commits, {new_trees} trees, {new_blobs} blobs");
    let _ = progress;
    Ok(())
}

struct MaterializeContext<'a> {
    root: &'a Path,
    store: &'a mut Store,
    txn: &'a mut Txn,
    commits: HashMap<Id, Id>,
    trees: HashMap<Id, Id>,
    blobs: HashMap<Id, Id>,
    conflicts: HashMap<Id, Id>,
    raw_saves: Vec<(Id, Vec<u8>)>,
    new_commits: usize,
    new_trees: usize,
    new_blobs: usize,
    changed: bool,
}

fn materialize_blob(ctx: &mut MaterializeContext<'_>, old_id: Id) -> Result<Option<Id>> {
    if let Some(existing) = ctx.blobs.get(&old_id) {
        return Ok(Some(*existing));
    }
    let Some(_oid) = lazy_blob_oid(old_id) else {
        ctx.blobs.insert(old_id, old_id);
        return Ok(Some(old_id));
    };
    let Some(data) = read_lazy_blob(ctx.root, old_id) else {
        return Ok(None);
    };
    let build = blob::build(&data);
    if build.root == Id([0; 32]) {
        return Ok(None);
    }
    for object in build.objects {
        let id = if object.id == Id([0; 32]) {
            crate::object::id::object_id(object.kind, &object.body)
        } else {
            object.id
        };
        ctx.txn.add_known(object.kind, id, object.body);
    }
    ctx.blobs.insert(old_id, build.root);
    ctx.new_blobs += 1;
    ctx.changed = true;
    Ok(Some(build.root))
}

fn materialize_tree(
    ctx: &mut MaterializeContext<'_>,
    old_id: Id,
    depth: usize,
) -> Result<Option<Id>> {
    if depth > object::MAX_TREE_DEPTH {
        return Ok(None);
    }
    if let Some(existing) = ctx.trees.get(&old_id) {
        return Ok(Some(*existing));
    }
    let Some(body) = ctx.store.body(old_id, TYPE_TREE)? else {
        return Ok(None);
    };
    let Ok(tree) = tree::decode(&body) else {
        return Ok(None);
    };
    let mut changed = false;
    let mut entries = tree.entries;
    for entry in &mut entries {
        let mapped = match entry.kind {
            tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK => {
                if lazy_blob_oid(entry.target).is_none() {
                    continue;
                }
                materialize_blob(ctx, entry.target)?
            }
            tree::KIND_SUBTREE => materialize_tree(ctx, entry.target, depth + 1)?,
            tree::KIND_CONFLICT => materialize_conflict(ctx, entry.target, depth + 1)?,
            tree::KIND_SUBMODULE => continue,
            _ => return Ok(None),
        };
        let Some(mapped) = mapped else {
            return Ok(None);
        };
        if mapped != entry.target {
            entry.target = mapped;
            changed = true;
        }
    }
    if !changed {
        ctx.trees.insert(old_id, old_id);
        return Ok(Some(old_id));
    }
    let new_id = ctx.txn.add_object(TYPE_TREE, tree::encode(&entries)?);
    ctx.trees.insert(old_id, new_id);
    ctx.new_trees += 1;
    ctx.changed = true;
    if let Some(raw) = load_raw(ctx.root, old_id) {
        ctx.raw_saves.push((new_id, raw));
    }
    Ok(Some(new_id))
}

fn materialize_conflict(
    ctx: &mut MaterializeContext<'_>,
    old_id: Id,
    depth: usize,
) -> Result<Option<Id>> {
    if depth > object::MAX_TREE_DEPTH {
        return Ok(None);
    }
    if let Some(existing) = ctx.conflicts.get(&old_id) {
        return Ok(Some(*existing));
    }
    let Some(body) = ctx.store.body(old_id, TYPE_CONFLICT)? else {
        return Ok(None);
    };
    let Ok(mut conflict) = crate::object::conflict::decode(&body) else {
        return Ok(None);
    };
    let mut changed = false;
    let rewire = |value: &mut crate::object::conflict::ConflictValue,
                  ctx: &mut MaterializeContext<'_>|
     -> Result<Option<bool>> {
        let Some(target) = value.target else {
            return Ok(Some(false));
        };
        let mapped = match value.kind {
            tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK => {
                if lazy_blob_oid(target).is_none() {
                    return Ok(Some(false));
                }
                materialize_blob(ctx, target)?
            }
            tree::KIND_SUBTREE => materialize_tree(ctx, target, depth + 1)?,
            tree::KIND_CONFLICT => materialize_conflict(ctx, target, depth + 1)?,
            _ => return Ok(Some(false)),
        };
        let Some(mapped) = mapped else {
            return Ok(None);
        };
        if mapped != target {
            value.target = Some(mapped);
            return Ok(Some(true));
        }
        Ok(Some(false))
    };
    for value in &mut conflict.adds {
        match rewire(value, ctx)? {
            Some(item_changed) => changed |= item_changed,
            None => return Ok(None),
        }
    }
    for value in &mut conflict.removes {
        match rewire(value, ctx)? {
            Some(item_changed) => changed |= item_changed,
            None => return Ok(None),
        }
    }
    if !changed {
        ctx.conflicts.insert(old_id, old_id);
        return Ok(Some(old_id));
    }
    let new_id = ctx
        .txn
        .add_object(TYPE_CONFLICT, crate::object::conflict::encode(&conflict));
    ctx.conflicts.insert(old_id, new_id);
    ctx.changed = true;
    Ok(Some(new_id))
}

fn configure_mirror(root: &Path, remote: &str, url: &str) -> Result<()> {
    let mirror = mirror_dir(root);
    let mut remotes = git_dir_command(&["remote"], &mirror, None)?;
    let names = String::from_utf8_lossy(&remotes)
        .lines()
        .map(str::trim)
        .map(str::to_string)
        .collect::<Vec<_>>();
    if names.iter().any(|name| name == remote) {
        git_dir_command(&["remote", "set-url", remote, url], &mirror, None)?;
    } else {
        git_dir_command(&["remote", "add", remote, url], &mirror, None)?;
    }
    remotes.clear();
    Ok(())
}

fn git_remote_url(root: &Path, remote: &str) -> Option<String> {
    core::repo_config_value(root, &format!("git.remote.{remote}.url"))
}

pub fn fetch(root: &Path, remote: &str) -> i32 {
    let remote_name = if remote.is_empty() { "origin" } else { remote };
    let Some(url) = git_remote_url(root, remote_name) else {
        crate::cli::output::error_prefix();
        println!("unknown git remote: {remote_name}");
        return 1;
    };
    if !object::ensure_mirror(root) {
        crate::cli::output::error_prefix();
        println!("cannot create git mirror");
        return 1;
    }
    if let Err(error) = configure_mirror(root, remote_name, &url) {
        return report_error(
            &format!("cannot configure git remote {remote_name}"),
            error,
        );
    }
    let mirror = mirror_dir(root);
    if let Err(error) = git_dir_command(&["fetch", "--prune", remote_name], &mirror, None) {
        return report_error(&format!("git fetch from {remote_name} failed"), error);
    }
    import(root)
}

pub fn push(root: &Path, remote: &str, bookmark: &str) -> i32 {
    if export(root) != 0 {
        return 1;
    }
    let remote_name = if remote.is_empty() { "origin" } else { remote };
    let Some(url) = git_remote_url(root, remote_name) else {
        crate::cli::output::error_prefix();
        println!("unknown git remote: {remote_name}");
        return 1;
    };
    if let Err(error) = configure_mirror(root, remote_name, &url) {
        return report_error(
            &format!("cannot configure git remote {remote_name}"),
            error,
        );
    }
    let mirror = mirror_dir(root);
    if let Err(error) = git_dir_command(
        &[
            "push",
            remote_name,
            &format!("refs/heads/{bookmark}:refs/heads/{bookmark}"),
        ],
        &mirror,
        None,
    ) {
        return report_error(&format!("git push to {remote_name} failed"), error);
    }
    0
}

pub struct MirrorOptions {
    pub force: bool,
    pub prune: bool,
    pub strict: bool,
    pub dry_run: bool,
}

pub fn mirror_push(root: &Path, remote: &str, options: &MirrorOptions) -> i32 {
    if export(root) != 0 {
        return 1;
    }
    let Some(url) = git_remote_url(root, remote) else {
        crate::cli::output::error_prefix();
        println!("unknown git remote: {remote}");
        return 1;
    };
    if let Err(error) = configure_mirror(root, remote, &url) {
        return report_error(&format!("cannot configure git remote {remote}"), error);
    }
    let mirror = mirror_dir(root);
    let mut store = match Store::open(root) {
        Ok(store) => store,
        Err(error) => return report_error("cannot open repository store", error),
    };
    let view = match ops::current_view(root, &mut store) {
        Ok(Some(view)) => view,
        Ok(None) => {
            crate::cli::output::error_prefix();
            println!("no operation state");
            return 1;
        }
        Err(error) => return report_error("cannot read operation state", error),
    };
    let mut args: Vec<String> = vec!["push".to_string()];
    if options.dry_run {
        args.push("--dry-run".to_string());
    }
    if options.force {
        args.push("--force".to_string());
    }
    args.push(remote.to_string());
    let mut heads = 0usize;
    let mut tags = 0usize;
    let mut skipped = 0usize;
    let mut present = HashSet::new();
    for bookmark in &view.bookmarks {
        if let Some(target) = bookmark.targets.adds.first().copied().flatten()
            && exportable_target(&mut store, target)
                .ok()
                .flatten()
                .is_some()
        {
            let name = String::from_utf8_lossy(&bookmark.name);
            let reference = format!("refs/heads/{name}");
            present.insert(reference.clone());
            args.push(format!("{reference}:{reference}"));
            heads += 1;
        } else {
            skipped += 1;
        }
    }
    for tag in &view.tags {
        if exportable_target(&mut store, tag.target)
            .ok()
            .flatten()
            .is_some()
        {
            let name = String::from_utf8_lossy(&tag.name);
            let reference = format!("refs/tags/{name}");
            present.insert(reference.clone());
            args.push(format!("{reference}:{reference}"));
            tags += 1;
        } else {
            skipped += 1;
        }
    }
    if skipped > 0 {
        crate::cli::output::warning_prefix();
        println!("skipped {skipped} conflicted ref(s)");
        if options.strict {
            crate::cli::output::error_prefix();
            println!("cannot mirror every ref");
            return 1;
        }
    }
    if heads == 0 && tags == 0 && !options.prune {
        crate::cli::output::info_prefix();
        println!("nothing to mirror");
        return 0;
    }
    if options.prune {
        let output =
            match git_dir_command(&["ls-remote", "--heads", "--tags", remote], &mirror, None) {
                Ok(output) => output,
                Err(_) => {
                    crate::cli::output::error_prefix();
                    println!("cannot list refs on git remote: {remote}");
                    return 1;
                }
            };
        for line in String::from_utf8_lossy(&output).lines() {
            let Some((_, name)) = line.split_once('\t') else {
                continue;
            };
            if (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
                && !present.contains(name)
            {
                args.push(format!(":{name}"));
            }
        }
    }
    let references: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(error) = git_dir_command(&references, &mirror, None) {
        return report_error(&format!("git mirror push to {remote} failed"), error);
    }
    crate::cli::output::info_prefix();
    if options.dry_run {
        print!("would mirror ");
    } else {
        print!("mirrored ");
    }
    println!("{heads} bookmark(s) and {tags} tag(s) to {remote}");
    0
}

pub fn mirror_tag(root: &Path, remote: &str, tag: &str, options: &MirrorOptions) -> i32 {
    if export(root) != 0 {
        return 1;
    }
    let Some(url) = git_remote_url(root, remote) else {
        crate::cli::output::error_prefix();
        println!("unknown git remote: {remote}");
        return 1;
    };
    if let Err(error) = configure_mirror(root, remote, &url) {
        return report_error(&format!("cannot configure git remote {remote}"), error);
    }
    let mirror = mirror_dir(root);
    let mut args = vec!["push".to_string()];
    if options.dry_run {
        args.push("--dry-run".to_string());
    }
    if options.force {
        args.push("--force".to_string());
    }
    args.push(remote.to_string());
    args.push(format!("refs/tags/{tag}:refs/tags/{tag}"));
    let references: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(error) = git_dir_command(&references, &mirror, None) {
        return report_error(&format!("git tag push to {remote} failed"), error);
    }
    crate::cli::output::info_prefix();
    println!(
        "{} tag {tag} to {remote}",
        if options.dry_run {
            "would mirror"
        } else {
            "mirrored"
        }
    );
    0
}

pub fn mirror_remote(root: &Path, sub: &str, name: &str, url: &str) -> i32 {
    match sub {
        "add" => {
            if name.is_empty() || url.is_empty() {
                return 1;
            }
            if core::repo_config_set(root, &format!("git.remote.{name}.url"), url) {
                0
            } else {
                1
            }
        }
        "remove" | "rm" => {
            if core::repo_config_remove(root, &format!("git.remote.{name}.url")) {
                0
            } else {
                1
            }
        }
        _ => 1,
    }
}

pub fn mirror_remote_list(root: &Path) -> Vec<String> {
    let Ok(data) = std::fs::read(root.join(".veins").join("config")) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for line in String::from_utf8_lossy(&data).lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("git.remote.") else {
            continue;
        };
        let Some((key, _)) = rest.split_once('=') else {
            continue;
        };
        let Some(name) = key.trim().strip_suffix(".url") else {
            continue;
        };
        if !names.iter().any(|value| value == name) {
            names.push(name.to_string());
        }
    }
    names.sort();
    names
}

pub fn mirror_remote_url(root: &Path, name: &str) -> String {
    git_remote_url(root, name).unwrap_or_default()
}
