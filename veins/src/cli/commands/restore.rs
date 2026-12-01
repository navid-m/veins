use std::collections::HashSet;

use crate::cli::args;
use crate::cli::output;
use crate::error::{Error, Result};
use crate::object::path::valid_path;
use crate::object::tree::{self, KIND_CONFLICT, KIND_EXECUTABLE, KIND_FILE, KIND_SYMLINK};
use crate::store::graph;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::{checkout, pathspec, snapshot};

pub fn run(arguments: &[String]) -> Result<u8> {
    let mut revision = String::new();
    let mut operands = Vec::new();
    let mut end_flags = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && matches!(argument.as_str(), "-r" | "-rev") {
            index += 1;
            if index >= arguments.len() {
                return Err(Error::new(format!("{argument} requires a revision")));
            }
            revision = arguments[index].clone();
        } else if !end_flags && args::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            operands.push(argument.clone());
        }
        index += 1;
    }
    if operands.is_empty() {
        return Err(Error::new("rst requires at least one path"));
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    let view =
        ops::current_view(&root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
    let working_copy =
        ops::working_copy_id(&view).ok_or_else(|| Error::new("no working-copy commit"))?;
    let working_commit = graph::load_commit(&mut store, working_copy)?
        .ok_or_else(|| Error::new("cannot read working-copy commit"))?;
    let (target, source) = if revision.is_empty() {
        let parent = working_commit
            .parents
            .first()
            .copied()
            .ok_or_else(|| Error::new("working copy has no parent revision to restore from"))?;
        (parent, "parent".to_string())
    } else {
        let target = graph::resolve_revision(&mut store, &view, &revision)?
            .ok_or_else(|| Error::new(format!("unknown revision: {revision}")))?;
        (target, revision.clone())
    };
    let target_commit = graph::load_commit(&mut store, target)?
        .ok_or_else(|| Error::new("cannot read revision"))?;
    let entries = tree::flatten(&mut store, target_commit.root_tree)?;
    let cwd = pathspec::cwd_relative(&root)
        .ok_or_else(|| Error::new("cannot determine current directory"))?;
    let mut selectors = Vec::new();
    for argument in &operands {
        let Some(normalized) = pathspec::pathspec_normalize(&root, &cwd, argument) else {
            return Err(Error::new(format!(
                "path is outside the repository: {argument}"
            )));
        };
        if !normalized.is_empty() && !valid_path(normalized.as_bytes()) {
            return Err(Error::new(format!("invalid path: {argument}")));
        }
        if !selectors.contains(&normalized) {
            selectors.push(normalized);
        }
    }
    let mut matched = vec![false; selectors.len()];
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for entry in entries {
        for (index, selector) in selectors.iter().enumerate() {
            if !pathspec::selector_matches(selector, &entry.path) {
                continue;
            }
            matched[index] = true;
            if matches!(
                entry.kind,
                KIND_FILE | KIND_EXECUTABLE | KIND_SYMLINK | KIND_CONFLICT
            ) && seen.insert(entry.path.clone())
            {
                selected.push(entry.clone());
            }
            break;
        }
    }
    if let Some(index) = matched.iter().position(|value| !*value) {
        return Err(Error::new(format!(
            "path not found in {source}: {}",
            selectors[index]
        )));
    }
    if selected.is_empty() {
        output::info_prefix();
        println!("nothing to restore from {source}");
        return Ok(0);
    }
    let restored = checkout::restore_entries(&root, &mut store, &selected)?;
    snapshot::run(&root)?;
    output::info_prefix();
    println!("restored {restored} path(s) from {source}");
    Ok(0)
}
