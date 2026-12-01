use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::core;
use crate::crypto;
use crate::error::{Error, Result};
use crate::identity;
use crate::merge::engine;
use crate::object::blob::{self, BlobForm};
use crate::object::commit::{self, Commit};
use crate::object::id::Id;
use crate::object::tree::{self, KIND_SUBTREE};
use crate::object::{TYPE_BLOB, TYPE_COMMIT, TYPE_TREE};
use crate::protocol::client::Client;
use crate::protocol::messages::{self, RefInfo, UpdateRef};
use crate::protocol::promisor;
use crate::store::Txn;
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::checkout;
use crate::worktree::snapshot;

use super::output;

pub fn run(command: &str, arguments: &[String]) -> Result<u8> {
    match command {
        "remote" => remote(arguments),
        "clone" => clone(arguments),
        "fetch" => fetch(arguments),
        "pull" | "pl" => pull(arguments),
        "push" | "psh" => push(arguments),
        "gg" => gg(arguments),
        "serve" => serve(arguments),
        "key" => key(arguments),
        "auth" => auth(arguments),
        "access" => access(arguments),
        "whoami" => whoami(arguments),
        _ => Err(Error::new("unknown command")),
    }
}

fn remote_key(remote: &str, field: &str) -> String {
    format!("remote.{remote}.{field}")
}

fn last_segment(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((_, name)) if !name.is_empty() => name.to_string(),
        _ if !trimmed.is_empty() && trimmed != "/" => trimmed.to_string(),
        _ => "repo".to_string(),
    }
}

fn list_remote_names(root: &Path) -> Vec<String> {
    let Some(data) = core::read_file_opt(&layout::config_path(root), 0) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&data);
    let mut output = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("remote.")
            && let Some((name, _)) = rest.split_once(".url")
            && !name.is_empty()
            && !output.contains(&name.to_string())
        {
            output.push(name.to_string());
        }
    }
    output
}

fn remote(arguments: &[String]) -> Result<u8> {
    let Some(sub) = arguments.first() else {
        return Err(Error::new(
            "expected a remote subcommand (add, set-url, list, remove)",
        ));
    };
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    match sub.as_str() {
        "add" | "set-url" => {
            let replace = sub == "set-url";
            let mut name = String::new();
            let mut url = String::new();
            let mut key = None;
            let mut pin = None;
            for argument in &arguments[1..] {
                if let Some(value) = argument.strip_prefix("-key:") {
                    key = Some(value.to_string());
                } else if let Some(value) = argument.strip_prefix("-pin:") {
                    pin = Some(value.to_string());
                } else if core::is_flag(argument) {
                    return Err(Error::new(format!("unknown flag: {argument}")));
                } else if name.is_empty() {
                    name = argument.clone();
                } else if url.is_empty() {
                    url = argument.clone();
                } else {
                    return Err(Error::new("too many arguments"));
                }
            }
            if name.is_empty() || url.is_empty() {
                return Err(Error::new(if replace {
                    "remote set-url requires a name and URL"
                } else {
                    "remote add requires a name and URL"
                }));
            }
            let url_key = remote_key(&name, "url");
            let existing = core::repo_config_value(&root, &url_key);
            if existing.is_some() && !replace {
                return Err(Error::new(format!("remote already exists: {name}")));
            }
            if existing.is_none() && replace {
                return Err(Error::new(format!("unknown remote: {name}")));
            }
            if !core::repo_config_set(&root, &url_key, &url) {
                return Err(Error::new("cannot write repository config"));
            }
            if let Some(key) = key {
                let field = remote_key(&name, "key");
                let ok = if key.is_empty() {
                    core::repo_config_remove(&root, &field)
                } else {
                    core::repo_config_set(&root, &field, &key)
                };
                if !ok {
                    return Err(Error::new("cannot write repository config"));
                }
            }
            if let Some(pin) = pin {
                let field = remote_key(&name, "tls-pin");
                let ok = if pin.is_empty() {
                    core::repo_config_remove(&root, &field)
                } else {
                    core::repo_config_set(&root, &field, &pin)
                };
                if !ok {
                    return Err(Error::new("cannot write repository config"));
                }
            }
            Ok(0)
        }
        "list" | "ls" => {
            for name in list_remote_names(&root) {
                let url =
                    core::repo_config_value(&root, &remote_key(&name, "url")).unwrap_or_default();
                println!("{name}\t{url}");
            }
            Ok(0)
        }
        "remove" | "rm" => {
            let name = arguments.get(1).cloned().unwrap_or_default();
            if name.is_empty() {
                return Err(Error::new("remote remove requires a name"));
            }
            if core::repo_config_value(&root, &remote_key(&name, "url")).is_none() {
                return Err(Error::new(format!("unknown remote: {name}")));
            }
            core::repo_config_remove(&root, &remote_key(&name, "url"));
            core::repo_config_remove(&root, &remote_key(&name, "key"));
            core::repo_config_remove(&root, &remote_key(&name, "tls-pin"));
            Ok(0)
        }
        _ => Err(Error::new(format!("unknown remote subcommand: {sub}"))),
    }
}

fn active_remote(root: &Path) -> String {
    for key in ["remote.current", "remote.default"] {
        if let Some(name) = core::repo_config_value(root, key)
            && !name.is_empty()
            && core::repo_config_value(root, &remote_key(&name, "url")).is_some()
        {
            return name;
        }
    }
    if core::repo_config_value(root, &remote_key("o", "url")).is_some() {
        return "o".to_string();
    }
    list_remote_names(root)
        .into_iter()
        .next()
        .unwrap_or_else(|| "o".to_string())
}

fn remote_url(root: &Path, remote: &str) -> Option<String> {
    core::repo_config_value(root, &remote_key(remote, "url"))
}

fn remote_key_name(root: &Path, remote: &str) -> String {
    if let Some(key) = core::repo_config_value(root, &remote_key(remote, "key"))
        && crypto::local_key_exists(&key)
    {
        return key;
    }
    if let Some(url) = remote_url(root, remote)
        && let Some(key) = crypto::key_for_url(&url)
    {
        return key;
    }
    String::new()
}

/// Persist a certificate fingerprint captured by `-autopin` and warn that the
/// server was trusted on first use.
fn remember_autopin(root: &Path, remote: &str, client: &Client) -> Result<()> {
    let Some(pin) = client.observed_pin.as_deref() else {
        return Ok(());
    };
    if !core::repo_config_set(root, &remote_key(remote, "tls-pin"), pin) {
        return Err(Error::new("cannot write repository config"));
    }
    output::warning_prefix();
    println!("trusted TLS certificate on first use; pinned sha256:{pin}");
    Ok(())
}

fn default_target(refs: &[RefInfo]) -> Option<Id> {
    for reference in refs {
        if reference.kind == 0 && matches!(reference.name.as_str(), "main" | "master") {
            return Some(reference.target);
        }
    }
    refs.iter()
        .find(|reference| reference.kind == 0)
        .map(|reference| reference.target)
}

fn default_ref_name(refs: &[RefInfo]) -> Option<String> {
    for reference in refs {
        if reference.kind == 0 && matches!(reference.name.as_str(), "main" | "master") {
            return Some(reference.name.clone());
        }
    }
    refs.iter()
        .find(|reference| reference.kind == 0)
        .map(|reference| reference.name.clone())
}

