use std::path::Path;

use crate::core;
use crate::error::{Error, Result};
use crate::object::view::{Bookmark, TagRef};
use crate::store::Txn;
use crate::store::graph;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::snapshot;

use super::output;

fn valid_ref_name(name: &str) -> bool {
    if name.is_empty() || name.len() > crate::object::MAX_NAME_LEN {
        return false;
    }
    let bytes = name.as_bytes();
    if matches!(bytes[0], b'-' | b'/' | b'.') || matches!(bytes[bytes.len() - 1], b'/' | b'.') {
        return false;
    }
    for byte in bytes {
        if *byte == 0
            || *byte == b' '
            || *byte < 32
            || *byte == 127
            || matches!(*byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        {
            return false;
        }
    }
    !name.contains("..")
        && !name.contains("@{")
        && !name.contains("//")
        && name != "@"
        && !name.ends_with(".lock")
}

fn short(id: crate::object::id::Id) -> String {
    id.short()
}

pub fn bookmark(arguments: &[String]) -> Result<u8> {
    let Some(sub) = arguments.first() else {
        bookmark_usage();
        return Ok(1);
    };
    match sub.as_str() {
        "set" | "mv" => bookmark_set(&arguments[1..]),
        "rename" | "move" => bookmark_rename(&arguments[1..]),
        "ls" => bookmark_list(&arguments[1..]),
        "rm" => bookmark_remove(&arguments[1..]),
        "help" | "-h" => {
            bookmark_usage();
            Ok(0)
        }
        _ => {
            output::error_prefix();
            println!("unknown bmk subcommand: {sub}");
            bookmark_usage();
            Ok(1)
        }
    }
}

fn bookmark_usage() {
    println!("usage: vn bmk <set|mv|rename|ls|rm> ...");
    println!();
    println!("manage named, movable pointers to commits (branches)");
    println!();
    println!("subcommands:");
    println!("  set <name> [-rev <rev>]   create or move a bookmark (default: @)");
    println!("  mv <name> [-rev <rev>]    alias of set");
    println!("  rename [<old>] <new>      rename a bookmark (default: current)");
    println!("  ls [-no-col-titles]       list bookmarks (* marks the current one)");
    println!("  rm <name> [-push]         delete a bookmark, and from the remote with -push");
    println!();
    println!("examples:");
    println!("  vn bmk rename main trunk");
    println!("  vn bmk rename trunk");
}

fn bookmark_rename(arguments: &[String]) -> Result<u8> {
    let mut names = Vec::new();
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            names.push(argument.clone());
        }
    }
    if names.is_empty() || names.len() > 2 {
        return Err(Error::new("bmk rename requires [<old>] <new>"));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let (old, new) = if names.len() == 1 {
        let current =
            core::current_bookmark_name(&root).ok_or_else(|| Error::new("no current bookmark"))?;
        (current, names[0].clone())
    } else {
        (names[0].clone(), names[1].clone())
    };
    if !valid_ref_name(&new) {
        return Err(Error::new(format!("invalid bookmark name: {new}")));
    }
    if old == new {
        output::info_prefix();
        println!("bookmark {old} is already named that");
        return Ok(0);
    }
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let Some(index) = ops::find_bookmark(txn.view(), old.as_bytes()) else {
        return Err(Error::new(format!("no such bookmark: {old}")));
    };
    if ops::find_bookmark(txn.view(), new.as_bytes()).is_some() {
        return Err(Error::new(format!("bookmark already exists: {new}")));
    }
    let mut bookmark = txn.view_mut().bookmarks.remove(index);
    bookmark.name = new.as_bytes().to_vec();
    txn.view_mut().bookmarks.push(bookmark);
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("bookmark rename {old} {new}"))?;
    if core::current_bookmark_name(&root).is_some_and(|current| current == old) {
        core::set_current_bookmark(&root, &new);
    }
    output::info_prefix();
    println!("renamed bookmark {old} to {new}");
    Ok(0)
}

