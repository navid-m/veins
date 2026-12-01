use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::core;
use crate::error::{Error, Result};
use crate::identity;
use crate::merge::engine;
use crate::object::conflict::{self, Conflict, ConflictValue};
use crate::object::id::Id;
use crate::object::tree;
use crate::object::{TYPE_COMMIT, TYPE_CONFLICT};
use crate::store::Txn;
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::checkout;
use crate::worktree::pathspec;
use crate::worktree::snapshot;

use super::output;

pub fn run(command: &str, arguments: &[String]) -> Result<u8> {
    match command {
        "merge" => merge(arguments),
        "rebase" => rebase(arguments),
        "xs" => xs(arguments),
        "resolve" => resolve(arguments),
        _ => Err(Error::new("unknown command")),
    }
}

fn mark_native(root: &Path, id: Id) {
    let path = layout::git_map_dir(root).join("native");
    core::append_file(&path, format!("{}\n", id.to_hex()).as_bytes());
}

fn merge(arguments: &[String]) -> Result<u8> {
    let mut revisions = Vec::new();
    let mut message_parts = Vec::new();
    let mut end_flags = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && (argument == "-m" || argument == "-message") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a message")));
            }
            message_parts.push(arguments[index].clone());
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            revisions.push(argument.clone());
        }
        index += 1;
    }
    if revisions.is_empty() {
        return Err(Error::new("merge requires at least one revision"));
    }
    if output::message_is_blank(&message_parts) {
        return Err(Error::new("merge requires a non-empty message (-message)"));
    }
    let message = output::join_args(&message_parts);
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let working_copy = ops::working_copy_id(txn.view())
        .ok_or_else(|| Error::new("no working-copy commit to merge into"))?;
    let working_commit = graph::load_commit(&mut store, working_copy)?
        .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
    let first_parent = crate::store::guard::parent_for_new_change(
        &mut store,
        txn.view(),
        &working_commit,
        working_copy,
        "merging",
    )?;
    let collapsed = first_parent != working_copy;
    let mut parents = vec![first_parent];
    for revision in &revisions {
        let resolved = graph::resolve_revision(&mut store, txn.view(), revision)?
            .ok_or_else(|| Error::new("unknown revision"))?;
        if resolved == working_copy {
            if collapsed {
                continue;
            }
            return Err(Error::new("cannot merge a commit with itself"));
        }
        if !parents.contains(&resolved) {
            parents.push(resolved);
        }
    }
    if parents.len() < 2 {
        return Err(Error::new("merge requires at least one distinct revision"));
    }
    let old_root = engine::tree_of_commit(&mut store, working_copy)?;
    let adjacent = engine::adjacent(&root);
    let outcome = engine::merge_many(&root, &mut txn, &mut store, &parents, adjacent)?;
    let author = identity::signature(&root);
    let new_id = engine::make_commit(
        &mut txn,
        &mut store,
        &root,
        &parents,
        outcome.tree,
        identity::random_change_id(),
        author,
        &message,
        crate::object::commit::RENAMES_RECORDED,
        &[],
    )?;
    ops::remove_head(txn.view_mut(), working_copy);
    ops::move_bookmarks(txn.view_mut(), working_copy, new_id);
    ops::set_workspace(txn.view_mut(), new_id);
    ops::rebuild_heads(txn.view_mut());
    let suffix = if outcome.rerere > 0 {
        format!(" (rerere {})", outcome.rerere)
    } else {
        String::new()
    };
    txn.finish(&format!("merge {}{suffix}", revisions.join(" ")))?;
    store.refresh()?;
    mark_native(&root, new_id);
    if let Some(old) = old_root {
        checkout::materialize(&root, &mut store, Some(old), outcome.tree)?;
    }
    Ok(0)
}