fn selected_commits(refs: &[RefInfo], policy: &str) -> Vec<Id> {
    if policy == "none" {
        return Vec::new();
    }
    if policy == "head" {
        return default_target(refs).into_iter().collect();
    }
    refs.iter().map(|reference| reference.target).collect()
}

fn set_bookmark(view: &mut crate::object::view::View, name: &str, target: Id) {
    ops::set_bookmark_target(view, name.as_bytes(), target);
}

fn set_tag(view: &mut crate::object::view::View, name: &str, target: Id) {
    if let Some(index) = ops::find_tag(view, name.as_bytes()) {
        view.tags[index].target = target;
    } else {
        view.tags.push(crate::object::view::TagRef {
            name: name.as_bytes().to_vec(),
            target,
        });
    }
}

fn set_remote_ref(view: &mut crate::object::view::View, remote: &str, name: &str, target: Id) {
    if let Some(reference) = view.remote_refs.iter_mut().find(|reference| {
        reference.remote == remote.as_bytes() && reference.name == name.as_bytes()
    }) {
        reference.target = target;
    } else {
        view.remote_refs.push(crate::object::view::RemoteRef {
            remote: remote.as_bytes().to_vec(),
            name: name.as_bytes().to_vec(),
            target,
        });
    }
}

fn apply_refs(root: &Path, refs: &[RefInfo], remote: &str, clone: bool) -> Result<()> {
    let mut store = Store::open(root)?;
    let mut txn = Txn::begin(root, &mut store)?;
    for reference in refs {
        if reference.kind == 1 {
            set_tag(txn.view_mut(), &reference.name, reference.target);
        } else if clone {
            set_bookmark(txn.view_mut(), &reference.name, reference.target);
        } else {
            set_remote_ref(txn.view_mut(), remote, &reference.name, reference.target);
            if ops::find_bookmark(txn.view(), reference.name.as_bytes()).is_none() {
                set_bookmark(txn.view_mut(), &reference.name, reference.target);
            }
        }
    }
    ops::rebuild_heads(txn.view_mut());
    if clone && let Some(target) = default_target(refs) {
        let child = create_working_copy(&mut txn, &mut store, target)?;
        ops::set_workspace(txn.view_mut(), child);
        ops::rebuild_heads(txn.view_mut());
    }
    txn.finish(if clone { "clone" } else { "fetch" })?;
    if clone {
        if let Some(name) = default_ref_name(refs) {
            core::set_current_bookmark(root, &name);
        } else {
            core::clear_current_bookmark(root);
        }
    }
    Ok(())
}

fn create_working_copy(txn: &mut Txn, store: &mut Store, parent: Id) -> Result<Id> {
    let loaded = graph::load_commit(store, parent)?
        .ok_or_else(|| Error::new("cannot read parent commit"))?;
    let signature = crate::identity::signature(store.root());
    let commit = Commit {
        version: 1,
        parents: vec![parent],
        root_tree: loaded.root_tree,
        change_id: crate::identity::random_change_id(),
        author: signature.clone(),
        committer: signature,
        message: Vec::new(),
        renames_state: commit::RENAMES_RECORDED,
        renames: Vec::new(),
        extra: Vec::new(),
    };
    Ok(txn.add_object(TYPE_COMMIT, commit::encode(&commit)))
}

fn clone(arguments: &[String]) -> Result<u8> {
    let mut url = String::new();
    let mut path = String::new();
    let mut policy = "head".to_string();
    let mut key_name = String::new();
    let mut pin = String::new();
    let mut autopin = false;
    for argument in arguments {
        if let Some(value) = argument.strip_prefix("-blobs:") {
            policy = value.to_string();
        } else if let Some(value) = argument.strip_prefix("-key:") {
            key_name = value.to_string();
        } else if let Some(value) = argument.strip_prefix("-pin:") {
            pin = value.to_string();
        } else if argument == "-autopin" {
            autopin = true;
        } else if core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if url.is_empty() {
            url = argument.clone();
        } else {
            path = argument.clone();
        }
    }
    if url.is_empty() {
        return Err(Error::new("clone requires a URL"));
    }
    let parsed = messages::parse_url(&url).ok_or_else(|| Error::new("unsupported URL"))?;
    if autopin && !parsed.tls {
        return Err(Error::new("-autopin requires a veins:// URL"));
    }
    if autopin && !pin.is_empty() {
        return Err(Error::new("-autopin cannot be combined with -pin"));
    }
    if path.is_empty() {
        path = last_segment(&parsed.path);
    }
    let destination = PathBuf::from(&path);
    if destination.exists() {
        if !destination.is_dir() {
            return Err(Error::new(format!(
                "destination already exists and is not a directory: {path}"
            )));
        }
        if !core::list_directory(&destination).is_empty() {
            return Err(Error::new(format!(
                "destination directory is not empty: {path}"
            )));
        }
    }
    let root = layout::init(&destination).map_err(|_| Error::new("cannot create repository"))?;
    if key_name.is_empty() {
        key_name = crypto::key_for_url(&url).unwrap_or_default();
    }
    core::repo_config_set(&root, &remote_key("o", "url"), &url);
    if !key_name.is_empty() {
        core::repo_config_set(&root, &remote_key("o", "key"), &key_name);
    }
    if !pin.is_empty() {
        core::repo_config_set(&root, &remote_key("o", "tls-pin"), &pin);
    }
    core::repo_config_set(&root, "remote.default", "o");
    let repo_name = messages::url_repo_name(&url);
    let mut client = Client::connect(&url, &key_name, &repo_name, &pin, autopin)?;
    remember_autopin(&root, "o", &client)?;
    let refs = client.list_refs()?;
    let wants: Vec<Id> = refs.iter().map(|reference| reference.target).collect();
    if wants.is_empty() {
        output::info_prefix();
        println!("cloned empty repository into {path}");
        return Ok(0);
    }
    client.negotiate(&wants, &[])?;
    client.fetch_skeleton(&root, &wants)?;
    {
        let mut store = Store::open(&root)?;
        let commits = selected_commits(&refs, &policy);
        let chunks = chunks_for_commits(&mut store, &commits)?;
        send_chunks(&mut client, &root, &chunks)?;
    }
    drop(client);
    apply_refs(&root, &refs, "o", true)?;
    core::repo_config_set(&root, "promisor", "o");
    let mut store = Store::open(&root)?;
    if let Some(view) = ops::current_view(&root, &mut store)?
        && let Some(working) = ops::working_copy_id(&view)
        && let Some(commit) = graph::load_commit(&mut store, working)?
    {
        let progress = core::Progress::new("checking out files", 0);
        checkout::materialize_with_progress(
            &root,
            &mut store,
            None,
            commit.root_tree,
            Some(&progress),
        )?;
    }
    if policy == "none" {
        output::info_prefix();
        println!("cloned metadata only; blobs are promised");
    }
    output::info_prefix();
    println!("cloned into {path}");
    Ok(0)
}

fn fetch(arguments: &[String]) -> Result<u8> {
    fetch_filtered(arguments, None)
}

