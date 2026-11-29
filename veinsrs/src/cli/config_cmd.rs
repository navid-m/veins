use std::collections::BTreeMap;
use std::path::Path;

use crate::core;
use crate::error::{Error, Result};
use crate::store::layout;

pub fn run(arguments: &[String]) -> Result<u8> {
    if arguments.len() == 1 && matches!(arguments[0].as_str(), "help" | "-h" | "-help") {
        usage();
        return Ok(0);
    }
    let mut global = false;
    let mut list = false;
    let mut unset = false;
    let mut show_defaults = false;
    let mut internal = false;
    let mut end_flags = false;
    let mut positional = Vec::new();
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && (argument == "-global" || argument == "-g") {
            global = true;
        } else if !end_flags && (argument == "-list" || argument == "-l") {
            list = true;
        } else if !end_flags && argument == "-unset" {
            unset = true;
        } else if !end_flags && (argument == "-d" || argument == "-defaults") {
            show_defaults = true;
        } else if !end_flags && (argument == "-i" || argument == "-internal") {
            internal = true;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            positional.push(argument.clone());
        }
    }
    if show_defaults {
        if list || unset || !positional.is_empty() {
            return Err(Error::new("cfg -d takes no operands"));
        }
        return defaults(internal);
    }
    if internal {
        return Err(Error::new("cfg -i requires -d"));
    }
    if positional.len() == 1 && matches!(positional[0].as_str(), "list" | "ls") {
        list = true;
        positional.clear();
    } else if positional.len() == 2 && positional[0] == "get" {
        positional.remove(0);
    } else if positional.len() == 3 && positional[0] == "set" {
        positional.remove(0);
    } else if positional.len() == 2 && matches!(positional[0].as_str(), "unset" | "rm" | "remove") {
        unset = true;
        positional.remove(0);
    }
    if list {
        if !positional.is_empty() {
            return Err(Error::new("cfg list takes no operands"));
        }
    } else if unset {
        if positional.len() != 1 {
            return Err(Error::new("cfg unset requires one key"));
        }
    } else if positional.len() > 2 {
        return Err(Error::new("cfg accepts a key and one value"));
    }
    let root = if global {
        None
    } else {
        Some(layout::discover(Path::new(".")).map_err(|_| Error::new("not a veins repository"))?)
    };
    if list {
        return list_entries(root.as_deref(), global);
    }
    if unset {
        return unset_entry(root.as_deref(), global, &positional[0]);
    }
    match positional.len() {
        0 => list_entries(root.as_deref(), global),
        1 => get_entry(root.as_deref(), global, &positional[0]),
        _ => set_entry(root.as_deref(), global, &positional[0], &positional[1]),
    }
}

fn usage() {
    println!("usage: vn cfg [<key>] [<value>]");
    println!("       vn cfg [<get|set|unset|list>] [<key>] [<value>]");
    println!("       vn cfg -list");
    println!("       vn cfg -d [-i]");
    println!("       vn cfg -unset <key>");
    println!();
    println!("read and write local repository configuration");
}

fn defaults(internal: bool) -> Result<u8> {
    let mut values = BTreeMap::from([
        ("core.editor", "(unset)"),
        ("core.pager", "(unset)"),
        ("editor", "vi"),
        ("log.default_amount", "20"),
        ("merge.adjacent", "strict"),
        ("pager", "less -R"),
        ("rename.autodetect", "similar"),
        ("user.email", "(unset)"),
        ("user.name", "(unset)"),
    ]);
    if internal {
        values.insert("bookmark.current", "(unset)");
        values.insert("promisor", "(unset)");
        values.insert("remote.<name>.key", "(unset)");
        values.insert("remote.<name>.tls-pin", "(unset)");
        values.insert("remote.<name>.url", "(unset)");
        values.insert("remote.current", "(unset)");
        values.insert("remote.default", "(unset)");
    }
    for (key, value) in values {
        print!("{key} = {value}");
        if let Some(current) = core::user_config_value(key) {
            print!(" (current: {current})");
        }
        println!();
    }
    Ok(0)
}

fn repo_entries(root: &Path) -> BTreeMap<String, String> {
    let Some(data) = core::read_file_opt(&layout::config_path(root), 0) else {
        return BTreeMap::new();
    };
    let text = String::from_utf8_lossy(&data);
    let mut output = BTreeMap::new();
    for raw in text.lines() {
        let line = core::trim_str(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = core::trim_str(key);
        if !key.is_empty() {
            output.insert(key.to_string(), core::trim_str(value).to_string());
        }
    }
    output
}

fn list_entries(root: Option<&Path>, global: bool) -> Result<u8> {
    let entries = if global {
        core::user_config_entries()
    } else {
        repo_entries(root.ok_or_else(|| Error::new("not a veins repository"))?)
    };
    for (key, value) in entries {
        println!("{key} = {value}");
    }
    Ok(0)
}

fn get_value(root: Option<&Path>, global: bool, key: &str) -> Option<String> {
    if global {
        core::user_config_value(key)
    } else {
        core::repo_config_value(root?, key)
    }
}

fn get_entry(root: Option<&Path>, global: bool, key: &str) -> Result<u8> {
    let Some(value) = get_value(root, global, key) else {
        return Err(Error::new(format!("unknown config key: {key}")));
    };
    println!("{value}");
    Ok(0)
}

fn set_entry(root: Option<&Path>, global: bool, key: &str, value: &str) -> Result<u8> {
    let ok = if global {
        core::user_config_set(key, value)
    } else {
        core::repo_config_set(
            root.ok_or_else(|| Error::new("not a veins repository"))?,
            key,
            value,
        )
    };
    if !ok {
        return Err(Error::new(format!(
            "cannot write {} config",
            if global { "user" } else { "repository" }
        )));
    }
    Ok(0)
}

fn unset_entry(root: Option<&Path>, global: bool, key: &str) -> Result<u8> {
    let ok = if global {
        core::user_config_remove(key)
    } else {
        core::repo_config_remove(
            root.ok_or_else(|| Error::new("not a veins repository"))?,
            key,
        )
    };
    if !ok {
        return Err(Error::new(format!(
            "cannot write {} config",
            if global { "user" } else { "repository" }
        )));
    }
    Ok(0)
}