fn rebase(arguments: &[String]) -> Result<u8> {
    let mut source = String::new();
    let mut destination = String::new();
    let mut end_flags = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && (argument == "-s" || argument == "-source") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a revision")));
            }
            source = arguments[index].clone();
        } else if !end_flags && (argument == "-d" || argument == "-destination") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a revision")));
            }
            destination = arguments[index].clone();
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            return Err(Error::new(format!("unexpected argument: {argument}")));
        }
        index += 1;
    }
    if source.is_empty() || destination.is_empty() {
        return Err(Error::new("rebase requires -s <rev> and -d <rev>"));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let source_id = graph::resolve_revision(&mut store, txn.view(), &source)?
        .ok_or_else(|| Error::new("unknown revision"))?;
    let destination_id = graph::resolve_revision(&mut store, txn.view(), &destination)?
        .ok_or_else(|| Error::new("unknown revision"))?;
    let working_copy = ops::working_copy_id(txn.view());
    let old_working_tree = match working_copy {
        Some(id) => engine::tree_of_commit(&mut store, id)?,
        None => None,
    };
    let mut set = Vec::new();
    for commit in graph::all_commits(&mut store, txn.view())? {
        if engine::is_ancestor(&mut store, source_id, commit)? {
            set.push(commit);
        }
    }
    let adjacent = engine::adjacent(&root);
    let mut old_ids = Vec::new();
    let mut new_ids = Vec::new();
    let mut new_trees = Vec::new();
    let mut remaining = set.clone();
    let mut rerere_total = 0usize;
    while !remaining.is_empty() {
        let mut ready = None;
        for (index, id) in remaining.iter().enumerate() {
            let Some(loaded) = graph::load_commit(&mut store, *id)? else {
                continue;
            };
            let mut ok = true;
            for parent in &loaded.parents {
                if set.contains(parent) && !old_ids.contains(parent) && *id != source_id {
                    ok = false;
                }
            }
            if ok {
                ready = Some(index);
                break;
            }
        }
        let Some(index) = ready else {
            return Err(Error::new("rebase could not order commits"));
        };
        let chosen = remaining.remove(index);
        let loaded = graph::load_commit(&mut store, chosen)?
            .ok_or_else(|| Error::new("cannot read revision"))?;
        let mut new_parents = Vec::new();
        let mut new_parent_trees = Vec::new();
        for (position, parent) in loaded.parents.iter().enumerate() {
            if position == 0 && chosen == source_id {
                new_parents.push(destination_id);
                new_parent_trees
                    .push(engine::tree_of_commit(&mut store, destination_id)?.unwrap_or_default());
                continue;
            }
            if let Some(mapped) = old_ids.iter().position(|value| value == parent) {
                new_parents.push(new_ids[mapped]);
                new_parent_trees.push(new_trees[mapped]);
            } else {
                new_parents.push(*parent);
                new_parent_trees
                    .push(engine::tree_of_commit(&mut store, *parent)?.unwrap_or_default());
            }
        }
        if loaded.parents.is_empty() {
            new_parents.push(destination_id);
            new_parent_trees
                .push(engine::tree_of_commit(&mut store, destination_id)?.unwrap_or_default());
        }
        let outcome = engine::rewrite_tree(
            &root,
            &mut txn,
            &mut store,
            chosen,
            loaded.root_tree,
            &loaded.parents,
            &new_parents,
            &new_parent_trees,
            adjacent,
        )?;
        rerere_total += outcome.rerere;
        let new_id = engine::make_commit(
            &mut txn,
            &mut store,
            &root,
            &new_parents,
            outcome.tree,
            loaded.change_id,
            loaded.author,
            &String::from_utf8_lossy(&loaded.message),
            loaded.renames_state,
            &loaded.extra,
        )?;
        old_ids.push(chosen);
        new_ids.push(new_id);
        new_trees.push(outcome.tree);
    }
    for bookmark in &mut txn.view_mut().bookmarks {
        remap(&old_ids, &new_ids, &mut bookmark.targets.adds);
        remap(&old_ids, &new_ids, &mut bookmark.targets.removes);
    }
    for tag in &mut txn.view_mut().tags {
        if let Some(mapped) = map_id(&old_ids, &new_ids, tag.target) {
            tag.target = mapped;
        }
    }
    for workspace in &mut txn.view_mut().working_copies {
        if let Some(mapped) = map_id(&old_ids, &new_ids, workspace.target) {
            workspace.target = mapped;
        }
    }
    ops::rebuild_heads(txn.view_mut());
    let suffix = if rerere_total > 0 {
        format!(" (rerere {rerere_total})")
    } else {
        String::new()
    };
    txn.finish(&format!("rebase {source} onto {destination}{suffix}"))?;
    for id in &new_ids {
        mark_native(&root, *id);
    }
    if let Some(working_copy) = working_copy
        && let Some(index) = old_ids.iter().position(|value| *value == working_copy)
    {
        let mut refreshed = Store::open(&root)?;
        checkout::materialize(&root, &mut refreshed, old_working_tree, new_trees[index])?;
    }
    Ok(0)
}

