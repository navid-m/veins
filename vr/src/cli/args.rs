use crate::error::{Error, Result};

pub fn is_flag(argument: &str) -> bool {
    argument.starts_with('-') && argument != "-"
}

pub fn join(parts: &[String]) -> String {
    parts.join(" ")
}

pub fn message_is_blank(parts: &[String]) -> bool {
    parts
        .iter()
        .flat_map(|part| part.bytes())
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
}

pub fn parse_message(args: &[String], start: usize) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    let mut end_flags = false;
    let mut index = start;
    while index < args.len() {
        let argument = &args[index];
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && (argument == "-m" || argument == "-message") {
            index += 1;
            if index >= args.len() {
                return Err(Error::new(format!("{argument} requires a message")));
            }
            parts.push(args[index].clone());
        } else if !end_flags && is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            parts.push(argument.clone());
        }
        index += 1;
    }
    Ok(parts)
}
