use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::core;
use crate::error::{Error, Result};
use crate::identity;
use crate::object::commit::{self, Commit};
use crate::object::id::Id;
use crate::object::tree::{self, KIND_CONFLICT, KIND_MISSING, KIND_SUBTREE};
use crate::object::{TYPE_COMMIT, TYPE_TREE};
use crate::store::Txn;
use crate::store::graph::{self, LogNode};
use crate::store::guard;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::snapshot;

use super::{diff, output};

fn parse_count(text: &str) -> Option<usize> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = text.parse::<usize>().ok()?;
    (value > 0).then_some(value)
}

struct LogRecord {
    id: Id,
    root_tree: Id,
    parents: Vec<Id>,
    change: String,
    seconds: i64,
    message: String,
    author: String,
    conflicted: bool,
    has_changes: bool,
}

pub fn log(arguments: &[String]) -> Result<u8> {
    let mut revision = String::new();
    let mut titles = true;
    let mut all = false;
    let mut pager = false;
    let mut limit: Option<usize> = None;
    let mut first = false;
    let mut explicit_limit = false;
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
        } else if !end_flags && argument == "-no-col-titles" {
            titles = false;
        } else if !end_flags && argument == "-p" {
            pager = true;
        } else if !end_flags && (argument == "-a" || argument == "-all") {
            all = true;
        } else if !end_flags && (argument == "-l" || argument == "-f") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a count")));
            }
            limit = Some(
                parse_count(&arguments[index])
                    .ok_or_else(|| Error::new(format!("{argument} requires a positive count")))?,
            );
            first = argument == "-f";
            explicit_limit = true;
        } else if !end_flags
            && argument.len() > 2
            && argument.starts_with('-')
            && matches!(argument.as_bytes()[1], b'l' | b'f')
        {
            limit = Some(
                parse_count(&argument[2..])
                    .ok_or_else(|| Error::new(format!("invalid log count: {argument}")))?,
            );
            first = argument.as_bytes()[1] == b'f';
            explicit_limit = true;
        } else if !end_flags && argument.len() > 1 && matches!(argument.as_bytes()[0], b'l' | b'f')
        {
            if let Some(count) = parse_count(&argument[1..]) {
                limit = Some(count);
                first = argument.as_bytes()[0] == b'f';
                explicit_limit = true;
            } else {
                revision = argument.clone();
            }
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            revision = argument.clone();
        }
        index += 1;
    }
    if all || (pager && !explicit_limit) {
        limit = None;
    } else if limit.is_none() {
        limit = Some(
            core::user_config_value("log.default_amount")
                .and_then(|value| parse_count(&value))
                .unwrap_or(20),
        );
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    snapshot::run_with(&root, &mut store)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let working_copy = ops::working_copy_id(&view);
    let start = if revision.is_empty() || revision == "all()" {
        graph::view_roots(&view)
    } else {
        graph::resolve_revision(&mut store, &view, &revision)?
            .map(|id| vec![id])
            .unwrap_or_default()
    };
    let mut seen: HashSet<Id> = start.iter().copied().collect();
    let mut stack = start;
    let mut records = Vec::new();
    while let Some(id) = stack.pop() {
        let Some(commit) = graph::load_commit(&mut store, id)? else {
            continue;
        };
        let message = first_line(&commit.message);
        let has_changes = if working_copy == Some(id) {
            graph::has_changes(&mut store, &commit)?
        } else {
            false
        };
        records.push(LogRecord {
            id,
            root_tree: commit.root_tree,
            parents: commit.parents.clone(),
            change: graph::base32_encode(commit.change_id),
            seconds: commit.committer.seconds,
            message,
            author: String::from_utf8_lossy(&commit.author.name).into_owned(),
            conflicted: false,
            has_changes,
        });
        for parent in commit.parents {
            if seen.insert(parent) {
                stack.push(parent);
            }
        }
    }
    let nodes: Vec<LogNode> = records
        .iter()
        .map(|record| LogNode {
            id: record.id,
            seconds: record.seconds,
            parents: record.parents.clone(),
        })
        .collect();
    let order = graph::order_log_nodes(&nodes);
    let mut ordered = Vec::with_capacity(records.len());
    let mut slots: Vec<Option<LogRecord>> = records.into_iter().map(Some).collect();
    for position in order {
        if let Some(record) = slots[position].take() {
            ordered.push(record);
        }
    }
    let mut records = ordered;
    if let Some(limit) = limit {
        if first {
            if records.len() > limit {
                records.drain(..records.len() - limit);
            }
            records.reverse();
        } else if records.len() > limit {
            records.truncate(limit);
        }
    }
    let mut conflict_cache = std::collections::HashMap::new();
    for record in &mut records {
        record.conflicted =
            graph::tree_conflicted_with(&mut store, record.root_tree, &mut conflict_cache)?;
    }

    let mut change_ids: Vec<String> = records.iter().map(|record| record.change.clone()).collect();
    let short_ids = graph::short_change_ids(&change_ids);
    let mut change_width = 6;
    let mut author_width = 6;
    let mut change_counts: HashMap<String, usize> = HashMap::new();
    for (position, record) in records.iter().enumerate() {
        change_width = change_width.max(short_ids[position].len());
        author_width = author_width.max(record.author.len());
        *change_counts.entry(record.change.clone()).or_insert(0) += 1;
    }
    for position in 0..change_ids.len() {
        change_ids[position] = short_ids[position].clone();
    }

    let color = output::enabled();
    let mut rendered = String::new();
    if titles {
        rendered.push_str(&cell("", 1, &[], color));
        rendered.push(' ');
        rendered.push_str(&cell("Commit", 12, &[], color));
        rendered.push_str("  ");
        rendered.push_str(&cell("Change", change_width, &[], color));
        rendered.push_str("  ");
        rendered.push_str(&cell("Date", 19, &[], color));
        rendered.push_str("  ");
        rendered.push_str(&cell("Author", author_width, &[], color));
        rendered.push_str("  Message\n");
    }
    for (position, record) in records.iter().enumerate() {
        let is_working = working_copy == Some(record.id);
        let marker = if is_working { "@" } else { " " };
        let marker_codes: &[&str] = if is_working {
            if record.has_changes { &["96"] } else { &["31"] }
        } else {
            &[]
        };
        rendered.push_str(&cell(marker, 1, marker_codes, color));
        rendered.push(' ');
        rendered.push_str(&cell(&record.id.short(), 12, &["31"], color));
        rendered.push_str("  ");
        rendered.push_str(&cell(&change_ids[position], change_width, &["31"], color));
        rendered.push_str("  ");
        rendered.push_str(&cell(
            &crate::time::format_utc(record.seconds),
            19,
            &["2", "36"],
            color,
        ));
        rendered.push_str("  ");
        rendered.push_str(&cell(&record.author, author_width, &["36"], color));
        rendered.push_str("  ");
        if record.message.is_empty() {
            rendered.push_str(&paint("<unset>", &["90"], color));
        } else {
            rendered.push_str(&paint(&record.message, &["32"], color));
        }
        for name in ops::bookmark_names(&view, record.id) {
            rendered.push_str(&format!(" [{}]", String::from_utf8_lossy(&name)));
        }
        for name in ops::tag_names(&view, record.id) {
            rendered.push_str(&format!(" <{}>", String::from_utf8_lossy(&name)));
        }
        if record.conflicted {
            rendered.push_str(" (conflicted)");
        }
        if change_counts.get(&record.change).copied().unwrap_or(0) > 1 {
            rendered.push_str(" (divergent)");
        }
        rendered.push('\n');
    }
    output::pager_output(&root, &rendered, pager);
    Ok(0)
}