fn fetch_filtered(arguments: &[String], filter: Option<&str>) -> Result<u8> {
    let mut remote_name = String::new();
    let mut explicit_key = String::new();
    let mut explicit_pin = String::new();
    let mut path = ".".to_string();
    let mut have_remote = false;
    let mut autopin = false;
    for argument in arguments {
        if let Some(value) = argument.strip_prefix("-key:") {
            explicit_key = value.to_string();
        } else if let Some(value) = argument.strip_prefix("-pin:") {
            explicit_pin = value.to_string();
        } else if argument == "-autopin" {
            autopin = true;
        } else if core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if !have_remote {
            remote_name = argument.clone();
            have_remote = true;
        } else {
            path = argument.clone();
        }
    }
    if autopin && !explicit_pin.is_empty() {
        return Err(Error::new("-autopin cannot be combined with -pin"));
    }
    let root =
        layout::discover(Path::new(&path)).map_err(|_| Error::new("not a veins repository"))?;
    if !have_remote {
        remote_name = active_remote(&root);
    }
    let url = remote_url(&root, &remote_name).ok_or_else(|| Error::new("unknown remote"))?;
    let key = if !explicit_key.is_empty() {
        explicit_key
    } else {
        remote_key_name(&root, &remote_name)
    };
    let repo_name = messages::url_repo_name(&url);
    let pin = if !explicit_pin.is_empty() {
        explicit_pin
    } else {
        core::repo_config_value(&root, &remote_key(&remote_name, "tls-pin")).unwrap_or_default()
    };
    let mut client = Client::connect(&url, &key, &repo_name, &pin, autopin)?;
    remember_autopin(&root, &remote_name, &client)?;
    let mut refs = client.list_refs()?;
    if let Some(name) = filter {
        refs.retain(|reference| reference.kind == 0 && reference.name == name);
    }
    let haves = ops::read_heads(&root)?;
    let wants: Vec<Id> = refs.iter().map(|reference| reference.target).collect();
    if wants.is_empty() {
        if let Some(name) = filter {
            return Err(Error::new(format!("no {name} on remote {remote_name}")));
        }
        output::info_prefix();
        println!("no refs to fetch");
        return Ok(0);
    }
    client.negotiate(&wants, &haves)?;
    client.fetch_skeleton(&root, &wants)?;
    {
        let mut store = Store::open(&root)?;
        let chunks = chunks_for_commits(&mut store, &wants)?;
        send_missing_chunks(&mut client, &root, &chunks)?;
    }
    drop(client);
    apply_refs(&root, &refs, &remote_name, false)?;
    output::info_prefix();
    println!("fetched from {remote_name}");
    Ok(0)
}

fn pull(arguments: &[String]) -> Result<u8> {
    let mut remote_name = String::new();
    let mut path = ".".to_string();
    let mut have_remote = false;
    let mut merge_mode = false;
    for argument in arguments {
        if argument == "-merge" {
            merge_mode = true;
        } else if core::is_flag(argument) {
            if argument.starts_with("-key:")
                || argument.starts_with("-pin:")
                || argument == "-autopin"
            {
                continue;
            }
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if !have_remote {
            remote_name = argument.clone();
            have_remote = true;
        } else {
            path = argument.clone();
        }
    }
    let mut forward: Vec<String> = arguments
        .iter()
        .filter(|argument| {
            argument.starts_with("-key:")
                || argument.starts_with("-pin:")
                || *argument == "-autopin"
        })
        .cloned()
        .collect();
    if have_remote {
        forward.push(remote_name.clone());
    }
    if path != "." {
        forward.push(path.clone());
    }
    let root =
        layout::discover(Path::new(&path)).map_err(|_| Error::new("not a veins repository"))?;
    if !have_remote {
        remote_name = active_remote(&root);
    }
    let bookmark_name = core::current_bookmark_name(&root)
        .ok_or_else(|| Error::new("no current bookmark; check out a bookmark before pulling"))?;
    fetch_filtered(&forward, Some(&bookmark_name))?;
    let mut store = Store::open(&root)?;
    snapshot::run_with(&root, &mut store)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let Some(index) = ops::find_bookmark(&view, bookmark_name.as_bytes()) else {
        return Err(Error::new(format!(
            "current bookmark is missing: {bookmark_name}"
        )));
    };
    let bookmark = &view.bookmarks[index];
    let Some(local_target) = bookmark.targets.adds.first().copied().flatten() else {
        return Err(Error::new(format!(
            "current bookmark is conflicted: {bookmark_name}"
        )));
    };
    let remote_target = view
        .remote_refs
        .iter()
        .find(|reference| {
            reference.remote == remote_name.as_bytes() && reference.name == bookmark_name.as_bytes()
        })
        .map(|reference| reference.target)
        .ok_or_else(|| {
            Error::new(format!(
                "no {remote_name}/{bookmark_name} on remote {remote_name}"
            ))
        })?;
    if let Some(working) = ops::working_copy_id(&view)
        && let Some(loaded) = graph::load_commit(&mut store, working)?
    {
        if graph::tree_conflicted(&mut store, loaded.root_tree)? {
            return Err(Error::new("working copy has unresolved conflicts"));
        }
        if graph::has_changes(&mut store, &loaded)? {
            return Err(Error::new(
                "working copy has uncommitted changes; commit them before pulling",
            ));
        }
    }
    if local_target == remote_target {
        output::info_prefix();
        println!("already up to date with {remote_name}/{bookmark_name}");
        return checkout::run(&root, &bookmark_name).map(|_| 0);
    }
    if !engine_is_ancestor(&mut store, local_target, remote_target)? {
        if engine_is_ancestor(&mut store, remote_target, local_target)? {
            output::info_prefix();
            println!("local {bookmark_name} is ahead of {remote_name}/{bookmark_name}");
            return Ok(0);
        }
        if !merge_mode {
            return Err(Error::new(format!(
                "local {bookmark_name} and {remote_name}/{bookmark_name} have diverged; use 'vn pull -merge' or 'vn rebase'"
            )));
        }
        return pull_merge(
            &root,
            &mut store,
            ops::working_copy_id(&view),
            &bookmark_name,
            remote_target,
            &remote_name,
        );
    }
    let mut txn = Txn::begin(&root, &mut store)?;
    ops::set_bookmark_target(txn.view_mut(), bookmark_name.as_bytes(), remote_target);
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("pull {bookmark_name} from {remote_name}"))?;
    store.refresh()?;
    checkout::run(&root, &bookmark_name)?;
    output::info_prefix();
    println!("pulled {bookmark_name} from {remote_name}");
    Ok(0)
}

