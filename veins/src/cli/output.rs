use crate::core;

pub fn enabled() -> bool {
    core::colors_enabled()
}

fn style(text: &str, code: &str) -> String {
    if enabled() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

pub fn print_styled(code: &str, text: &str) {
    if enabled() {
        print!("\x1b[{code}m{text}\x1b[0m");
    } else {
        print!("{text}");
    }
}

pub fn error_prefix() {
    if enabled() {
        print!("\x1b[1m\x1b[31merror\x1b[0m: ");
    } else {
        print!("error: ");
    }
}

pub fn warning_prefix() {
    if enabled() {
        print!("\x1b[1m\x1b[33mwarning\x1b[0m: ");
    } else {
        print!("warning: ");
    }
}

pub fn info_prefix_text() -> &'static str {
    if enabled() {
        "\x1b[36minfo\x1b[0m: "
    } else {
        "info: "
    }
}

pub fn info_prefix() {
    print!("{}", info_prefix_text());
}

pub fn red(text: &str) -> String {
    style(text, "31")
}

pub fn green(text: &str) -> String {
    style(text, "32")
}

pub fn cyan(text: &str) -> String {
    style(text, "36")
}

pub fn dim(text: &str) -> String {
    style(text, "2")
}

pub fn styled(text: &str, code: &str) -> String {
    style(text, code)
}

pub fn blue(text: &str) -> String {
    style(text, "34")
}

pub fn magenta(text: &str) -> String {
    style(text, "35")
}

pub fn bold(text: &str) -> String {
    style(text, "1")
}

pub fn bold_red(text: &str) -> String {
    style(text, "1;31")
}

pub fn bold_cyan(text: &str) -> String {
    if enabled() {
        format!("\x1b[1m\x1b[96m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

const BRANCH_COLORS: [&str; 5] = ["36", "35", "33", "32", "34"];

pub fn branch(depth: usize, text: &str) -> String {
    style(text, BRANCH_COLORS[depth % BRANCH_COLORS.len()])
}

pub fn print_cell(text: &str, width: usize) {
    print!("{text}");
    for _ in text.chars().count()..width {
        print!(" ");
    }
}

pub fn open_repo() -> Option<std::path::PathBuf> {
    crate::store::layout::discover(std::path::Path::new(".")).ok()
}

pub fn status_path(path: &[u8], cwd_rel: &str) -> String {
    let path = String::from_utf8_lossy(path);
    if cwd_rel.is_empty() {
        return path.into_owned();
    }
    let current: Vec<&str> = cwd_rel
        .split('/')
        .filter(|value| !value.is_empty())
        .collect();
    let target: Vec<&str> = path.split('/').collect();
    let mut common = 0;
    while common < current.len() && common < target.len() && current[common] == target[common] {
        common += 1;
    }
    let mut output = String::new();
    for _ in common..current.len() {
        output.push_str("../");
    }
    output.push_str(&target[common..].join("/"));
    output
}

pub fn join_args(parts: &[String]) -> String {
    parts.join(" ")
}

pub fn message_is_blank(parts: &[String]) -> bool {
    parts
        .iter()
        .flat_map(|part| part.bytes())
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
}

pub fn pager_output(root: &std::path::Path, text: &str, pager: bool) {
    if pager && core::stdout_is_terminal() {
        core::run_pager(root, text);
    } else {
        print!("{text}");
    }
}