fn bookmark_set(arguments: &[String]) -> Result<u8> {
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
        } else if !end_flags && core::is_flag(argument) {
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
    if !valid_ref_name(&name) {
        return Err(Error::new(format!("invalid bookmark name: {name}")));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    snapshot::run_with(&root, &mut store)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let mut target =
        graph::resolve_revision(&mut store, txn.view(), &revision)?.ok_or_else(|| {
            Error::new(if revision.is_empty() {
                "no working-copy commit"
            } else {
                "unknown revision"
            })
        })?;
    if let Some(working_copy) = ops::working_copy_id(txn.view())
        && target == working_copy
    {
        let commit = graph::load_commit(&mut store, working_copy)?
            .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
        target = crate::store::guard::reference_target(
            &mut store,
            &commit,
            working_copy,
            "pointing a bookmark at the working copy",
        )?;
    }
    let mut changed = true;
    if let Some(existing) = ops::find_bookmark(txn.view(), name.as_bytes()) {
        let bookmark = &mut txn.view_mut().bookmarks[existing];
        if bookmark.targets.adds == vec![Some(target)] {
            changed = false;
        } else {
            bookmark.targets.adds = vec![Some(target)];
            bookmark.targets.removes.clear();
        }
    } else {
        txn.view_mut().bookmarks.push(Bookmark {
            name: name.as_bytes().to_vec(),
            targets: crate::object::view::TargetSet {
                adds: vec![Some(target)],
                removes: Vec::new(),
            },
        });
    }
    if !changed {
        core::set_current_bookmark(&root, &name);
        output::info_prefix();
        println!("bookmark {name} is already at {}", short(target));
        return Ok(0);
    }
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("bookmark set {name}"))?;
    core::set_current_bookmark(&root, &name);
    output::info_prefix();
    println!("bookmark {name} set to {}", short(target));
    Ok(0)
}

fn bookmark_remove(arguments: &[String]) -> Result<u8> {
    let mut name = String::new();
    let mut push = false;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && argument == "-push" {
            push = true;
        } else if !end_flags && core::is_flag(argument) {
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
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let Some(index) = ops::find_bookmark(txn.view(), name.as_bytes()) else {
        return Err(Error::new(format!("no such bookmark: {name}")));
    };
    if push {
        super::net_cmd::delete_remote_ref(&root, &name, false)?;
    }
    txn.view_mut().bookmarks.remove(index);
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("bookmark delete {name}"))?;
    if core::current_bookmark_name(&root).is_some_and(|current| current == name) {
        core::clear_current_bookmark(&root);
    }
    output::info_prefix();
    println!("deleted bookmark {name}");
    Ok(0)
}

fn print_bookmark_name(name: &str, current: bool, width: usize) {
    print!("{name}");
    if current {
        print!("{}", output::red("*"));
    }
    let used = name.chars().count() + usize::from(current);
    for _ in used..width {
        print!(" ");
    }
}

fn bookmark_list(arguments: &[String]) -> Result<u8> {
    let mut titles = true;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && argument == "-no-col-titles" {
            titles = false;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            return Err(Error::new("bmk ls takes no operands"));
        }
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let current = core::current_bookmark_name(&root);
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let working_copy = ops::working_copy_id(&view);
    let mut name_width = 8;
    for bookmark in &view.bookmarks {
        let name = String::from_utf8_lossy(&bookmark.name);
        let marker = usize::from(current.as_deref() == Some(name.as_ref()));
        name_width = name_width.max(name.chars().count() + marker);
    }
    if titles {
        output::print_cell("Bookmark", name_width);
        print!("  ");
        output::print_cell("Commit", 12);
        print!("  ");
        output::print_cell("Change", 8);
        println!("  Target");
    }
    for bookmark in &view.bookmarks {
        let name = String::from_utf8_lossy(&bookmark.name);
        let is_current = current.as_deref() == Some(name.as_ref());
        print_bookmark_name(&name, is_current, name_width);
        print!("  ");
        let Some(target) = bookmark.targets.adds.first().copied().flatten() else {
            output::print_cell("<missing>", 12);
            print!("  ");
            output::print_cell("", 8);
            println!("  (missing)");
            continue;
        };
        output::print_cell(&short(target), 12);
        print!("  ");
        let change = graph::load_commit(&mut store, target)?
            .map(|commit| graph::base32_encode(commit.change_id))
            .unwrap_or_default();
        output::print_cell(&change[..change.len().min(8)], 8);
        print!("  ");
        if working_copy == Some(target) {
            print!("@");
        }
        if bookmark.targets.adds.len() > 1 {
            if working_copy == Some(target) {
                print!(" ");
            }
            print!("(conflicted)");
        }
        println!();
    }
    if view.bookmarks.is_empty() {
        output::info_prefix();
        println!("no bookmarks");
    }
    Ok(0)
}