fn pull_merge(
    root: &Path,
    store: &mut Store,
    working_copy: Option<Id>,
    bookmark_name: &str,
    remote_target: Id,
    remote_name: &str,
) -> Result<u8> {
    let working_copy =
        working_copy.ok_or_else(|| Error::new("no working-copy commit to merge into"))?;
    let mut txn = Txn::begin(root, store)?;
    let working_commit = graph::load_commit(store, working_copy)?
        .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
    let first_parent = crate::store::guard::parent_for_new_change(
        store,
        txn.view(),
        &working_commit,
        working_copy,
        "merging during pull",
    )?;
    let mut parents = vec![first_parent];
    if remote_target != first_parent {
        parents.push(remote_target);
    }
    if parents.len() < 2 {
        return Err(Error::new("nothing to merge"));
    }
    let old_root = engine::tree_of_commit(store, working_copy)?;
    let adjacent = engine::adjacent(root);
    let outcome = engine::merge_many(root, &mut txn, store, &parents, adjacent)?;
    let conflicted = outcome.conflicted;
    let message = format!("merge {remote_name}/{bookmark_name} into {bookmark_name}");
    let merge_id = engine::make_commit(
        &mut txn,
        store,
        root,
        &parents,
        outcome.tree,
        identity::random_change_id(),
        identity::signature(root),
        &message,
        commit::RENAMES_RECORDED,
        &[],
    )?;
    ops::remove_head(txn.view_mut(), working_copy);
    ops::move_bookmarks(txn.view_mut(), working_copy, merge_id);
    if conflicted {
        ops::set_bookmark_target(txn.view_mut(), bookmark_name.as_bytes(), merge_id);
        ops::set_workspace(txn.view_mut(), merge_id);
        ops::rebuild_heads(txn.view_mut());
        txn.finish(&format!("pull merge {bookmark_name} from {remote_name}"))?;
        store.refresh()?;
        mark_native(root, merge_id);
        if let Some(old) = old_root {
            checkout::materialize(root, store, Some(old), outcome.tree)?;
        }
        output::info_prefix();
        println!("merged {remote_name}/{bookmark_name} into {bookmark_name} with conflicts");
        println!("resolve them; the merge commit is {bookmark_name}");
        return Ok(0);
    }
    ops::set_bookmark_target(txn.view_mut(), bookmark_name.as_bytes(), merge_id);
    let signature = identity::signature(root);
    let child = Commit {
        version: 1,
        parents: vec![merge_id],
        root_tree: outcome.tree,
        change_id: identity::random_change_id(),
        author: signature.clone(),
        committer: signature,
        message: Vec::new(),
        renames_state: commit::RENAMES_RECORDED,
        renames: Vec::new(),
        extra: Vec::new(),
    };
    let child = txn.add_object(TYPE_COMMIT, commit::encode(&child));
    ops::set_workspace(txn.view_mut(), child);
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("pull merge {bookmark_name} from {remote_name}"))?;
    store.refresh()?;
    mark_native(root, merge_id);
    if let Some(old) = old_root {
        checkout::materialize(root, store, Some(old), outcome.tree)?;
    }
    output::info_prefix();
    println!("pulled and merged {bookmark_name} from {remote_name}");
    Ok(0)
}

fn mark_native(root: &Path, id: Id) {
    let path = layout::git_map_dir(root).join("native");
    core::append_file(&path, format!("{}\n", id.to_hex()).as_bytes());
}

fn engine_is_ancestor(store: &mut Store, ancestor: Id, descendant: Id) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    Ok(graph::collect_commits(store, &[descendant])?.contains(&ancestor))
}

struct CommitInfo {
    id: Id,
    root_tree: Id,
    parents: Vec<Id>,
}

fn collect_commits_until(
    store: &mut Store,
    start: &[Id],
    stop: &HashSet<Id>,
    progress: Option<&crate::core::Progress>,
) -> Result<Vec<CommitInfo>> {
    let mut output = Vec::new();
    let mut stack = Vec::new();
    let mut seen = HashSet::new();
    for id in start {
        if !stop.contains(id) && seen.insert(*id) {
            stack.push(*id);
        }
    }
    while let Some(id) = stack.pop() {
        let Some(commit) = graph::load_commit_unchecked(store, id)? else {
            continue;
        };
        for parent in &commit.parents {
            if !stop.contains(parent) && seen.insert(*parent) {
                stack.push(*parent);
            }
        }
        output.push(CommitInfo {
            id,
            root_tree: commit.root_tree,
            parents: commit.parents,
        });
        if let Some(progress) = progress {
            progress.advance(1);
        }
    }
    Ok(output)
}

#[derive(Default)]
struct ObjectWalk<'a> {
    progress: Option<&'a crate::core::Progress>,
    progress_pending: usize,
    blobs: HashSet<Id>,
    conflicts: HashSet<Id>,
    trees: HashSet<Id>,
    objects: HashSet<Id>,
    output: Vec<Id>,
    chunks: HashSet<Id>,
    chunk_output: Vec<Id>,
}

impl<'a> ObjectWalk<'a> {
    fn add_object(&mut self, id: Id) {
        if self.objects.insert(id) {
            self.output.push(id);
            self.progress_pending += 1;
            if self.progress_pending >= 64 {
                self.flush_progress();
            }
        }
    }

    fn flush_progress(&mut self) {
        if self.progress_pending == 0 {
            return;
        }
        if let Some(progress) = self.progress {
            progress.advance(self.progress_pending);
        }
        self.progress_pending = 0;
    }

    fn walk_blob(&mut self, store: &mut Store, id: Id) -> Result<()> {
        if !self.blobs.insert(id) {
            return Ok(());
        }
        self.add_object(id);
        let Some(body) = store.body_unchecked(id, TYPE_BLOB)? else {
            return Ok(());
        };
        let Ok(blob) = blob::decode(&body) else {
            return Ok(());
        };
        match blob.form {
            BlobForm::Leaf => {
                for entry in blob.entries {
                    if self.chunks.insert(entry.id) {
                        self.chunk_output.push(entry.id);
                    }
                    self.add_object(entry.id);
                }
            }
            BlobForm::Interior => {
                for entry in blob.entries {
                    self.walk_blob(store, entry.id)?;
                }
            }
            BlobForm::Inline => {}
        }
        Ok(())
    }

    fn walk_conflict(&mut self, store: &mut Store, id: Id) -> Result<()> {
        if !self.conflicts.insert(id) {
            return Ok(());
        }
        self.add_object(id);
        let Some(body) = store.body_unchecked(id, crate::object::TYPE_CONFLICT)? else {
            return Ok(());
        };
        let Ok(conflict) = crate::object::conflict::decode(&body) else {
            return Ok(());
        };
        for value in conflict.adds.iter().chain(conflict.removes.iter()) {
            if let Some(target) = value.target {
                self.walk_value(store, value.kind, target)?;
            }
        }
        Ok(())
    }