fn paint(text: &str, codes: &[&str], color: bool) -> String {
    if !color || codes.is_empty() {
        return text.to_string();
    }
    let mut out = String::new();
    for code in codes {
        out.push_str("\x1b[");
        out.push_str(code);
        out.push('m');
    }
    out.push_str(text);
    out.push_str("\x1b[0m");
    out
}

/// Colours a cell and pads it to `width` using visible (uncoloured) length.
fn cell(text: &str, width: usize, codes: &[&str], color: bool) -> String {
    let mut out = paint(text, codes, color);
    for _ in text.chars().count()..width {
        out.push(' ');
    }
    out
}

fn first_line(message: &[u8]) -> String {
    let position = message.iter().position(|byte| *byte == b'\n');
    String::from_utf8_lossy(match position {
        Some(position) => &message[..position],
        None => message,
    })
    .into_owned()
}

pub fn show(arguments: &[String]) -> Result<u8> {
    let mut revision = String::new();
    let mut titles = true;
    let mut all = false;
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
        } else if !end_flags && (argument == "-a" || argument == "-all") {
            all = true;
        } else if !end_flags && argument == "-no-col-titles" {
            titles = false;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            revision = argument.clone();
        }
        index += 1;
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let target = graph::resolve_revision(&mut store, &view, &revision)?.ok_or_else(|| {
        Error::new(if revision.is_empty() {
            "no working-copy commit"
        } else {
            "unknown revision"
        })
    })?;
    let commit =
        graph::load_commit(&mut store, target)?.ok_or_else(|| Error::new("cannot read commit"))?;
    let mut rendered = String::new();
    if titles {
        rendered.push_str(&format!("commit   {}\n", target.to_hex()));
        rendered.push_str(&format!(
            "change   {}\n",
            graph::base32_encode(commit.change_id)
        ));
        rendered.push_str(&format!(
            "author   {} <{}>\n",
            String::from_utf8_lossy(&commit.author.name),
            String::from_utf8_lossy(&commit.author.email)
        ));
        rendered.push_str(&format!(
            "date     {}\n",
            crate::time::format_utc(commit.committer.seconds)
        ));
        rendered.push_str("parents  ");
        if commit.parents.is_empty() {
            rendered.push_str("<none>");
        } else {
            for (position, parent) in commit.parents.iter().enumerate() {
                if position > 0 {
                    rendered.push(' ');
                }
                rendered.push_str(&parent.short());
            }
        }
        rendered.push('\n');
        let names = ops::bookmark_names(&view, target);
        if !names.is_empty() {
            rendered.push_str("bookmarks");
            for name in names {
                rendered.push_str(&format!(" [{}]", String::from_utf8_lossy(&name)));
            }
            rendered.push('\n');
        }
        rendered.push('\n');
        if commit.message.is_empty() {
            rendered.push_str("<unset>\n");
        } else {
            rendered.push_str(&String::from_utf8_lossy(&commit.message));
            rendered.push('\n');
        }
        rendered.push('\n');
    }
    let old_tree = match commit.parents.first() {
        Some(parent) => graph::load_commit(&mut store, *parent)?.map(|parent| parent.root_tree),
        None => None,
    };
    let difference = {
        let mut buffer = Vec::new();
        let mut collector = Collector::new(&mut buffer);
        collector.render(&mut store, old_tree, Some(commit.root_tree), false, b"")?;
        String::from_utf8_lossy(&buffer).into_owned()
    };
    rendered.push_str(&difference);
    let diff_count = !difference.is_empty();
    output::pager_output(&root, &rendered, diff_count && !all);
    Ok(0)
}

