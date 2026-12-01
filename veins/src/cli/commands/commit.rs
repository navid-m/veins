use std::path::Path;

use crate::cli::args;
use crate::error::{Error, Result};
use crate::identity;
use crate::object::TYPE_COMMIT;
use crate::object::commit::{self, Commit};
use crate::object::id::Id;
use crate::store::Txn;
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::snapshot;

enum Outcome {
    Nothing,
    Described,
}

pub fn run(arguments: &[String]) -> Result<u8> {
    let parts = args::parse_message(arguments, 0)?;
    if args::message_is_blank(&parts) {
        return Err(Error::new("commit requires a non-empty message (-message)"));
    }
    let message = args::join(&parts);
    let root = layout::discover(Path::new("."))?;
    let mut store = Store::open(&root)?;

    if matches!(
        describe(&root, &mut store, &message, true)?,
        Outcome::Nothing
    ) {
        return Ok(0);
    }
    create_empty(&root, &mut store)?;
    Ok(0)
}

fn describe(
    root: &Path,
    store: &mut Store,
    message: &str,
    require_changes: bool,
) -> Result<Outcome> {
    snapshot::run_with(root, store)?;
    let mut txn = Txn::begin(root, store)?;
    let working_copy =
        ops::working_copy_id(txn.view()).ok_or_else(|| Error::new("no working-copy commit"))?;
    let loaded = graph::load_commit(store, working_copy)?
        .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
    let changed = graph::has_changes(store, &loaded)?;
    let same_message = loaded.message == message.as_bytes();
    if !changed && (require_changes || same_message) {
        if require_changes {
            crate::cli::output::info_prefix();
            println!("nothing to commit, working copy clean");
        }
        return Ok(Outcome::Nothing);
    }

    let signature = identity::signature(root);
    let mut updated = loaded;
    updated.committer = signature;
    updated.message = message.as_bytes().to_vec();
    let encoded = commit::encode(&updated);
    let new_id = txn.add_object(TYPE_COMMIT, encoded);
    ops::remove_head(txn.view_mut(), working_copy);
    ops::move_bookmarks(txn.view_mut(), working_copy, new_id);
    ops::move_tags(txn.view_mut(), working_copy, new_id);
    ops::set_workspace(txn.view_mut(), new_id);
    ops::rebuild_heads(txn.view_mut());
    txn.finish("describe")?;
    store.refresh()?;
    mark_native(root, new_id)?;
    Ok(Outcome::Described)
}

fn create_empty(root: &Path, store: &mut Store) -> Result<()> {
    let mut txn = Txn::begin(root, store)?;
    let working_copy =
        ops::working_copy_id(txn.view()).ok_or_else(|| Error::new("no working-copy commit"))?;
    let loaded = graph::load_commit(store, working_copy)?
        .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
    let signature = identity::signature(root);
    let new_commit = Commit {
        version: 1,
        parents: vec![working_copy],
        root_tree: loaded.root_tree,
        change_id: identity::random_change_id(),
        author: signature.clone(),
        committer: signature,
        message: Vec::new(),
        renames_state: commit::RENAMES_RECORDED,
        renames: Vec::new(),
        extra: Vec::new(),
    };
    let encoded = commit::encode(&new_commit);
    let new_id = txn.add_object(TYPE_COMMIT, encoded);
    ops::remove_head(txn.view_mut(), working_copy);
    ops::set_workspace(txn.view_mut(), new_id);
    ops::rebuild_heads(txn.view_mut());
    txn.finish("new")?;
    mark_native(root, new_id)?;
    Ok(())
}

fn mark_native(root: &Path, id: Id) -> Result<()> {
    let path = layout::git_map_dir(root).join("native");
    layout::append_file(&path, format!("{}\n", id.to_hex()).as_bytes())
}