pub fn tag(arguments: &[String]) -> Result<u8> {
    let Some(sub) = arguments.first() else {
        tag_usage();
        return Ok(1);
    };
    match sub.as_str() {
        "set" => tag_set(&arguments[1..]),
        "ls" | "list" => tag_list(&arguments[1..]),
        "rm" | "remove" => tag_remove(&arguments[1..]),
        "latest" => tag_latest(&arguments[1..]),
        "help" | "-h" => {
            tag_usage();
            Ok(0)
        }
        _ => {
            output::error_prefix();
            println!("unknown tag subcommand: {sub}");
            tag_usage();
            Ok(1)
        }
    }
}

fn tag_usage() {
    println!("usage: vn tag <set|ls|rm|latest> ...");
    println!();
    println!("manage named pointers to commits (tags)");
    println!();
    println!("subcommands:");
    println!("  set <name> [-rev <rev>]   create or move a tag (default: @)");
    println!("  ls [-no-col-titles]       list tags");
    println!("  rm <name> [-push]         delete a tag, and from the remote with -push");
    println!("  latest                    print the latest tag name");
}

fn tag_set(arguments: &[String]) -> Result<u8> {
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
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if name.is_empty() {
            name = argument.clone();
        } else if revision.is_empty() {
            revision = argument.clone();
        } else {
            return Err(Error::new("tag set accepts a name and one revision"));
        }
        index += 1;
    }
    if name.is_empty() {
        return Err(Error::new("tag set requires a name"));
    }
    if !valid_ref_name(&name) {
        return Err(Error::new(format!("invalid tag name: {name}")));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    snapshot::run_with(&root, &mut store)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let mut target =
        graph::resolve_revision(&mut store, txn.view(), &revision)?.ok_or_else(|| {
            Error::new(if revision.is_empty() {
                "no working-copy commit"
            } else {
                "unknown revision"
            })
        })?;
    if let Some(working_copy) = ops::working_copy_id(txn.view())
        && target == working_copy
    {
        let commit = graph::load_commit(&mut store, working_copy)?
            .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
        target = crate::store::guard::tag_target(
            &mut store,
            &commit,
            working_copy,
            "tagging the working copy",
        )?;
    }
    let mut changed = true;
    if let Some(existing) = ops::find_tag(txn.view(), name.as_bytes()) {
        let tag = &mut txn.view_mut().tags[existing];
        if tag.target == target {
            changed = false;
        } else {
            tag.target = target;
        }
    } else {
        txn.view_mut().tags.push(TagRef {
            name: name.as_bytes().to_vec(),
            target,
        });
    }
    if !changed {
        output::info_prefix();
        println!("tag {name} is already at {}", short(target));
        return Ok(0);
    }
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("tag set {name}"))?;
    output::info_prefix();
    println!("tag {name} set to {}", short(target));
    Ok(0)
}

fn tag_remove(arguments: &[String]) -> Result<u8> {
    let mut name = String::new();
    let mut push = false;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && argument == "-push" {
            push = true;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if !name.is_empty() {
            return Err(Error::new("tag rm accepts exactly one name"));
        } else {
            name = argument.clone();
        }
    }
    if name.is_empty() {
        return Err(Error::new("tag rm requires a name"));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let Some(index) = ops::find_tag(txn.view(), name.as_bytes()) else {
        return Err(Error::new(format!("no such tag: {name}")));
    };
    if push {
        super::net_cmd::delete_remote_ref(&root, &name, true)?;
    }
    txn.view_mut().tags.remove(index);
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("tag delete {name}"))?;
    output::info_prefix();
    println!("deleted tag {name}");
    Ok(0)
}

