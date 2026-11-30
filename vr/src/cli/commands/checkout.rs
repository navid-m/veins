use std::path::Path;

use crate::cli::args;
use crate::error::Result;
use crate::store::layout;
use crate::worktree::checkout;

pub fn run(arguments: &[String]) -> Result<u8> {
    let mut revision = String::new();
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && args::is_flag(argument) {
            return Err(crate::Error::new(format!("unknown flag: {argument}")));
        } else if revision.is_empty() {
            revision = argument.clone();
        }
    }
    let root = layout::discover(Path::new("."))?;
    checkout::run(&root, &revision)?;
    Ok(0)
}