struct Collector<'a> {
    output: &'a mut Vec<u8>,
}

impl<'a> Collector<'a> {
    fn new(output: &'a mut Vec<u8>) -> Self {
        Self { output }
    }

    fn render(
        &mut self,
        store: &mut Store,
        old_tree: Option<Id>,
        new_tree: Option<Id>,
        announce: bool,
        filter: &[u8],
    ) -> Result<usize> {
        let mut changes = graph::compare_trees(store, old_tree, new_tree)?;
        if !filter.is_empty() {
            changes.retain(|change| {
                change.path == filter
                    || (change.path.len() > filter.len()
                        && change.path.starts_with(filter)
                        && change.path[filter.len()] == b'/')
            });
        }
        for change in &changes {
            let path = String::from_utf8_lossy(&change.path);
            if change.new_kind == KIND_CONFLICT {
                self.output
                    .extend_from_slice(format!("Conflict: {path}\n").as_bytes());
                continue;
            }
            let old_data = match (change.old_kind, change.old_id) {
                (KIND_MISSING, _) | (_, None) => Vec::new(),
                (_, Some(id)) => graph::read_blob(store, id)?.unwrap_or_default(),
            };
            let new_data = match (change.new_kind, change.new_id) {
                (KIND_MISSING, _) | (_, None) => Vec::new(),
                (_, Some(id)) => graph::read_blob(store, id)?.unwrap_or_default(),
            };
            if old_data.iter().take(8192).any(|byte| *byte == 0)
                || new_data.iter().take(8192).any(|byte| *byte == 0)
            {
                self.output.extend_from_slice(
                    format!("Binary files a/{path} and b/{path} differ\n").as_bytes(),
                );
                continue;
            }
            self.output.extend_from_slice(b"--- ");
            if change.old_kind == KIND_MISSING {
                self.output.extend_from_slice(b"/dev/null");
            } else {
                self.output
                    .extend_from_slice(format!("a/{path}").as_bytes());
            }
            self.output.extend_from_slice(b"\n+++ ");
            if change.new_kind == KIND_MISSING {
                self.output.extend_from_slice(b"/dev/null");
            } else {
                self.output
                    .extend_from_slice(format!("b/{path}").as_bytes());
            }
            self.output.extend_from_slice(b"\n");
            let a = diff::split_lines(&old_data);
            let b = diff::split_lines(&new_data);
            let mut rendered = String::new();
            diff::render_unified_for(&a, &b, &mut rendered);
            self.output.extend_from_slice(rendered.as_bytes());
        }
        if announce && changes.is_empty() {
            self.output
                .extend_from_slice(output::info_prefix_text().as_bytes());
            self.output.extend_from_slice(b"no diff to show\n");
        }
        Ok(changes.len())
    }
}

pub fn hash(arguments: &[String]) -> Result<u8> {
    let mut revision = String::new();
    let mut short = false;
    let mut end_flags = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && argument == "-short" {
            short = true;
        } else if !end_flags && argument == "-long" {
            short = false;
        } else if !end_flags && (argument == "-r" || argument == "-rev") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a revision")));
            }
            revision = arguments[index].clone();
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            revision = argument.clone();
        }
        index += 1;
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let target = graph::resolve_revision(&mut store, &view, &revision)?.ok_or_else(|| {
        Error::new(if revision.is_empty() {
            "no working-copy commit"
        } else {
            "unknown revision"
        })
    })?;
    let hex = target.to_hex();
    println!("{}", if short { &hex[..12] } else { &hex });
    Ok(0)
}