fn tag_list(arguments: &[String]) -> Result<u8> {
    let mut titles = true;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && argument == "-no-col-titles" {
            titles = false;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            return Err(Error::new("tag ls takes no operands"));
        }
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let working_copy = ops::working_copy_id(&view);
    let mut name_width = 3;
    for tag in &view.tags {
        name_width = name_width.max(String::from_utf8_lossy(&tag.name).len());
    }
    if titles {
        output::print_cell("Tag", name_width);
        print!("  ");
        output::print_cell("Commit", 12);
        print!("  ");
        output::print_cell("Change", 8);
        println!("  Target");
    }
    for tag in &view.tags {
        let name = String::from_utf8_lossy(&tag.name);
        output::print_cell(&name, name_width);
        print!("  ");
        output::print_cell(&short(tag.target), 12);
        print!("  ");
        let change = graph::load_commit(&mut store, tag.target)?
            .map(|commit| graph::base32_encode(commit.change_id))
            .unwrap_or_default();
        output::print_cell(&change[..change.len().min(8)], 8);
        print!("  ");
        if working_copy == Some(tag.target) {
            print!("@");
        }
        println!();
    }
    if view.tags.is_empty() {
        output::info_prefix();
        println!("no tags");
    }
    Ok(0)
}

fn natural_compare(left: &str, right: &str) -> std::cmp::Ordering {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut i = 0;
    let mut j = 0;
    while i < left.len() && j < right.len() {
        if left[i].is_ascii_digit() && right[j].is_ascii_digit() {
            let ai = i;
            let bj = j;
            while i < left.len() && left[i].is_ascii_digit() {
                i += 1;
            }
            while j < right.len() && right[j].is_ascii_digit() {
                j += 1;
            }
            let an = left[ai..i]
                .iter()
                .position(|byte| *byte != b'0')
                .map(|offset| ai + offset)
                .unwrap_or(i);
            let bn = right[bj..j]
                .iter()
                .position(|byte| *byte != b'0')
                .map(|offset| bj + offset)
                .unwrap_or(j);
            let alen = i - an;
            let blen = j - bn;
            if alen != blen {
                return alen.cmp(&blen);
            }
            for offset in 0..alen {
                if left[an + offset] != right[bn + offset] {
                    return left[an + offset].cmp(&right[bn + offset]);
                }
            }
        } else {
            if left[i] != right[j] {
                return left[i].cmp(&right[j]);
            }
            i += 1;
            j += 1;
        }
    }
    if i < left.len() {
        std::cmp::Ordering::Greater
    } else if j < right.len() {
        std::cmp::Ordering::Less
    } else {
        std::cmp::Ordering::Equal
    }
}

fn tag_latest(arguments: &[String]) -> Result<u8> {
    if !arguments.is_empty() {
        return Err(Error::new("tag latest takes no operands"));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    if view.tags.is_empty() {
        return Err(Error::new("no tags"));
    }
    let mut best: Option<(&TagRef, i64)> = None;
    for tag in &view.tags {
        let time = graph::load_commit(&mut store, tag.target)?
            .map(|commit| commit.committer.seconds)
            .unwrap_or(i64::MIN);
        let replace = match best {
            None => true,
            Some((current, best_time)) => {
                time > best_time
                    || (time == best_time
                        && natural_compare(
                            &String::from_utf8_lossy(&tag.name),
                            &String::from_utf8_lossy(&current.name),
                        ) == std::cmp::Ordering::Greater)
            }
        };
        if replace {
            best = Some((tag, time));
        }
    }
    if let Some((tag, _)) = best {
        println!("{}", String::from_utf8_lossy(&tag.name));
    }
    Ok(0)
}

pub fn _path_marker(_path: &Path) {}
