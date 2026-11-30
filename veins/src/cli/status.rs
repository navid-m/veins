use std::collections::HashSet;

use crate::cli::args;
use crate::core;
use crate::error::{Error, Result};
use crate::object::tree::{self, KIND_CONFLICT};
use crate::store::graph;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::pathspec;
use crate::worktree::snapshot;

use super::output;

fn kind_name(kind: u8) -> &'static str {
    match kind {
        tree::KIND_FILE => "file",
        tree::KIND_EXECUTABLE => "executable",
        tree::KIND_SYMLINK => "symlink",
        tree::KIND_CONFLICT => "conflict",
        tree::KIND_SUBMODULE => "submodule",
        _ => "missing",
    }
}

pub fn run(arguments: &[String]) -> Result<u8> {
    let mut table = false;
    for argument in arguments {
        if argument == "-t" || argument == "--table" {
            table = true;
        } else if args::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            return Err(Error::new("stat takes no paths"));
        }
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let cwd = pathspec::cwd_relative(&root).unwrap_or_default();
    let mut store = Store::open(&root)?;
    snapshot::run_with(&root, &mut store)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    match core::current_bookmark_name(&root) {
        Some(name) if ops::find_bookmark(&view, name.as_bytes()).is_some() => {
            output::info_prefix();
            println!("branch {name}");
        }
        _ => {
            output::info_prefix();
            println!("branch (detached)");
        }
    }
    let Some(working_copy) = ops::working_copy_id(&view) else {
        output::info_prefix();
        println!("working copy clean");
        return Ok(0);
    };
    let commit = graph::load_commit(&mut store, working_copy)?
        .ok_or_else(|| Error::new("no operation state"))?;
    let old_tree = match commit.parents.first() {
        Some(parent) => graph::load_commit(&mut store, *parent)?.map(|parent| parent.root_tree),
        None => None,
    };
    let changes = if old_tree == Some(commit.root_tree) {
        Vec::new()
    } else {
        graph::compare_trees(&mut store, old_tree, Some(commit.root_tree))?
    };
    if !changes.is_empty() {
        println!();
    }
    if table && !changes.is_empty() {
        print!("STATUS  KIND");
        for _ in 4..10 {
            print!(" ");
        }
        println!("  PATH");
    }
    let mut conflicts = 0usize;
    for change in &changes {
        let path = output::status_path(&change.path, &cwd);
        let (status, code) = if change.old_kind == tree::KIND_MISSING {
            ("A", "92")
        } else if change.new_kind == tree::KIND_MISSING {
            ("D", "31")
        } else if change.new_kind == KIND_CONFLICT {
            conflicts += 1;
            ("C", "91")
        } else {
            ("M", "36")
        };
        if table {
            output::print_styled(code, status);
            for _ in status.len()..6 {
                print!(" ");
            }
            print!("  ");
            let kind = kind_name(if change.new_kind == tree::KIND_MISSING {
                change.old_kind
            } else {
                change.new_kind
            });
            print!("{}", output::dim(kind));
            for _ in kind.len()..10 {
                print!(" ");
            }
            println!("  {path}");
        } else {
            output::print_styled(code, status);
            println!(" {path}");
        }
    }
    if changes.is_empty() {
        output::info_prefix();
        println!("working copy clean");
    }
    if conflicts > 0 {
        println!("{conflicts} conflict(s)");
    }
    let mut stack = vec![working_copy];
    let mut seen = HashSet::new();
    let mut conflicted_commits = 0usize;
    let mut conflict_cache = std::collections::HashMap::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(commit) = graph::load_commit(&mut store, id)? else {
            continue;
        };
        if graph::tree_conflicted_with(&mut store, commit.root_tree, &mut conflict_cache)? {
            conflicted_commits += 1;
        }
        stack.extend(commit.parents);
    }
    if conflicted_commits > 0 {
        println!("{conflicted_commits} conflicted commit(s) in ancestry");
    }
    Ok(0)
}