fn map_id(old: &[Id], new: &[Id], id: Id) -> Option<Id> {
    old.iter()
        .position(|value| *value == id)
        .map(|index| new[index])
}

fn remap(old: &[Id], new: &[Id], ids: &mut [Option<Id>]) {
    for value in ids {
        if let Some(id) = *value
            && let Some(mapped) = map_id(old, new, id)
        {
            *value = Some(mapped);
        }
    }
}

fn conflict_entries(store: &mut Store, root_tree: Id) -> Result<Vec<(Vec<u8>, Conflict)>> {
    let mut output = Vec::new();
    for entry in tree::flatten(store, root_tree)? {
        if entry.kind != tree::KIND_CONFLICT {
            continue;
        }
        let Some(body) = store.body(entry.target, TYPE_CONFLICT)? else {
            continue;
        };
        let Ok(conflict) = conflict::decode(&body) else {
            continue;
        };
        output.push((entry.path, conflict));
    }
    Ok(output)
}

fn print_range(start: usize, end: usize) -> String {
    if start == end {
        (start + 1).to_string()
    } else {
        format!("{}-{end}", start + 1)
    }
}

struct ConflictInfo {
    kind: &'static str,
    ranges: Option<(String, String, String)>,
}

#[derive(Default)]
struct ConflictNode {
    info: Option<ConflictInfo>,
    children: BTreeMap<Vec<u8>, ConflictNode>,
}

fn insert_conflict(root: &mut ConflictNode, path: &[u8], info: ConflictInfo) {
    let mut node = root;
    let mut start = 0;
    while let Some(offset) = path[start..].iter().position(|byte| *byte == b'/') {
        let end = start + offset;
        node = node.children.entry(path[start..end].to_vec()).or_default();
        start = end + 1;
    }
    node = node.children.entry(path[start..].to_vec()).or_default();
    node.info = Some(info);
}

fn conflict_kind_style(kind: &str) -> String {
    let code = match kind {
        "delete/modify" => "35",
        "tree" => "36",
        _ => "33",
    };
    output::styled(kind, code)
}

fn render_conflict_children(out: &mut String, node: &ConflictNode, prefix: &str, depth: usize) {
    let range_rows: Vec<(&str, &str, &str)> =
        match node.info.as_ref().and_then(|info| info.ranges.as_ref()) {
            Some((base, ours, theirs)) => vec![
                ("ours", ours, "32"),
                ("theirs", theirs, "36"),
                ("base", base, "2"),
            ],
            None => Vec::new(),
        };
    let total = range_rows.len() + node.children.len();
    for (index, (label, value, code)) in range_rows.iter().enumerate() {
        let last = index + 1 == total;
        out.push_str(prefix);
        out.push_str(&output::branch(depth, if last { "└─ " } else { "├─ " }));
        out.push_str(&output::styled(&format!("{label:<6} "), code));
        out.push_str(value);
        out.push('\n');
    }
    for (index, (name, child)) in node.children.iter().enumerate() {
        let last = range_rows.len() + index + 1 == total;
        out.push_str(prefix);
        out.push_str(&output::branch(depth, if last { "└─ " } else { "├─ " }));
        let display = String::from_utf8_lossy(name);
        if child.children.is_empty() {
            out.push_str(&output::bold(&display));
        } else {
            out.push_str(&output::bold_cyan(&format!("{display}/")));
        }
        if let Some(info) = &child.info {
            out.push_str("  ");
            out.push_str(&conflict_kind_style(info.kind));
        }
        out.push('\n');
        let next = format!(
            "{prefix}{}",
            output::branch(depth, if last { "   " } else { "│  " })
        );
        render_conflict_children(out, child, &next, depth + 1);
    }
}