fn print_tree(
    store: &mut Store,
    tree_id: Id,
    prefix: &str,
    depth: usize,
    output: &mut String,
) -> Result<bool> {
    if depth > crate::object::MAX_TREE_DEPTH {
        return Ok(false);
    }
    let Some(body) = store.body(tree_id, TYPE_TREE)? else {
        return Ok(false);
    };
    let Ok(tree) = tree::decode(&body) else {
        return Ok(false);
    };
    for (index, entry) in tree.entries.iter().enumerate() {
        let last = index + 1 == tree.entries.len();
        output.push_str(prefix);
        output.push_str(&super::output::branch(
            depth,
            if last { "└─ " } else { "├─ " },
        ));
        let name = String::from_utf8_lossy(&entry.name);
        let name = match entry.kind {
            tree::KIND_SUBTREE => super::output::bold_cyan(&format!("{name}/")),
            tree::KIND_EXECUTABLE => super::output::green(&name),
            tree::KIND_SYMLINK => super::output::magenta(&name),
            tree::KIND_SUBMODULE => super::output::blue(&name),
            tree::KIND_CONFLICT => super::output::bold_red(&name),
            _ => name.into_owned(),
        };
        output.push_str(&name);
        output.push('\n');
        if entry.kind == KIND_SUBTREE {
            let next = format!(
                "{prefix}{}",
                super::output::branch(depth, if last { "   " } else { "│  " })
            );
            if !print_tree(store, entry.target, &next, depth + 1, output)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub fn list(arguments: &[String]) -> Result<u8> {
    let mut revision = String::new();
    let mut plain = false;
    let mut end_flags = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && (argument == "-plain" || argument == "-p") {
            plain = true;
        } else if !end_flags && (argument == "-r" || argument == "-rev") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a revision")));
            }
            revision = arguments[index].clone();
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            revision = argument.clone();
        }
        index += 1;
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let target = graph::resolve_revision(&mut store, &view, &revision)?.ok_or_else(|| {
        Error::new(if revision.is_empty() {
            "no working-copy commit"
        } else {
            "unknown revision"
        })
    })?;
    let commit =
        graph::load_commit(&mut store, target)?.ok_or_else(|| Error::new("cannot read commit"))?;
    if plain {
        for entry in tree::flatten(&mut store, commit.root_tree)? {
            println!("{}", String::from_utf8_lossy(&entry.path));
        }
    } else {
        let mut rendered = format!("{}\n", output::bold_cyan("."));
        if !print_tree(&mut store, commit.root_tree, "", 0, &mut rendered)? {
            return Err(Error::new("cannot read tree"));
        }
        print!("{rendered}");
    }
    Ok(0)
}

fn existing_directory(text: &str) -> bool {
    if text.is_empty() || text.contains('\0') {
        return false;
    }
    let path = Path::new(text);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    path.is_dir()
}

fn view_ref_named(view: &crate::object::view::View, name: &str) -> bool {
    ops::find_bookmark(view, name.as_bytes()).is_some()
        || ops::find_tag(view, name.as_bytes()).is_some()
        || view.remote_refs.iter().any(|reference| {
            let mut joined = reference.remote.clone();
            joined.push(b'/');
            joined.extend_from_slice(&reference.name);
            joined == name.as_bytes()
        })
}

pub fn diff(arguments: &[String]) -> Result<u8> {
    let mut flag_revisions = Vec::new();
    let mut operands = Vec::new();
    let mut all = false;
    let mut end_flags = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && (argument == "-a" || argument == "-all") {
            all = true;
        } else if !end_flags && (argument == "-r" || argument == "-rev") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a revision")));
            }
            flag_revisions.push(arguments[index].clone());
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            operands.push(argument.clone());
        }
        index += 1;
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    let mut view = ops::current_view(&root, &mut store)?;
    let mut revisions = flag_revisions;
    let mut path_filter: Option<String> = None;
    if !operands.is_empty() {
        if !revisions.is_empty() {
            if operands.len() > 1 {
                return Err(Error::new("too many arguments"));
            }
            path_filter = Some(operands[0].clone());
        } else if operands.len() >= 2 {
            if operands.len() > 2 {
                return Err(Error::new("too many revisions"));
            }
            revisions.push(operands[0].clone());
            revisions.push(operands[1].clone());
        } else if existing_directory(&operands[0])
            && view
                .as_ref()
                .is_none_or(|view| !view_ref_named(view, &operands[0]))
        {
            path_filter = Some(operands[0].clone());
        } else if view.as_ref().is_some_and(|view| {
            graph::resolve_revision(&mut store, view, &operands[0])
                .ok()
                .flatten()
                .is_some()
        }) {
            revisions.push(operands[0].clone());
        } else {
            path_filter = Some(operands[0].clone());
        }
    }
    if revisions.len() > 2 {
        return Err(Error::new("too many revisions"));
    }
    if let Some(path) = path_filter.clone() {
        let cwd = crate::worktree::pathspec::cwd_relative(&root)
            .ok_or_else(|| Error::new("cannot determine current directory"))?;
        let normalized = crate::worktree::pathspec::pathspec_normalize(&root, &cwd, &path);
        if normalized.as_ref().is_none_or(|value| value.is_empty()) {
            return Err(Error::new(format!(
                "path is outside the repository: {path}"
            )));
        }
        path_filter = normalized;
    }

    let mut needs_snapshot = revisions.is_empty();
    let mut pre_resolved: Option<Vec<Id>> = None;
    if !needs_snapshot {
        if let Some(current) = &view {
            let working = ops::working_copy_id(current);
            let mut resolved = Vec::new();
            for revision in &revisions {
                if revision.is_empty() || revision == "@" {
                    needs_snapshot = true;
                    break;
                }
                let id = graph::resolve_revision(&mut store, current, revision)?;
                match id {
                    Some(id) if working != Some(id) => resolved.push(id),
                    _ => {
                        needs_snapshot = true;
                        break;
                    }
                }
            }
            if !needs_snapshot {
                pre_resolved = Some(resolved);
            }
        } else {
            needs_snapshot = true;
        }
    }
    if needs_snapshot {
        snapshot::run_with(&root, &mut store)?;
        view = ops::current_view(&root, &mut store)?;
        pre_resolved = None;
    }
    let view = view.ok_or_else(|| Error::new("no operation state"))?;
    let tree_of = |store: &mut Store, id: Id| -> Result<Option<Id>> {
        Ok(graph::load_commit(store, id)?.map(|commit| commit.root_tree))
    };
    let parent_tree_of = |store: &mut Store, id: Id| -> Result<Option<Id>> {
        let Some(commit) = graph::load_commit(store, id)? else {
            return Ok(None);
        };
        let Some(parent) = commit.parents.first() else {
            return Ok(None);
        };
        Ok(graph::load_commit(store, *parent)?.map(|parent| parent.root_tree))
    };
    let resolve_for = |store: &mut Store, index: usize| -> Result<Option<Id>> {
        if let Some(resolved) = &pre_resolved {
            if index < resolved.len() {
                return Ok(Some(resolved[index]));
            }
        }
        graph::resolve_revision(store, &view, &revisions[index])
    };
    let (old_tree, new_tree) = match revisions.len() {
        2 => {
            let Some(a) = resolve_for(&mut store, 0)? else {
                return Err(Error::new("unknown revision"));
            };
            let Some(b) = resolve_for(&mut store, 1)? else {
                return Err(Error::new("unknown revision"));
            };
            (tree_of(&mut store, a)?, tree_of(&mut store, b)?)
        }
        1 => {
            let Some(a) = resolve_for(&mut store, 0)? else {
                return Err(Error::new("unknown revision"));
            };
            (parent_tree_of(&mut store, a)?, tree_of(&mut store, a)?)
        }
        _ => match ops::working_copy_id(&view) {
            Some(working) => (
                parent_tree_of(&mut store, working)?,
                tree_of(&mut store, working)?,
            ),
            None => (None, None),
        },
    };
    let filter = path_filter
        .as_ref()
        .map(|value| value.as_bytes())
        .unwrap_or(b"");
    let mut buffer = Vec::new();
    let count = Collector::new(&mut buffer).render(&mut store, old_tree, new_tree, true, filter)?;
    let rendered = String::from_utf8_lossy(&buffer).into_owned();
    output::pager_output(&root, &rendered, count > 0 && !all);
    Ok(0)
}

