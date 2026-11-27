pub mod args;
pub mod commands;

use crate::Result;

pub fn run(arguments: &[String]) -> u8 {
    match dispatch(arguments) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    }
}

fn dispatch(arguments: &[String]) -> Result<u8> {
    let Some(command) = arguments.first() else {
        usage();
        return Ok(1);
    };
    let rest = &arguments[1..];
    match command.as_str() {
        "init" => commands::init::run(rest),
        "status" | "stat" => commands::status::run(),
        "log" => commands::log::run(rest),
        "go" | "commit" => commands::commit::run(rest),
        "co" | "checkout" => commands::checkout::run(rest),
        "bmk" => commands::bookmark::run(rest),
        "self-test" => commands::selftest::run(),
        "version" | "-version" => commands::version::run(),
        "help" | "-help" | "-h" => {
            usage();
            Ok(0)
        }
        _ => Err(crate::Error::new(format!("unknown command: {command}"))),
    }
}

fn usage() {
    println!("usage: vn <command> [options]");
    println!();
    println!("commands:");
    println!("  init [path]               create a repository");
    println!("  status                    show working-copy changes");
    println!("  log [-rev <rev>]          show history");
    println!("  go -message <message>     commit the working copy");
    println!("  co [rev]                  check out a revision");
    println!("  bmk set|ls|rm             manage bookmarks");
    println!("  self-test                 run format self-tests");
    println!("  version                   print version information");
}