fn xs(arguments: &[String]) -> Result<u8> {
    let mut porcelain = false;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && matches!(argument.as_str(), "-porcelain" | "-p") {
            porcelain = true;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            return Err(Error::new(format!("unexpected argument: {argument}")));
        }
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let Some(working_copy) = ops::working_copy_id(&view) else {
        output::info_prefix();
        println!("no conflicts");
        return Ok(0);
    };
    let Some(commit) = graph::load_commit(&mut store, working_copy)? else {
        return Err(Error::new("cannot read working-copy commit"));
    };
    let items = conflict_entries(&mut store, commit.root_tree)?;
    if items.is_empty() {
        output::info_prefix();
        println!("no conflicts");
        return Ok(0);
    }
    if porcelain {
        let adjacent = engine::adjacent(&root);
        for (path, conflict) in &items {
            let kind = engine::conflict_kind_label(conflict);
            let ranges = engine::conflict_ranges(&mut store, conflict, adjacent)?;
            print!("{}\t{kind}\t", String::from_utf8_lossy(path));
            if let Some(ranges) = ranges {
                for (index, range) in ranges.ranges.iter().enumerate() {
                    if index > 0 {
                        print!(",");
                    }
                    print!("{}", print_range(range.base_start, range.base_end));
                }
                print!("\t");
                for (index, range) in ranges.ranges.iter().enumerate() {
                    if index > 0 {
                        print!(",");
                    }
                    print!("{}", print_range(range.ours_start, range.ours_end));
                }
                print!("\t");
                for (index, range) in ranges.ranges.iter().enumerate() {
                    if index > 0 {
                        print!(",");
                    }
                    print!("{}", print_range(range.theirs_start, range.theirs_end));
                }
            } else {
                print!("\t\t");
            }
            println!();
        }
        return Ok(0);
    }
    let adjacent = engine::adjacent(&root);
    let mut tree = ConflictNode::default();
    for (path, conflict) in &items {
        let kind = engine::conflict_kind_label(conflict);
        let ranges = engine::conflict_ranges(&mut store, conflict, adjacent)?;
        let ranges = ranges.and_then(|ranges| {
            if ranges.ranges.is_empty() {
                return None;
            }
            let side = |start: fn(&engine::MergeRange) -> usize,
                        end: fn(&engine::MergeRange) -> usize| {
                ranges
                    .ranges
                    .iter()
                    .map(|range| print_range(start(range), end(range)))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            Some((
                side(|range| range.base_start, |range| range.base_end),
                side(|range| range.ours_start, |range| range.ours_end),
                side(|range| range.theirs_start, |range| range.theirs_end),
            ))
        });
        insert_conflict(&mut tree, path, ConflictInfo { kind, ranges });
    }
    let count = items.len();
    let mut rendered = format!(
        "{} conflict{}\n",
        output::bold_red(&count.to_string()),
        if count == 1 { "" } else { "s" }
    );
    render_conflict_children(&mut rendered, &tree, "", 0);
    print!("{rendered}");
    Ok(0)
}

fn choose<'a>(conflict: &'a Conflict, take: &str) -> Option<&'a ConflictValue> {
    match take {
        "ours" => conflict.adds.first(),
        "theirs" => conflict.adds.get(1),
        "base" => conflict.removes.first(),
        _ => None,
    }
}