    fn walk_value(&mut self, store: &mut Store, kind: u8, id: Id) -> Result<()> {
        match kind {
            KIND_SUBTREE => self.walk_tree(store, id)?,
            tree::KIND_CONFLICT => self.walk_conflict(store, id)?,
            tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK => {
                self.walk_blob(store, id)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn walk_entry(&mut self, store: &mut Store, entry: &tree::TreeEntry) -> Result<()> {
        match entry.kind {
            KIND_SUBTREE => self.walk_tree(store, entry.target)?,
            tree::KIND_CONFLICT => self.walk_conflict(store, entry.target)?,
            tree::KIND_SUBMODULE => {}
            _ => self.walk_blob(store, entry.target)?,
        }
        Ok(())
    }

    fn walk_tree(&mut self, store: &mut Store, id: Id) -> Result<()> {
        if !self.trees.insert(id) {
            return Ok(());
        }
        self.add_object(id);
        let Some(body) = store.body_unchecked(id, TYPE_TREE)? else {
            return Ok(());
        };
        let Ok(tree) = tree::decode(&body) else {
            return Ok(());
        };
        for entry in &tree.entries {
            self.walk_entry(store, entry)?;
        }
        Ok(())
    }

    fn walk_tree_delta(&mut self, store: &mut Store, id: Id, old: Option<Id>) -> Result<()> {
        if old == Some(id) {
            return Ok(());
        }
        if !self.trees.insert(id) {
            return Ok(());
        }
        self.add_object(id);
        let Some(body) = store.body_unchecked(id, TYPE_TREE)? else {
            return Ok(());
        };
        let Ok(tree) = tree::decode(&body) else {
            return Ok(());
        };
        let old_tree = match old {
            Some(old) => match store.body_unchecked(old, TYPE_TREE)? {
                Some(body) => tree::decode(&body).ok(),
                None => None,
            },
            None => None,
        };
        let Some(old_tree) = old_tree else {
            for entry in &tree.entries {
                self.walk_entry(store, entry)?;
            }
            return Ok(());
        };
        let mut old_index = 0;
        for entry in &tree.entries {
            while old_index < old_tree.entries.len()
                && old_tree.entries[old_index].name < entry.name
            {
                old_index += 1;
            }
            if old_index >= old_tree.entries.len() || old_tree.entries[old_index].name != entry.name
            {
                self.walk_entry(store, entry)?;
                continue;
            }
            let old_entry = &old_tree.entries[old_index];
            old_index += 1;
            if old_entry.kind == entry.kind && old_entry.target == entry.target {
                continue;
            }
            if entry.kind == KIND_SUBTREE && old_entry.kind == KIND_SUBTREE {
                self.walk_tree_delta(store, entry.target, Some(old_entry.target))?;
            } else if entry.kind != tree::KIND_SUBMODULE {
                self.walk_entry(store, entry)?;
            }
        }
        Ok(())
    }
}

fn chunks_for_commits(store: &mut Store, commits: &[Id]) -> Result<Vec<Id>> {
    let mut walk = ObjectWalk::default();
    for id in commits {
        if let Some(commit) = graph::load_commit(store, *id)? {
            walk.walk_tree(store, commit.root_tree)?;
        }
    }
    Ok(walk.chunk_output)
}

fn objects_for_commit_deltas(
    store: &mut Store,
    commits: &[CommitInfo],
    progress: Option<&crate::core::Progress>,
) -> Result<Vec<Id>> {
    let trees: HashMap<Id, Id> = commits
        .iter()
        .map(|commit| (commit.id, commit.root_tree))
        .collect();
    let mut walk: ObjectWalk<'_> = ObjectWalk {
        progress,
        ..Default::default()
    };
    for commit in commits {
        walk.add_object(commit.id);
        walk.flush_progress();
        let mut old_tree = None;
        let mut tree_covered = false;
        for parent in &commit.parents {
            let parent_tree = match trees.get(parent) {
                Some(tree) => Some(*tree),
                None => graph::load_commit(store, *parent)?.map(|loaded| loaded.root_tree),
            };
            let Some(parent_tree) = parent_tree else {
                continue;
            };
            if parent_tree == commit.root_tree {
                tree_covered = true;
                break;
            }
            if old_tree.is_none() {
                old_tree = Some(parent_tree);
            }
        }
        if !tree_covered {
            walk.walk_tree_delta(store, commit.root_tree, old_tree)?;
        }
    }
    walk.flush_progress();
    Ok(walk.output)
}

fn missing_objects(
    client: &mut Client,
    objects: &[Id],
    progress: Option<&crate::core::Progress>,
) -> Result<Vec<Id>> {
    const BATCH: usize = 100_000;
    let mut missing = Vec::new();
    if let Some(progress) = progress {
        progress.update(0, true);
    }
    for batch in objects.chunks(BATCH) {
        let bits = client.have_query(batch)?;
        for (index, id) in batch.iter().enumerate() {
            if bits.get(index).copied().unwrap_or(0) == 0 {
                missing.push(*id);
            }
        }
        if let Some(progress) = progress {
            progress.advance(batch.len());
        }
    }
    Ok(missing)
}

fn chunks_for_commit_infos(store: &mut Store, commits: &[CommitInfo]) -> Result<Vec<Id>> {
    let mut walk = ObjectWalk::default();
    for commit in commits {
        walk.walk_tree(store, commit.root_tree)?;
    }
    Ok(walk.chunk_output)
}

fn fetch_missing_local_chunks(
    root: &Path,
    store: &mut Store,
    commits: &[CommitInfo],
    ids: &[Id],
) -> Result<()> {
    let mut absent = Vec::new();
    for id in ids {
        if store.find(*id).is_none() {
            absent.push(*id);
        }
    }
    if absent.is_empty() {
        return Ok(());
    }
    let chunks: HashSet<Id> = chunks_for_commit_infos(store, commits)?
        .into_iter()
        .collect();
    let fetchable: Vec<Id> = absent
        .iter()
        .copied()
        .filter(|id| chunks.contains(id))
        .collect();
    if !fetchable.is_empty() {
        promisor::fetch_chunks(root, &fetchable)?;
        store.refresh()?;
        store.preload()?;
    }
    if let Some(id) = absent.iter().find(|id| store.find(**id).is_none()) {
        return Err(Error::new(format!(
            "local object is missing: {}",
            id.to_hex()
        )));
    }
    Ok(())
}

fn send_chunks(client: &mut Client, root: &Path, chunks: &[Id]) -> Result<()> {
    const BATCH: usize = 4096;
    for batch in chunks.chunks(BATCH) {
        client.get_chunks(root, batch)?;
    }
    Ok(())
}

fn send_missing_chunks(client: &mut Client, root: &Path, chunks: &[Id]) -> Result<()> {
    if chunks.is_empty() {
        return Ok(());
    }
    let mut store = Store::open(root)?;
    let missing: Vec<Id> = chunks
        .iter()
        .copied()
        .filter(|id| store.find(*id).is_none())
        .collect();
    send_chunks(client, root, &missing)
}

fn push(arguments: &[String]) -> Result<u8> {
    let mut remote_name = String::new();
    let mut bookmark = String::new();
    let mut explicit_key = String::new();
    let mut explicit_pin = String::new();
    let mut path = ".".to_string();
    let mut have_remote = false;
    let mut autopin = false;
    for argument in arguments {
        if let Some(value) = argument.strip_prefix("-key:") {
            if value.starts_with("ed25519:") {
                return Err(Error::new(
                    "-key: expects a local key name, not a public key",
                ));
            }
            explicit_key = value.to_string();
        } else if let Some(value) = argument.strip_prefix("-pin:") {
            explicit_pin = value.to_string();
        } else if argument == "-autopin" {
            autopin = true;
        } else if core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if !have_remote {
            remote_name = argument.clone();
            have_remote = true;
        } else if bookmark.is_empty() {
            bookmark = argument.clone();
        } else {
            path = argument.clone();
        }
    }
    if autopin && !explicit_pin.is_empty() {
        return Err(Error::new("-autopin cannot be combined with -pin"));
    }
    let root =
        layout::discover(Path::new(&path)).map_err(|_| Error::new("not a veins repository"))?;
    if !have_remote {
        remote_name = active_remote(&root);
    }
    let url = remote_url(&root, &remote_name).ok_or_else(|| Error::new("unknown remote"))?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    if bookmark.is_empty() {
        bookmark = core::current_bookmark_name(&root)
            .ok_or_else(|| Error::new("push requires a bookmark name (or a current bookmark)"))?;
    }
    let index = ops::find_bookmark(&view, bookmark.as_bytes())
        .ok_or_else(|| Error::new(format!("unknown bookmark: {bookmark}")))?;
    let targets = &view.bookmarks[index].targets;
    if targets.adds.len() != 1 {
        return Err(Error::new(format!("bookmark is conflicted: {bookmark}")));
    }
    let bookmark_target =
        targets.adds[0].ok_or_else(|| Error::new(format!("bookmark is conflicted: {bookmark}")))?;
    let key = if !explicit_key.is_empty() {
        explicit_key
    } else {
        remote_key_name(&root, &remote_name)
    };
    let repo_name = messages::url_repo_name(&url);
    let pin = if !explicit_pin.is_empty() {
        explicit_pin
    } else {
        core::repo_config_value(&root, &remote_key(&remote_name, "tls-pin")).unwrap_or_default()
    };
    let connecting = crate::core::Progress::new("connecting to remote", 0);
    connecting.update(0, true);
    let mut client = Client::connect(&url, &key, &repo_name, &pin, autopin)?;
    let remote_refs = client.list_refs()?;
    connecting.finish();
    remember_autopin(&root, &remote_name, &client)?;
    let mut updates = Vec::new();
    let remote_bookmark = remote_refs
        .iter()
        .find(|reference| reference.kind == 0 && reference.name == bookmark)
        .map(|reference| reference.target);
    if remote_bookmark != Some(bookmark_target) {
        updates.push(UpdateRef {
            name: bookmark.clone(),
            expected: remote_bookmark,
            target: Some(bookmark_target),
        });
    }
    let mut tag_updates = 0usize;
    for tag in &view.tags {
        let name = String::from_utf8_lossy(&tag.name).into_owned();
        let remote = remote_refs
            .iter()
            .find(|reference| reference.kind == 1 && reference.name == name)
            .map(|reference| reference.target);
        if remote == Some(tag.target) {
            continue;
        }
        updates.push(UpdateRef {
            name: format!("refs/tags/{name}"),
            expected: remote,
            target: Some(tag.target),
        });
        tag_updates += 1;
    }
    if updates.is_empty() {
        output::info_prefix();
        println!("nothing to push, everything is up to date");
        return Ok(0);
    }
    // Build the merged pack index once; commit collection and object reads
    // below would otherwise scan every pack for every object.
    let loading = crate::core::Progress::new("loading pack indexes", store.pack_count());
    store.preload_with(Some(&loading))?;
    loading.finish();
    let remote_commits: HashSet<Id> = remote_refs
        .iter()
        .map(|reference| reference.target)
        .collect();
    let mut roots = Vec::with_capacity(1 + view.tags.len());
    roots.push(bookmark_target);
    for tag in &view.tags {
        roots.push(tag.target);
    }
    let walking = crate::core::Progress::new("walking history", 0);
    let commits = collect_commits_until(&mut store, &roots, &remote_commits, Some(&walking))?;
    walking.finish();
    let mut objects = Vec::new();
    if !commits.is_empty() {
        let collecting = crate::core::Progress::new("collecting objects", 0);
        objects = objects_for_commit_deltas(&mut store, &commits, Some(&collecting))?;
        collecting.finish();
    }
    if !objects.is_empty() {
        let checking = crate::core::Progress::new("checking remote objects", objects.len());
        let missing = missing_objects(&mut client, &objects, Some(&checking))?;
        checking.finish();
        if !missing.is_empty() {
            fetch_missing_local_chunks(&root, &mut store, &commits, &missing)?;
            let pushing = crate::core::Progress::new("pushing objects", missing.len());
            client.push_objects(&mut store, &missing, Some(&pushing))?;
            pushing.finish();
        }
    }
    client.update_refs(&updates)?;
    output::info_prefix();
    println!("pushed {bookmark} to {remote_name}");
    if tag_updates > 0 {
        println!("pushed {tag_updates} tag(s)");
    }
    Ok(0)
}

pub(crate) fn delete_remote_ref(root: &Path, name: &str, is_tag: bool) -> Result<bool> {
    let remote_name = active_remote(root);
    let url = remote_url(root, &remote_name).ok_or_else(|| Error::new("unknown remote"))?;
    let key = remote_key_name(root, &remote_name);
    let repo_name = messages::url_repo_name(&url);
    let pin =
        core::repo_config_value(root, &remote_key(&remote_name, "tls-pin")).unwrap_or_default();
    let connecting = crate::core::Progress::new("connecting to remote", 0);
    connecting.update(0, true);
    let mut client = Client::connect(&url, &key, &repo_name, &pin, false)?;
    let refs = client.list_refs()?;
    connecting.finish();
    remember_autopin(root, &remote_name, &client)?;
    let label = if is_tag { "tag" } else { "bookmark" };
    let kind = u8::from(is_tag);
    let Some(remote_target) = refs
        .iter()
        .find(|reference| reference.kind == kind && reference.name == name)
        .map(|reference| reference.target)
    else {
        output::info_prefix();
        println!("remote {label} {name} is already absent from {remote_name}");
        return Ok(false);
    };
    let ref_name = if is_tag {
        format!("refs/tags/{name}")
    } else {
        name.to_string()
    };
    client.update_refs(&[UpdateRef {
        name: ref_name,
        expected: Some(remote_target),
        target: None,
    }])?;
    output::info_prefix();
    println!("deleted remote {label} {name} from {remote_name}");
    Ok(true)
}

fn gg(arguments: &[String]) -> Result<u8> {
    let first = arguments
        .iter()
        .find(|argument| !core::is_flag(argument))
        .cloned()
        .unwrap_or_default();
    if first.contains("://") {
        return clone(arguments);
    }
    let Some(root) = layout::discover(Path::new(".")).ok() else {
        return clone(arguments);
    };
    let mut forwarded = arguments.to_vec();
    if first.is_empty() {
        forwarded.push(active_remote(&root));
    }
    fetch(&forwarded)
}

fn serve(arguments: &[String]) -> Result<u8> {
    let mut repo = ".".to_string();
    let mut stdio = false;
    let mut listen = String::new();
    let mut root = ".".to_string();
    let mut cert = String::new();
    let mut key = String::new();
    let mut quota = 0u64;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "-stdio" {
            stdio = true;
            if index + 1 < arguments.len() && !core::is_flag(&arguments[index + 1]) {
                index += 1;
                repo = arguments[index].clone();
            }
        } else if argument == "-listen" {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new("-listen requires an address"));
            }
            listen = arguments[index].clone();
        } else if argument == "-root" {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new("-root requires a directory"));
            }
            root = arguments[index].clone();
        } else if argument == "-tls-cert" {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new("-tls-cert requires a path"));
            }
            cert = arguments[index].clone();
        } else if argument == "-tls-key" {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new("-tls-key requires a path"));
            }
            key = arguments[index].clone();
        } else if argument == "-quota" {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new("-quota requires a byte count"));
            }
            quota = arguments[index]
                .parse()
                .map_err(|_| Error::new("-quota requires a byte count"))?;
        } else if let Some(value) = argument.strip_prefix("-quota:") {
            quota = value
                .parse()
                .map_err(|_| Error::new("-quota requires a byte count"))?;
        } else if core::is_flag(argument) {
            return Err(Error::new(format!("unknown serve option: {argument}")));
        } else {
            repo = argument.clone();
        }
        index += 1;
    }
    if stdio {
        let root =
            layout::discover(Path::new(&repo)).map_err(|_| Error::new("not a veins repository"))?;
        crate::server::serve_stdio(&root, quota)?;
        return Ok(0);
    }
    if listen.is_empty() {
        return Err(Error::new("serve requires -stdio or -listen"));
    }
    if cert.is_empty() || key.is_empty() {
        return Err(Error::new("TLS requires -tls-cert and -tls-key"));
    }
    let root = std::fs::canonicalize(&root)
        .map_err(|_| Error::new("cannot open the server root directory"))?;
    if !root.is_dir() {
        return Err(Error::new("the server root is not a directory"));
    }
    crate::server::serve_listen(&listen, &root, &cert, &key, quota)?;
    Ok(0)
}

