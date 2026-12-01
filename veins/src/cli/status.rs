use std::collections::{HashMap, HashSet};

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

fn change_status(change: &graph::TreeChange) -> (&'static str, &'static str) {
    if change.old_kind == tree::KIND_MISSING {
        ("A", "92")
    } else if change.new_kind == tree::KIND_MISSING {
        ("D", "31")
    } else if change.new_kind == KIND_CONFLICT {
        ("C", "91")
    } else {
        ("M", "36")
    }
}

fn print_porcelain(changes: &[graph::TreeChange], renames: &[crate::object::commit::Rename]) {
    let mut index_by_path = HashMap::new();
    for (index, change) in changes.iter().enumerate() {
        index_by_path.insert(change.path.as_slice(), index);
    }

    enum Line {
        Rename {
            from: String,
            to: String,
        },
        Change {
            status: &'static str,
            code: &'static str,
            path: String,
        },
    }

    let mut consumed = vec![false; changes.len()];
    let mut lines: Vec<(String, Line)> = Vec::new();
    for rename in renames {
        if rename.parent_index != 0 || rename.from_path == rename.to_path {
            continue;
        }
        let (Some(&from_index), Some(&to_index)) = (
            index_by_path.get(rename.from_path.as_slice()),
            index_by_path.get(rename.to_path.as_slice()),
        ) else {
            continue;
        };
        if consumed[from_index] || consumed[to_index] {
            continue;
        }
        let from = &changes[from_index];
        let to = &changes[to_index];
        // Collapse only a real deletion and a real addition. If a new file
        // occupies the old path, the rename no longer explains every change.
        if from.old_kind == tree::KIND_MISSING
            || from.new_kind != tree::KIND_MISSING
            || to.old_kind != tree::KIND_MISSING
        {
            continue;
        }
        consumed[from_index] = true;
        consumed[to_index] = true;
        let from_path = String::from_utf8_lossy(&rename.from_path).into_owned();
        let to_path = String::from_utf8_lossy(&rename.to_path).into_owned();
        lines.push((
            to_path.clone(),
            Line::Rename {
                from: from_path,
                to: to_path,
            },
        ));
    }

    for (index, change) in changes.iter().enumerate() {
        if consumed[index] {
            continue;
        }
        let (status, code) = change_status(change);
        let path = String::from_utf8_lossy(&change.path).into_owned();
        lines.push((path.clone(), Line::Change { status, code, path }));
    }

    lines.sort_by(|left, right| left.0.cmp(&right.0));
    for (_, line) in lines {
        match line {
            Line::Rename { from, to } => {
                output::print_styled("92", "R");
                println!(" {from} -> {to}");
            }
            Line::Change { status, code, path } => {
                output::print_styled(code, status);
                println!(" {path}");
            }
        }
    }
}

pub fn run(arguments: &[String]) -> Result<u8> {
    let mut table = false;
    let mut porcelain = false;
    for argument in arguments {
        if argument == "-t" || argument == "--table" {
            table = true;
        } else if matches!(argument.as_str(), "-p" | "-porcelain" | "--porcelain") {
            porcelain = true;
        } else if args::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            return Err(Error::new("stat takes no paths"));
        }
    }
    if table && porcelain {
        return Err(Error::new("stat cannot combine -t and -p"));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let cwd = pathspec::cwd_relative(&root).unwrap_or_default();
    let mut store = Store::open(&root)?;
    let view = ops::current_view(&root, &mut store)?;
    if !porcelain {
        match (&view, core::current_bookmark_name(&root)) {
            (Some(view), Some(name)) if ops::find_bookmark(view, name.as_bytes()).is_some() => {
                output::info_prefix();
                println!("branch {name}");
            }
            _ => {
                output::info_prefix();
                println!("branch (detached)");
            }
        }
    }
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
    if porcelain {
        print_porcelain(&changes, &scan.renames);
        return Ok(0);
    }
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
        let (status, code) = change_status(change);
        if change.new_kind == KIND_CONFLICT {
            conflicts += 1;
        }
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
    if let Some(working_copy) = working_copy
        && let Some(working_commit) = graph::load_commit(&mut store, working_copy)?
    {
        let mut stack = working_commit.parents;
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
    }
    Ok(0)
}