fn shell_replace(command: &str, key: &str, value: &str) -> String {
    command.replace(key, &format!("'{value}'"))
}

fn run_tool(root: &Path, command: &str, path: &[u8]) -> bool {
    let base = core::path_display(&root.join(core::path_from_bytes(path)));
    let expanded = shell_replace(
        &shell_replace(
            &shell_replace(
                &shell_replace(command, "$BASE", &format!("{base}.base")),
                "$OURS",
                &format!("{base}.ours"),
            ),
            "$THEIRS",
            &format!("{base}.theirs"),
        ),
        "$OUTPUT",
        &base,
    );
    std::process::Command::new("sh")
        .arg("-c")
        .arg(expanded)
        .status()
        .is_ok_and(|status| status.success())
}

fn delete_sidecars(root: &Path, path: &[u8]) {
    let base = root.join(core::path_from_bytes(path));
    let _ = core::remove_file(&base.with_file_name(format!(
        "{}.base",
        base.file_name().unwrap_or_default().to_string_lossy()
    )));
    for suffix in [".ours", ".theirs"] {
        let mut full = path.to_vec();
        full.extend_from_slice(suffix.as_bytes());
        let _ = core::remove_file(&root.join(core::path_from_bytes(&full)));
    }
    let parent = base.parent().unwrap_or(root);
    let name = base.file_name().unwrap_or_default().to_string_lossy();
    for number in 2..=64 {
        let _ = core::remove_file(&parent.join(format!("{name}.base{number}")));
        let _ = core::remove_file(&parent.join(format!("{name}.theirs{number}")));
    }
    let _ = core::remove_file(&parent.join(format!("{name}.base")));
}

fn starts_with_child(path: &[u8], parent: &[u8]) -> bool {
    path.len() > parent.len() && path.starts_with(parent) && path[parent.len()] == b'/'
}

fn glob_matches(pattern: &str, path: &[u8]) -> bool {
    let text = String::from_utf8_lossy(path);
    if core::glob_match(pattern, &text) {
        return true;
    }
    for (index, byte) in path.iter().enumerate() {
        if *byte == b'/' && core::glob_match(pattern, &String::from_utf8_lossy(&path[..index])) {
            return true;
        }
    }
    false
}

fn conflict_selector_matches(selector: &str, path: &[u8]) -> bool {
    if selector.is_empty() {
        return true;
    }
    if selector.contains('*') || selector.contains('?') {
        glob_matches(selector, path)
    } else {
        path == selector.as_bytes() || starts_with_child(path, selector.as_bytes())
    }
}