fn key(arguments: &[String]) -> Result<u8> {
    let Some(sub) = arguments.first() else {
        return Err(Error::new("key requires a subcommand"));
    };
    match sub.as_str() {
        "generate" => {
            let name = arguments
                .get(1)
                .cloned()
                .unwrap_or_else(|| "default".to_string());
            let key =
                crypto::generate_key(&name).ok_or_else(|| Error::new("cannot generate key"))?;
            println!("name: {}", key.name);
            println!("public key: {}", crypto::format_public_key(&key.public_key));
            println!("fingerprint: {}", key.fingerprint);
            Ok(0)
        }
        "show" => {
            let name = arguments.get(1).cloned().unwrap_or_default();
            let key = crypto::load_key(&name).ok_or_else(|| Error::new("no such key"))?;
            println!("name: {}", key.name);
            println!("public key: {}", crypto::format_public_key(&key.public_key));
            println!("fingerprint: {}", key.fingerprint);
            Ok(0)
        }
        "list" | "ls" => {
            for name in crypto::list_key_names() {
                println!("{name}");
            }
            Ok(0)
        }
        _ => Err(Error::new(format!("unknown key subcommand: {sub}"))),
    }
}

fn auth(arguments: &[String]) -> Result<u8> {
    let Some(sub) = arguments.first() else {
        return Err(Error::new("auth requires a subcommand"));
    };
    match sub.as_str() {
        "use" => {
            let name = arguments.get(1).cloned().unwrap_or_default();
            if name.is_empty() {
                return Err(Error::new("auth use requires a key name"));
            }
            if !crypto::load_key(&name).is_some() {
                return Err(Error::new("no such key"));
            }
            let target = arguments
                .get(2)
                .map(|value| crypto::normalize_target(value))
                .unwrap_or_else(|| "default".to_string());
            if !crypto::set_key(&target, &name) {
                return Err(Error::new("cannot store key mapping"));
            }
            Ok(0)
        }
        "list" | "ls" => {
            for line in crypto::list_credentials() {
                print!("{line}");
            }
            Ok(0)
        }
        "remove" | "rm" => {
            let target = arguments
                .get(1)
                .map(|value| crypto::normalize_target(value))
                .unwrap_or_else(|| "default".to_string());
            if !crypto::remove_key(&target) {
                return Err(Error::new("no such key mapping"));
            }
            Ok(0)
        }
        _ => Err(Error::new(format!("unknown auth subcommand: {sub}"))),
    }
}

