use std::path::Path;

use crate::cli::args;
use crate::cli::output;
use crate::core;
use crate::error::{Error, Result};
use crate::identity;
use crate::object::TYPE_COMMIT;
use crate::object::commit;
use crate::store::Txn;
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::{checkout, snapshot};

pub fn run(arguments: &[String]) -> Result<u8> {
    let mut revision = String::new();
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && args::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if revision.is_empty() {
            revision = argument.clone();
        } else {
            return Err(Error::new("revert accepts one revision"));
        }
    }
    if revision.is_empty() {
        return Err(Error::new("revert requires a revision"));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    snapshot::run_tracked_with(&root, &mut store)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let working_copy =
        ops::working_copy_id(txn.view()).ok_or_else(|| Error::new("no working-copy commit"))?;
    let target = graph::resolve_revision(&mut store, txn.view(), &revision)?
        .ok_or_else(|| Error::new(format!("unknown revision: {revision}")))?;
    let old_commit = graph::load_commit(&mut store, working_copy)?
        .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
    let target_commit = graph::load_commit(&mut store, target)?
        .ok_or_else(|| Error::new("cannot read revision"))?;
    if old_commit.root_tree == target_commit.root_tree {
        output::info_prefix();
        println!("nothing to revert");
        return Ok(0);
    }
    let mut updated = old_commit.clone();
    updated.root_tree = target_commit.root_tree;
    updated.committer = identity::signature(&root);
    updated.renames_state = commit::RENAMES_RECORDED;
    updated.renames.clear();
    let new_id = txn.add_object(TYPE_COMMIT, commit::encode(&updated));
    ops::remove_head(txn.view_mut(), working_copy);
    ops::move_bookmarks(txn.view_mut(), working_copy, new_id);
    ops::move_tags(txn.view_mut(), working_copy, new_id);
    if let Some(current) = core::current_bookmark_name(&root)
        && ops::find_bookmark(txn.view(), current.as_bytes()).is_some()
    {
        ops::set_bookmark_target(txn.view_mut(), current.as_bytes(), new_id);
    }
    ops::set_workspace(txn.view_mut(), new_id);
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("revert {revision}"))?;
    store.refresh()?;
    mark_native(&root, new_id);
    checkout::materialize(
        &root,
        &mut store,
        Some(old_commit.root_tree),
        target_commit.root_tree,
    )?;
    output::info_prefix();
    println!("reverted working copy to {revision}");
    Ok(0)
}

fn mark_native(root: &Path, id: crate::object::id::Id) {
    let path = layout::git_map_dir(root).join("native");
    core::append_file(&path, format!("{}\n", id.to_hex()).as_bytes());
}
