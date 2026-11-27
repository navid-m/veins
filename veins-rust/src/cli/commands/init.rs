use std::path::Path;

use crate::cli::args;
use crate::error::Result;
use crate::store::layout;

pub fn run(arguments: &[String]) -> Result<u8> {
    let mut path = ".";
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && args::is_flag(argument) {
            return Err(crate::Error::new(format!("unknown flag: {argument}")));
        } else {
            path = argument;
        }
    }
    let root = layout::init(Path::new(path))?;
    println!("info: initialized veins repository at {}", root.display());
    Ok(0)
}