pub fn new_change(arguments: &[String]) -> Result<u8> {
    let mut revisions = Vec::new();
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            revisions.push(argument.clone());
        }
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let working_copy = ops::working_copy_id(txn.view());
    let working_commit = match working_copy {
        Some(id) => Some(
            graph::load_commit(&mut store, id)?
                .ok_or_else(|| Error::new("cannot read working-copy commit"))?,
        ),
        None => None,
    };
    let (parents, root_tree, old_root) = if revisions.is_empty() {
        let working_copy = working_copy.ok_or_else(|| Error::new("no working-copy commit"))?;
        let loaded = working_commit
            .as_ref()
            .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
        let base = guard::parent_for_new_change(
            &mut store,
            txn.view(),
            loaded,
            working_copy,
            "starting a new change",
        )?;
        if base != working_copy {
            ops::move_bookmarks(txn.view_mut(), working_copy, base);
        }
        (vec![base], loaded.root_tree, Some(loaded.root_tree))
    } else {
        let mut parents = Vec::new();
        let mut root_tree = None;
        let mut included_working = false;
        for revision in &revisions {
            let mut resolved = graph::resolve_revision(&mut store, txn.view(), revision)?
                .ok_or_else(|| Error::new("unknown revision"))?;
            if Some(resolved) == working_copy {
                let loaded = working_commit
                    .as_ref()
                    .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
                let base = guard::parent_for_new_change(
                    &mut store,
                    txn.view(),
                    loaded,
                    resolved,
                    "starting a new change",
                )?;
                if base != resolved {
                    ops::move_bookmarks(txn.view_mut(), resolved, base);
                }
                resolved = base;
                included_working = true;
            }
            if !parents.contains(&resolved) {
                parents.push(resolved);
            }
            if root_tree.is_none() {
                root_tree =
                    graph::load_commit(&mut store, resolved)?.map(|commit| commit.root_tree);
            }
        }
        let old_root = match working_copy {
            Some(id) => graph::load_commit(&mut store, id)?.map(|commit| commit.root_tree),
            None => None,
        };
        if let (Some(id), Some(commit)) = (working_copy, working_commit.as_ref())
            && !included_working
        {
            guard::prepare_abandon(
                &mut store,
                txn.view_mut(),
                commit,
                id,
                "starting a new change",
            )?;
        }
        (
            parents,
            root_tree.ok_or_else(|| Error::new("unknown revision"))?,
            old_root,
        )
    };
    let signature = identity::signature(&root);
    let commit = Commit {
        version: 1,
        parents,
        root_tree,
        change_id: identity::random_change_id(),
        author: signature.clone(),
        committer: signature,
        message: Vec::new(),
        renames_state: commit::RENAMES_RECORDED,
        renames: Vec::new(),
        extra: Vec::new(),
    };
    let new_id = txn.add_object(TYPE_COMMIT, commit::encode(&commit));
    if let Some(working_copy) = working_copy {
        ops::remove_head(txn.view_mut(), working_copy);
    }
    ops::set_workspace(txn.view_mut(), new_id);
    ops::rebuild_heads(txn.view_mut());
    txn.finish("new")?;
    store.refresh()?;
    mark_native(&root, new_id);
    if !revisions.is_empty() {
        crate::worktree::checkout::materialize(&root, &mut store, old_root, root_tree)?;
    }
    Ok(0)
}