fn read_public_key(argument: &str) -> Option<crypto::PublicKey> {
    if argument.starts_with("ed25519:") {
        return crypto::parse_public_key(argument);
    }
    let data = core::read_file_opt(Path::new(argument), 0)?;
    let text = String::from_utf8_lossy(&data);
    crypto::parse_public_key(text.trim())
}

fn access(arguments: &[String]) -> Result<u8> {
    let Some(sub) = arguments.first() else {
        return Err(Error::new("access requires a subcommand"));
    };
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    match sub.as_str() {
        "add" => {
            let mut role = 1u8;
            let mut key = String::new();
            let mut name = String::new();
            let mut index = 1;
            while index < arguments.len() {
                match arguments[index].as_str() {
                    "-role" => {
                        index += 1;
                        if index >= arguments.len() {
                            return Err(Error::new("-role requires read or write"));
                        }
                        role = match arguments[index].as_str() {
                            "write" => 2,
                            "read" => 1,
                            _ => return Err(Error::new("-role requires read or write")),
                        };
                    }
                    "-key" => {
                        index += 1;
                        if index >= arguments.len() {
                            return Err(Error::new("-key requires a public key"));
                        }
                        key = arguments[index].clone();
                    }
                    "-name" => {
                        index += 1;
                        if index >= arguments.len() {
                            return Err(Error::new("-name requires a value"));
                        }
                        name = arguments[index].clone();
                    }
                    value if core::is_flag(value) => {
                        return Err(Error::new(format!("unknown flag: {value}")));
                    }
                    value => {
                        if key.is_empty() {
                            key = value.to_string();
                        } else if name.is_empty() {
                            name = value.to_string();
                        }
                    }
                }
                index += 1;
            }
            let public_key =
                read_public_key(&key).ok_or_else(|| Error::new("invalid public key"))?;
            if !crypto::add_access(&root, role, &public_key, &name) {
                return Err(Error::new("cannot add access entry"));
            }
            output::info_prefix();
            println!("access granted");
            Ok(0)
        }
        "remove" | "rm" => {
            let mut fingerprint = String::new();
            let mut name = String::new();
            for argument in &arguments[1..] {
                if let Some(value) = argument.strip_prefix("-fingerprint:") {
                    fingerprint = value.to_string();
                } else if let Some(value) = argument.strip_prefix("-name:") {
                    name = value.to_string();
                } else if fingerprint.is_empty() {
                    fingerprint = argument.clone();
                } else {
                    name = argument.clone();
                }
            }
            if !crypto::remove_access(&root, &fingerprint, &name) {
                return Err(Error::new("no matching access entry"));
            }
            output::info_prefix();
            println!("access removed");
            Ok(0)
        }
        "anonymous" => {
            let value = arguments.get(1).map(|value| value.as_str()).unwrap_or("");
            let enabled = matches!(value, "on" | "true" | "yes");
            if !crypto::set_anonymous(&root, enabled) {
                return Err(Error::new("cannot write access file"));
            }
            Ok(0)
        }
        "list" | "ls" => {
            let access = crypto::load_access(&root);
            if !access.valid {
                return Err(Error::new("invalid access file"));
            }
            if access.anonymous_read {
                println!("anonymous read");
            }
            for entry in &access.entries {
                println!(
                    "allow {} {} {}",
                    if entry.role == 2 { "write" } else { "read" },
                    crypto::format_public_key(&entry.public_key),
                    entry.name
                );
            }
            Ok(0)
        }
        _ => Err(Error::new(format!("unknown access subcommand: {sub}"))),
    }
}

fn whoami(arguments: &[String]) -> Result<u8> {
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut autopin = false;
    let mut remote = String::new();
    for argument in arguments {
        if argument == "-autopin" {
            autopin = true;
        } else if core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if remote.is_empty() {
            remote = argument.clone();
        } else {
            return Err(Error::new("whoami accepts at most one remote"));
        }
    }
    if remote.is_empty() {
        remote = active_remote(&root);
    }
    let url = remote_url(&root, &remote).ok_or_else(|| Error::new("unknown remote"))?;
    let key = remote_key_name(&root, &remote);
    let repo_name = messages::url_repo_name(&url);
    let pin = core::repo_config_value(&root, &remote_key(&remote, "tls-pin")).unwrap_or_default();
    let mut client = Client::connect(&url, &key, &repo_name, &pin, autopin)?;
    remember_autopin(&root, &remote, &client)?;
    let (role, _) = client.whoami()?;
    println!("role: {}", messages::role_name(role));
    Ok(0)
}

