use crate::error::{Error, Result};
use crate::object::commit::Commit;
use crate::object::id::Id;
use crate::object::view::View;
use crate::store::graph;
use crate::store::ops;
use crate::store::reader::Store;

fn describe_hint(action: &str) -> String {
    format!(
        "working-copy change has no message; run 'vn describe -message <message>' before {action}"
    )
}

fn tagged_hint(action: &str) -> String {
    format!(
        "working-copy change is tagged but has no message; run 'vn describe -message <message>' before {action}"
    )
}

pub fn parent_for_new_change(
    store: &mut Store,
    view: &View,
    commit: &Commit,
    working_copy: Id,
    action: &str,
) -> Result<Id> {
    if !commit.message_is_blank() {
        return Ok(working_copy);
    }
    if graph::has_changes(store, commit)? {
        return Err(Error::new(describe_hint(action)));
    }
    if !ops::tag_names(view, working_copy).is_empty() {
        return Err(Error::new(tagged_hint(action)));
    }
    match commit.parents.as_slice() {
        [parent] => Ok(*parent),
        _ => Err(Error::new(describe_hint(action))),
    }
}

pub fn reference_target(
    store: &mut Store,
    commit: &Commit,
    working_copy: Id,
    _action: &str,
) -> Result<Id> {
    if !commit.message_is_blank() || graph::has_changes(store, commit)? {
        return Ok(working_copy);
    }
    match commit.parents.as_slice() {
        [parent] => Ok(*parent),
        _ => Ok(working_copy),
    }
}

pub fn tag_target(
    store: &mut Store,
    commit: &Commit,
    working_copy: Id,
    action: &str,
) -> Result<Id> {
    if !commit.message_is_blank() {
        return Ok(working_copy);
    }
    if graph::has_changes(store, commit)? {
        return Err(Error::new(describe_hint(action)));
    }
    match commit.parents.as_slice() {
        [parent] => Ok(*parent),
        [] => Ok(working_copy),
        _ => Err(Error::new(describe_hint(action))),
    }
}

pub fn prepare_abandon(
    store: &mut Store,
    view: &mut View,
    commit: &Commit,
    working_copy: Id,
    action: &str,
) -> Result<()> {
    if !commit.message_is_blank() {
        return Ok(());
    }
    if !ops::tag_names(view, working_copy).is_empty() {
        return Err(Error::new(tagged_hint(action)));
    }
    if ops::bookmark_names(view, working_copy).is_empty() {
        return Ok(());
    }
    if graph::has_changes(store, commit)? {
        return Err(Error::new(describe_hint(action)));
    }
    match commit.parents.as_slice() {
        [parent] => {
            ops::move_bookmarks(view, working_copy, *parent);
            Ok(())
        }
        _ => Err(Error::new(describe_hint(action))),
    }
}