fn mark_native(root: &Path, id: Id) {
    let path = layout::git_map_dir(root).join("native");
    core::append_file(&path, format!("{}\n", id.to_hex()).as_bytes());
}

fn describe_impl(
    root: &Path,
    store: &mut Store,
    message: &str,
    require_changes: bool,
    start_new: bool,
) -> Result<u8> {
    snapshot::run_with(root, store)?;
    let mut txn = Txn::begin(root, store)?;
    let working_copy =
        ops::working_copy_id(txn.view()).ok_or_else(|| Error::new("no working-copy commit"))?;
    let loaded = graph::load_commit(store, working_copy)?
        .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
    let changed = graph::has_changes(store, &loaded)?;
    let same = loaded.message == message.as_bytes();
    if !changed && (require_changes || same) {
        if require_changes {
            output::info_prefix();
            println!("nothing to commit, working copy clean");
            return Ok(2);
        }
        return Ok(0);
    }
    let signature = identity::signature(root);
    let mut updated = loaded;
    updated.committer = signature.clone();
    if !changed {
        updated.author = signature.clone();
    }
    updated.message = message.as_bytes().to_vec();
    let encoded = commit::encode(&updated);
    let new_id = txn.add_object(TYPE_COMMIT, encoded);
    ops::remove_head(txn.view_mut(), working_copy);
    ops::move_bookmarks(txn.view_mut(), working_copy, new_id);
    ops::move_tags(txn.view_mut(), working_copy, new_id);
    if let Some(current) = core::current_bookmark_name(root)
        && ops::find_bookmark(txn.view(), current.as_bytes()).is_some()
    {
        ops::set_bookmark_target(txn.view_mut(), current.as_bytes(), new_id);
    }
    ops::set_workspace(txn.view_mut(), new_id);
    ops::rebuild_heads(txn.view_mut());
    if start_new {
        let view = txn.view().clone();
        let next = Commit {
            version: 1,
            parents: vec![new_id],
            root_tree: updated.root_tree,
            change_id: identity::random_change_id(),
            author: signature.clone(),
            committer: signature,
            message: Vec::new(),
            renames_state: commit::RENAMES_RECORDED,
            renames: Vec::new(),
            extra: Vec::new(),
        };
        let next_id = txn.add_object(TYPE_COMMIT, commit::encode(&next));
        ops::remove_head(txn.view_mut(), new_id);
        ops::set_workspace(txn.view_mut(), next_id);
        ops::rebuild_heads(txn.view_mut());
        let next_view = txn.view().clone();
        txn.finish_chain(vec![
            (view, "describe".to_string()),
            (next_view, "new".to_string()),
        ])?;
        store.refresh()?;
        mark_native(root, new_id);
        mark_native(root, next_id);
        return Ok(0);
    }
    txn.finish("describe")?;
    store.refresh()?;
    mark_native(root, new_id);
    Ok(0)
}

pub fn describe(arguments: &[String]) -> Result<u8> {
    let parts = super::args::parse_message(arguments, 0)?;
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    describe_impl(&root, &mut store, &output::join_args(&parts), false, false)
}

pub fn commit(arguments: &[String]) -> Result<u8> {
    let mut parts = super::args::parse_message(arguments, 0)?;
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    if output::message_is_blank(&parts) && core::stdin_is_terminal() {
        if let Some(edited) = edit_message(&root, &output::join_args(&parts))? {
            if edited.is_empty() {
                return Err(Error::new("commit requires a non-empty message (-message)"));
            }
            parts = vec![edited];
        }
    }
    if output::message_is_blank(&parts) {
        return Err(Error::new("commit requires a non-empty message (-message)"));
    }
    let mut store = Store::open(&root)?;
    let status = describe_impl(&root, &mut store, &output::join_args(&parts), true, true)?;
    if status == 2 { Ok(0) } else { Ok(status) }
}

