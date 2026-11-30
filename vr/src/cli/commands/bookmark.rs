use std::path::Path;

use crate::cli::args;
use crate::error::{Error, Result};
use crate::object::view::Bookmark;
use crate::store::Txn;
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::snapshot;

pub fn run(arguments: &[String]) -> Result<u8> {
    let Some(subcommand) = arguments.first() else {
        return Err(Error::new("bmk requires a subcommand"));
    };
    let rest = &arguments[1..];
    match subcommand.as_str() {
        "set" | "mv" => set(rest),
        "ls" => list(rest),
        "rm" => remove(rest),
        _ => Err(Error::new(format!("unknown bmk subcommand: {subcommand}"))),
    }
}

fn valid_bookmark_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let bytes = name.as_bytes();
    if bytes[0] == b'-' || bytes[0] == b'/' || bytes[0] == b'.' {
        return false;
    }
    if bytes[bytes.len() - 1] == b'/' || bytes[bytes.len() - 1] == b'.' {
        return false;
    }
    for byte in bytes {
        if *byte == 0 || *byte == b' ' || *byte < 32 || *byte == 127 {
            return false;
        }
        if matches!(*byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\') {
            return false;
        }
    }
    if name.contains("..") || name.contains("@{") || name.contains("//") {
        return false;
    }
    if name == "@" || name.ends_with(".lock") {
        return false;
    }
    true
}

fn set(arguments: &[String]) -> Result<u8> {
    let mut name = String::new();
    let mut revision = String::new();
    let mut end_flags = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && (argument == "-r" || argument == "-rev") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a revision")));
            }
            revision = arguments[index].clone();
        } else if !end_flags && args::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if name.is_empty() {
            name = argument.clone();
        } else if revision.is_empty() {
            revision = argument.clone();
        } else {
            return Err(Error::new("bmk set accepts a name and one revision"));
        }
        index += 1;
    }
    if name.is_empty() {
        return Err(Error::new("bmk set requires a name"));
    }
    if !valid_bookmark_name(&name) {
        return Err(Error::new(format!("invalid bookmark name: {name}")));
    }

    let root = layout::discover(Path::new("."))?;
    let mut store = Store::open(&root)?;
    snapshot::run_with(&root, &mut store)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let target = graph::resolve_revision(&mut store, txn.view(), &revision)?
        .ok_or_else(|| Error::new(format!("unknown revision: {revision}")))?;

    let mut changed = true;
    match ops::find_bookmark(txn.view(), name.as_bytes()) {
        Some(existing) => {
            let bookmark = &mut txn.view_mut().bookmarks[existing];
            if ops::bookmark_points_at(bookmark, target) {
                changed = false;
            } else {
                bookmark.targets.adds = vec![Some(target)];
                bookmark.targets.removes.clear();
            }
        }
        None => {
            txn.view_mut().bookmarks.push(Bookmark {
                name: name.as_bytes().to_vec(),
                targets: crate::object::view::TargetSet {
                    adds: vec![Some(target)],
                    removes: Vec::new(),
                },
            });
        }
    }

    if !changed {
        crate::cli::output::info_prefix();
        println!("bookmark {name} is already at {}", target.short());
        return Ok(0);
    }
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("bookmark set {name}"))?;
    crate::cli::output::info_prefix();
    println!("bookmark {name} set to {}", target.short());
    Ok(0)
}

fn list(arguments: &[String]) -> Result<u8> {
    let mut column_titles = true;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && argument == "-no-col-titles" {
            column_titles = false;
        } else if !end_flags && args::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            return Err(Error::new("bmk ls takes no operands"));
        }
    }

    let root = layout::discover(Path::new("."))?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let working_copy = ops::working_copy_id(&view);
    let mut name_width = 8;
    for bookmark in &view.bookmarks {
        name_width = name_width.max(bookmark.name.len());
    }
    if column_titles {
        println!(
            "{:<name_width$}  {:<12}  {:<8}  Target",
            "Bookmark",
            "Commit",
            "Change",
            name_width = name_width
        );
    }
    for bookmark in &view.bookmarks {
        let name = String::from_utf8_lossy(&bookmark.name);
        let Some(target) = bookmark.targets.adds.first().copied().flatten() else {
            println!(
                "{:<name_width$}  {:<12}  {:<8}  (missing)",
                name,
                "<missing>",
                "",
                name_width = name_width
            );
            continue;
        };
        let change = match graph::load_commit(&mut store, target)? {
            Some(commit) => graph::base32_encode(commit.change_id)[..8].to_string(),
            None => String::new(),
        };
        let marker = if working_copy == Some(target) {
            "@"
        } else {
            ""
        };
        println!(
            "{:<name_width$}  {:<12}  {:<8}  {marker}",
            name,
            target.short(),
            change,
            name_width = name_width
        );
    }
    if view.bookmarks.is_empty() {
        crate::cli::output::info_prefix();
        println!("no bookmarks");
    }
    Ok(0)
}

fn remove(arguments: &[String]) -> Result<u8> {
    let mut name = String::new();
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && args::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if !name.is_empty() {
            return Err(Error::new("bmk rm accepts exactly one name"));
        } else {
            name = argument.clone();
        }
    }
    if name.is_empty() {
        return Err(Error::new("bmk rm requires a name"));
    }
    let root = layout::discover(Path::new("."))?;
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let Some(existing) = ops::find_bookmark(txn.view(), name.as_bytes()) else {
        return Err(Error::new(format!("no such bookmark: {name}")));
    };
    txn.view_mut().bookmarks.remove(existing);
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("bookmark delete {name}"))?;
    crate::cli::output::info_prefix();
    println!("deleted bookmark {name}");
    Ok(0)
}