fn resolve_git_remote(root: &Path) -> Option<String> {
    let names = crate::git::mirror_remote_list(root);
    if names.is_empty() {
        return None;
    }
    if let Some(configured) = core::repo_config_value(root, "git.mirror")
        && names.iter().any(|name| *name == configured)
    {
        return Some(configured);
    }
    if names.iter().any(|name| name == "origin") {
        return Some("origin".to_string());
    }
    if names.len() == 1 {
        return Some(names[0].clone());
    }
    None
}

pub fn git(arguments: &[String]) -> Result<u8> {
    let Some(sub) = arguments.first() else {
        return Err(Error::new("git requires a subcommand"));
    };
    match sub.as_str() {
        "import" => {
            let mut source = None;
            let mut remote = String::new();
            let mut remote_name = "o".to_string();
            let mut path = ".".to_string();
            for argument in &arguments[1..] {
                if let Some(value) = argument.strip_prefix("-source:") {
                    source = Some(value.to_string());
                } else if let Some(value) = argument.strip_prefix("-remote:") {
                    remote = value.to_string();
                } else if let Some(value) = argument.strip_prefix("-remote-name:") {
                    if value.is_empty() {
                        return Err(Error::new("-remote-name: requires a name"));
                    }
                    remote_name = value.to_string();
                } else if !core::is_flag(argument) {
                    path = argument.clone();
                }
            }
            let root = layout::discover(Path::new(&path))
                .map_err(|_| Error::new("not a veins repository"))?;
            if let Some(source) = source {
                let prepared = crate::git::prepare_mirror(&root, &source);
                if prepared != 0 {
                    return Err(Error::new("cannot prepare git mirror"));
                }
            }
            let status = crate::git::import(&root);
            if status != 0 {
                return Ok(1);
            }
            if !remote.is_empty() {
                crate::git::configure_remote(&root, &remote, &remote_name);
            }
            Ok(0)
        }
        "materialize" => {
            let path = arguments.get(1).cloned().unwrap_or_else(|| ".".to_string());
            let root = layout::discover(Path::new(&path))
                .map_err(|_| Error::new("not a veins repository"))?;
            Ok(crate::git::materialize(&root) as u8)
        }
        "export" => {
            let path = arguments.get(1).cloned().unwrap_or_else(|| ".".to_string());
            let root = layout::discover(Path::new(&path))
                .map_err(|_| Error::new("not a veins repository"))?;
            Ok(crate::git::export(&root) as u8)
        }
        "fetch" => {
            let mut remote = "origin".to_string();
            let mut path = ".".to_string();
            let mut have_remote = false;
            for argument in &arguments[1..] {
                if core::is_flag(argument) {
                    return Err(Error::new(format!("unknown flag: {argument}")));
                }
                if !have_remote {
                    remote = argument.clone();
                    have_remote = true;
                } else {
                    path = argument.clone();
                }
            }
            let root = layout::discover(Path::new(&path))
                .map_err(|_| Error::new("not a veins repository"))?;
            Ok(crate::git::fetch(&root, &remote) as u8)
        }
        "remote" => {
            let sub = arguments.get(1).map(|value| value.as_str()).unwrap_or("");
            let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
            match sub {
                "add" => {
                    let name = arguments.get(2).cloned().unwrap_or_default();
                    let url = arguments.get(3).cloned().unwrap_or_default();
                    if name.is_empty() || url.is_empty() {
                        return Err(Error::new(
                            "git remote add requires a name and URL: vn git remote add <name> <url>",
                        ));
                    }
                    Ok(crate::git::mirror_remote(&root, "add", &name, &url) as u8)
                }
                "remove" | "rm" => {
                    let name = arguments.get(2).cloned().unwrap_or_default();
                    if name.is_empty() {
                        return Err(Error::new(
                            "git remote remove requires a name: vn git remote remove <name>",
                        ));
                    }
                    Ok(crate::git::mirror_remote(&root, "remove", &name, "") as u8)
                }
                "list" | "ls" => {
                    for name in crate::git::mirror_remote_list(&root) {
                        let url = crate::git::mirror_remote_url(&root, &name);
                        println!("{name}\t{url}");
                    }
                    Ok(0)
                }
                _ => Err(Error::new("unknown git remote subcommand")),
            }
        }
        "mirror" => {
            let action = arguments.get(1).map(|value| value.as_str()).unwrap_or("");
            if action.is_empty() || matches!(action, "help" | "-h" | "-help") {
                print!("{}", super::info::git_mirror_usage_text());
                return Ok(if action.is_empty() { 1 } else { 0 });
            }
            let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
            let force = !arguments.iter().any(|argument| argument == "-no-force");
            let prune = arguments.iter().any(|argument| argument == "-prune");
            let dry_run = arguments.iter().any(|argument| argument == "-dry-run");
            let strict = arguments.iter().any(|argument| argument == "-strict");
            let options = crate::git::MirrorOptions {
                force,
                prune,
                strict,
                dry_run,
            };
            match action {
                "list" | "ls" => {
                    let names = crate::git::mirror_remote_list(&root);
                    if names.is_empty() {
                        output::info_prefix();
                        println!("no git remotes configured");
                        return Ok(0);
                    }
                    let default = resolve_git_remote(&root);
                    println!("NAME\tURL\tDEFAULT");
                    for name in names {
                        let url = crate::git::mirror_remote_url(&root, &name);
                        let marker = if default.as_deref() == Some(name.as_str()) {
                            "*"
                        } else {
                            ""
                        };
                        println!("{name}\t{url}\t{marker}");
                    }
                    return Ok(0);
                }
                "push" | "psh" => {
                    let remote = arguments
                        .iter()
                        .skip(2)
                        .find(|argument| !core::is_flag(argument))
                        .cloned()
                        .or_else(|| resolve_git_remote(&root))
                        .ok_or_else(|| {
                            Error::new("multiple git remotes; specify one or set git.mirror")
                        })?;
                    let status = crate::git::mirror_push(&root, &remote, &options);
                    Ok(status as u8)
                }
                "pt" | "tag" => {
                    let tag = arguments.get(2).cloned().unwrap_or_default();
                    let remote = arguments
                        .get(3)
                        .cloned()
                        .or_else(|| resolve_git_remote(&root))
                        .ok_or_else(|| {
                            Error::new("multiple git remotes; specify one or set git.mirror")
                        })?;
                    let mut store = Store::open(&root)?;
                    let view = ops::current_view(&root, &mut store)?.unwrap_or_default();
                    if ops::find_tag(&view, tag.as_bytes()).is_none() {
                        return Err(Error::new(format!("unknown tag: {tag}")));
                    }
                    let status = crate::git::mirror_tag(&root, &remote, &tag, &options);
                    Ok(status as u8)
                }
                other => {
                    output::error_prefix();
                    println!("unknown git mirror subcommand: {other}");
                    print!("{}", super::info::git_mirror_usage_text());
                    Ok(1)
                }
            }
        }
        "push" | "psh" => {
            let remote = arguments
                .get(1)
                .cloned()
                .unwrap_or_else(|| "origin".to_string());
            let bookmark = arguments
                .get(2)
                .cloned()
                .unwrap_or_else(|| "master".to_string());
            let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
            Ok(crate::git::push(&root, &remote, &bookmark) as u8)
        }
        _ => Err(Error::new(format!("unknown git subcommand: {sub}"))),
    }
}