fn edit_message(root: &Path, initial: &str) -> Result<Option<String>> {
    let file = layout::tmp_dir(root).join("commit-message.txt");
    let mut body = initial.to_string();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str("\n# Enter a commit message. Lines starting with '#' are ignored.\n");
    if !core::write_file(&file, body.as_bytes()) {
        return Err(Error::new("cannot write message file"));
    }
    if !core::run_editor(root, &[], Some(&file)) {
        let _ = core::remove_file(&file);
        return Err(Error::new("editor exited with an error"));
    }
    let data = core::read_file_opt(&file, 0);
    let _ = core::remove_file(&file);
    let Some(data) = data else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&data);
    let mut lines = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim_start_matches([' ', '\t', '\r']);
        if trimmed.starts_with('#') || trimmed.is_empty() && raw.trim().is_empty() {
            lines.push(String::new());
        } else {
            lines.push(raw.trim_start_matches([' ', '\t', '\r']).to_string());
        }
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    while lines.first().is_some_and(|line| line.is_empty()) {
        lines.remove(0);
    }
    Ok(Some(lines.join("\n")))
}

pub fn amend(arguments: &[String]) -> Result<u8> {
    let mut revision = String::new();
    let mut parts = Vec::new();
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
            parts.push(arguments[index].clone());
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else if revision.is_empty() {
            revision = argument.clone();
        } else {
            parts.push(argument.clone());
        }
        index += 1;
    }
    if revision.is_empty() {
        return Err(Error::new("amend requires a revision"));
    }
    if output::message_is_blank(&parts) {
        return Err(Error::new("amend requires a non-empty message (-message)"));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let mut txn = Txn::begin(&root, &mut store)?;
    let target = graph::resolve_revision(&mut store, txn.view(), &revision)?
        .ok_or_else(|| Error::new("unknown revision"))?;
    let mut pushed_roots = Vec::new();
    for reference in &txn.view().remote_refs {
        pushed_roots.push(reference.target);
    }
    if !pushed_roots.is_empty()
        && graph::collect_commits(&mut store, &pushed_roots)?.contains(&target)
    {
        return Err(Error::new("cannot amend a revision that has been pushed"));
    }
    let target_loaded = graph::load_commit(&mut store, target)?
        .ok_or_else(|| Error::new("cannot read revision"))?;
    let message = output::join_args(&parts);
    if target_loaded.message == message.as_bytes() {
        output::info_prefix();
        println!("message unchanged");
        return Ok(0);
    }
    let mut remaining = graph::all_commits(&mut store, txn.view())?;
    let mut old_ids = Vec::new();
    let mut new_ids = Vec::new();
    let signature = identity::signature(&root);
    let mut rewritten = false;
    let mut failed = false;
    while !remaining.is_empty() && !failed {
        let ready = remaining.iter().position(|id| {
            if *id == target {
                return true;
            }
            graph::load_commit(&mut store, *id)
                .ok()
                .flatten()
                .is_some_and(|commit| commit.parents.iter().any(|parent| old_ids.contains(parent)))
        });
        let Some(position) = ready else {
            break;
        };
        let chosen = remaining.remove(position);
        let Some(loaded) = graph::load_commit(&mut store, chosen)? else {
            failed = true;
            break;
        };
        let new_parents: Vec<Id> = loaded
            .parents
            .iter()
            .map(|parent| {
                old_ids
                    .iter()
                    .position(|value| value == parent)
                    .map(|index| new_ids[index])
                    .unwrap_or(*parent)
            })
            .collect();
        let mut commit = loaded;
        commit.parents = new_parents;
        commit.committer = signature.clone();
        if chosen == target {
            commit.message = message.as_bytes().to_vec();
        }
        let new_id = txn.add_object(TYPE_COMMIT, commit::encode(&commit));
        old_ids.push(chosen);
        new_ids.push(new_id);
        if chosen == target {
            rewritten = true;
        }
    }
    if failed || !rewritten {
        return Err(Error::new("cannot amend revision"));
    }
    for bookmark in &mut txn.view_mut().bookmarks {
        remap(&old_ids, &new_ids, &mut bookmark.targets.adds);
        remap(&old_ids, &new_ids, &mut bookmark.targets.removes);
    }
    for tag in &mut txn.view_mut().tags {
        if let Some(mapped) = mapped(&old_ids, &new_ids, tag.target) {
            tag.target = mapped;
        }
    }
    for workspace in &mut txn.view_mut().working_copies {
        if let Some(mapped) = mapped(&old_ids, &new_ids, workspace.target) {
            workspace.target = mapped;
        }
    }
    for reference in &mut txn.view_mut().remote_refs {
        if let Some(mapped) = mapped(&old_ids, &new_ids, reference.target) {
            reference.target = mapped;
        }
    }
    ops::rebuild_heads(txn.view_mut());
    txn.finish(&format!("amend {revision}"))?;
    for id in new_ids {
        mark_native(&root, id);
    }
    Ok(0)
}

fn mapped(old: &[Id], new: &[Id], id: Id) -> Option<Id> {
    old.iter()
        .position(|value| *value == id)
        .map(|index| new[index])
}