fn resolve(arguments: &[String]) -> Result<u8> {
    let mut take = String::new();
    let mut tool = String::new();
    let mut list_only = false;
    let mut paths = Vec::new();
    let mut end_flags = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && matches!(argument.as_str(), "-list" | "-l") {
            list_only = true;
        } else if !end_flags && (argument == "-take" || argument == "-t") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!(
                    "{argument} requires ours, theirs, or base"
                )));
            }
            take = arguments[index].clone();
        } else if !end_flags && argument == "-tool" {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a command")));
            }
            tool = arguments[index].clone();
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            paths.push(argument.clone());
        }
        index += 1;
    }
    if list_only {
        return xs(&[]);
    }
    if paths.is_empty() && take.is_empty() && tool.is_empty() {
        return Err(Error::new(
            "resolve requires a path, a glob, or -take/-tool to select all conflicts",
        ));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let working_copy =
        ops::working_copy_id(txn.view()).ok_or_else(|| Error::new("no working-copy commit"))?;
    let loaded = graph::load_commit(&mut store, working_copy)?
        .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
    let old_root = loaded.root_tree;
    let mut root_tree = old_root;
    let mut resolved_any = false;
    let cwd = pathspec::cwd_relative(&root);
    let mut selectors = Vec::new();
    if paths.is_empty() {
        selectors.push(String::new());
    } else {
        for path in &paths {
            let Some(normalized) = cwd
                .as_ref()
                .and_then(|cwd| pathspec::pathspec_normalize(&root, cwd, path))
            else {
                output::error_prefix();
                println!("invalid path: {path}");
                continue;
            };
            selectors.push(normalized);
        }
    }
    let conflicts: Vec<tree::FlatEntry> = tree::flatten(&mut store, root_tree)?
        .into_iter()
        .filter(|entry| entry.kind == tree::KIND_CONFLICT)
        .collect();
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for selector in &selectors {
        let mut matched = false;
        for entry in &conflicts {
            if conflict_selector_matches(selector, &entry.path) {
                matched = true;
                if seen.insert(entry.path.clone()) {
                    selected.push(entry.clone());
                }
            }
        }
        if !matched {
            output::error_prefix();
            if selector.is_empty() {
                println!("no conflicted paths");
            } else {
                println!("not a conflicted path: {selector}");
            }
        }
    }
    selected.sort_by(|left, right| left.path.cmp(&right.path));
    let mut resolved_paths = Vec::new();
    for entry in selected {
        let normalized = &entry.path;
        let conflict_id = entry.target;
        let Some(body) = store.body(conflict_id, TYPE_CONFLICT)? else {
            continue;
        };
        let Ok(conflict) = conflict::decode(&body) else {
            continue;
        };
        let mut present = false;
        let mut kind = tree::KIND_FILE;
        let mut target = None;
        if let Some(chosen) = choose(&conflict, &take) {
            if chosen.kind != 0 {
                present = true;
                kind = chosen.kind;
                target = chosen.target;
            }
        } else if !tool.is_empty() {
            if run_tool(&root, &tool, normalized)
                && let Some(data) =
                    core::read_file_opt(&root.join(core::path_from_bytes(normalized)), 0)
            {
                target = Some(engine::add_blob_data(&mut txn, &data));
                present = true;
                kind = tree::KIND_FILE;
            }
        } else if let Some(data) =
            core::read_file_opt(&root.join(core::path_from_bytes(normalized)), 0)
        {
            target = Some(engine::add_blob_data(&mut txn, &data));
            present = true;
            kind = tree::KIND_FILE;
        }
        if present
            && let Some(info) = core::stat_path(&root.join(core::path_from_bytes(normalized)))
            && info.executable
        {
            kind = tree::KIND_EXECUTABLE;
        }
        if present
            && matches!(kind, tree::KIND_FILE | tree::KIND_EXECUTABLE)
            && let Some(target) = target
        {
            engine::resolution_store(&root, &body, target);
        }
        if let Some(replaced) = engine::edit_tree(
            &mut txn,
            &mut store,
            root_tree,
            normalized,
            present,
            kind,
            target.unwrap_or_default(),
        )? {
            root_tree = replaced;
            resolved_any = true;
            resolved_paths.push(normalized.clone());
        }
    }
    if !resolved_any {
        return Ok(1);
    }
    let mut commit = loaded;
    commit.root_tree = root_tree;
    commit.committer = identity::signature(&root);
    let new_id = txn.add_object(TYPE_COMMIT, crate::object::commit::encode(&commit));
    ops::remove_head(txn.view_mut(), working_copy);
    ops::move_bookmarks(txn.view_mut(), working_copy, new_id);
    ops::move_tags(txn.view_mut(), working_copy, new_id);
    ops::set_workspace(txn.view_mut(), new_id);
    ops::rebuild_heads(txn.view_mut());
    txn.finish("resolve")?;
    let mut refreshed = Store::open(&root)?;
    checkout::materialize(&root, &mut refreshed, Some(old_root), root_tree)?;
    for path in resolved_paths {
        delete_sidecars(&root, &path);
    }
    Ok(0)
}
