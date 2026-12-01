use std::path::Path;

use crate::error::{Error, Result};
use crate::object::tree::{KIND_CONFLICT, KIND_MISSING};
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::snapshot;

pub fn run() -> Result<u8> {
    let root = layout::discover(Path::new("."))?;
    let mut store = Store::open(&root)?;
    let view = ops::current_view(&root, &mut store)?;
    let working_copy = view.as_ref().and_then(ops::working_copy_id);
    let old_tree = match working_copy {
        Some(id) => {
            let commit = graph::load_commit(&mut store, id)?
                .ok_or_else(|| Error::new("no operation state"))?;
            match commit.parents.first() {
                Some(parent) => {
                    graph::load_commit(&mut store, *parent)?.map(|parent| parent.root_tree)
                }
                None => None,
            }
        }
        None => None,
    };
    let scan = snapshot::scan_working_copy(&root, &mut store)?;
    let old_entries = match old_tree {
        Some(tree) => graph::flatten(&mut store, tree)?,
        None => Vec::new(),
    };
    let changes = graph::compare_flat(&old_entries, &scan.entries);
    let empty = changes.is_empty();
    let mut conflicts = 0usize;
    for change in changes {
        let path = String::from_utf8_lossy(&change.path);
        if change.old_kind == KIND_MISSING {
            println!("A {path}");
        } else if change.new_kind == KIND_MISSING {
            println!("D {path}");
        } else if change.new_kind == KIND_CONFLICT {
            println!("C {path}");
            conflicts += 1;
        } else {
            println!("M {path}");
        }
    }
    if empty {
        crate::cli::output::info_prefix();
        println!("working copy clean");
    }
    if conflicts > 0 {
        println!("{conflicts} conflict(s)");
    }
    Ok(0)
}