fn remap(old: &[Id], new: &[Id], ids: &mut [Option<Id>]) {
    for value in ids {
        if let Some(id) = *value
            && let Some(mapped) = mapped(old, new, id)
        {
            *value = Some(mapped);
        }
    }
}

pub fn op(arguments: &[String]) -> Result<u8> {
    let Some(sub) = arguments.first() else {
        return Err(Error::new(
            "expected an op subcommand (log, restore, revert)",
        ));
    };
    match sub.as_str() {
        "log" | "l" => op_log(),
        "restore" => op_restore(arguments.get(1)),
        "revert" => op_revert(arguments.get(1)),
        _ => Err(Error::new(format!("unknown op subcommand: {sub}"))),
    }
}

struct OperationRecord {
    id: Id,
    operation: crate::object::view::Operation,
}

fn collect_operations(store: &mut Store, heads: &[Id]) -> Vec<OperationRecord> {
    let mut output = Vec::new();
    let mut seen = Vec::new();
    let mut stack: Vec<Id> = heads.iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        let Ok(Some(operation)) = store.operation(id) else {
            continue;
        };
        for parent in &operation.parents {
            if !seen.contains(parent) {
                stack.push(*parent);
            }
        }
        output.push(OperationRecord { id, operation });
    }
    output
}

fn op_log() -> Result<u8> {
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    let heads = ops::read_heads(&root)?;
    let mut records = collect_operations(&mut store, &heads);
    records.sort_by(|left, right| right.operation.end.millis.cmp(&left.operation.end.millis));
    for record in records {
        let marker = if heads.contains(&record.id) { "@" } else { " " };
        println!(
            "{} {} {} {}",
            marker,
            record.id.short(),
            crate::time::format_utc(record.operation.end.millis / 1000),
            String::from_utf8_lossy(&record.operation.description)
        );
    }
    Ok(0)
}

fn resolve_operation(records: &[OperationRecord], text: &str) -> Option<usize> {
    let mut found = None;
    let mut count = 0;
    for (index, record) in records.iter().enumerate() {
        if record.id.to_hex().starts_with(text) {
            found = Some(index);
            count += 1;
        }
    }
    if count == 1 { found } else { None }
}

fn write_view(
    root: &Path,
    store: &mut Store,
    next: crate::object::view::View,
    description: &str,
) -> Result<u8> {
    let mut txn = Txn::begin(root, store)?;
    let old_tree = working_tree(store, txn.view())?;
    let new_tree = working_tree(store, &next)?;
    *txn.view_mut() = next;
    txn.finish(description)?;
    crate::worktree::checkout::materialize_optional(root, store, old_tree, new_tree)?;
    Ok(0)
}

fn working_tree(store: &mut Store, view: &crate::object::view::View) -> Result<Option<Id>> {
    let Some(working) = ops::working_copy_id(view) else {
        return Ok(None);
    };
    Ok(graph::load_commit(store, working)?.map(|commit| commit.root_tree))
}

fn op_restore(id: Option<&String>) -> Result<u8> {
    let id = id.ok_or_else(|| Error::new("op restore requires an operation id"))?;
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let heads = ops::read_heads(&root)?;
    let records = collect_operations(&mut store, &heads);
    let target = resolve_operation(&records, id).ok_or_else(|| Error::new("unknown operation"))?;
    let view = store
        .view(records[target].operation.view)?
        .ok_or_else(|| Error::new("cannot read operation view"))?;
    write_view(&root, &mut store, view, "op restore")
}

fn op_revert(id: Option<&String>) -> Result<u8> {
    let id = id.ok_or_else(|| Error::new("op revert requires an operation id"))?;
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let heads = ops::read_heads(&root)?;
    let records = collect_operations(&mut store, &heads);
    let target = resolve_operation(&records, id).ok_or_else(|| Error::new("unknown operation"))?;
    let operation = &records[target].operation;
    let mut view = crate::object::view::View::default();
    if let Some(parent) = operation.parents.first()
        && let Some(parent) = store.operation(*parent)?
        && let Some(parent_view) = store.view(parent.view)?
    {
        view = parent_view;
    }
    write_view(&root, &mut store, view, "op revert")
}

pub fn undo() -> Result<u8> {
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    snapshot::run(&root)?;
    let mut store = Store::open(&root)?;
    let heads = ops::read_heads(&root)?;
    if heads.is_empty() {
        return Err(Error::new("no operations to undo"));
    }
    let mut records = collect_operations(&mut store, &heads);
    records.sort_by(|left, right| right.operation.end.millis.cmp(&left.operation.end.millis));
    let Some(latest) = records.first() else {
        return Err(Error::new("cannot resolve undo target"));
    };
    let mut view = crate::object::view::View::default();
    if let Some(parent) = latest.operation.parents.first() {
        let parent = store
            .operation(*parent)?
            .ok_or_else(|| Error::new("cannot resolve undo target"))?;
        view = store
            .view(parent.view)?
            .ok_or_else(|| Error::new("cannot resolve undo target"))?;
    }
    write_view(&root, &mut store, view, "undo")
}
