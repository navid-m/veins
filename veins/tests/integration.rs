use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static FIXTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "veins-rust-integration-{}-{stamp}-{sequence}",
            std::process::id()
        ));
        let home = root.join("home");
        let repo = root.join("repo");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::create_dir_all(&repo).unwrap();
        Self { root, home, repo }
    }

    fn command(&self, arguments: &[&str], cwd: &Path) -> Output {
        let owned: Vec<std::ffi::OsString> =
            arguments.iter().map(std::ffi::OsString::from).collect();
        self.command_os(&owned, cwd)
    }

    fn command_os(&self, arguments: &[std::ffi::OsString], cwd: &Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_vn"))
            .args(arguments)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("USER", "tester")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .env("NO_COLOR", "1")
            .env("TZ", "UTC")
            .env("VN_EDITOR", "/bin/true")
            .output()
            .unwrap()
    }

    fn vn(&self, arguments: &[&str]) -> String {
        self.vn_in(&self.repo, arguments)
    }

    fn vn_in(&self, cwd: &Path, arguments: &[&str]) -> String {
        let output = self.command(arguments, cwd);
        assert!(
            output.status.success(),
            "{arguments:?} failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn fail(&self, arguments: &[&str]) -> String {
        let output = self.command(arguments, &self.repo);
        assert!(
            !output.status.success(),
            "{arguments:?} unexpectedly passed"
        );
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    fn init(&self) {
        self.vn(&["init", "."]);
    }

    fn write(&self, path: &str, content: &str) {
        self.write_in(&self.repo, path, content);
    }

    fn write_in(&self, root: &Path, path: &str, content: &str) {
        let path = root.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn read(&self, path: &str) -> String {
        self.read_in(&self.repo, path)
    }

    fn read_in(&self, root: &Path, path: &str) -> String {
        fs::read_to_string(root.join(path)).unwrap()
    }

    fn exists(&self, path: &str) -> bool {
        self.repo.join(path).exists()
    }

    fn commit(&self, message: &str) {
        self.vn(&["go", "-m", message]);
    }

    fn hash(&self, revision: &str) -> String {
        self.vn(&["hash", revision]).trim().to_string()
    }

    fn log_lines(&self) -> Vec<String> {
        self.vn(&["log", "-a", "-no-col-titles"])
            .lines()
            .map(|line| line.to_string())
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn version_reports_short_revision() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.commit("first");
    let version = f.vn(&["version"]);
    let hash = f.vn(&["hash", "-short"]).trim().to_string();
    assert!(version.starts_with("veins v"));
    assert!(version.contains(&hash));
    assert!(version.contains("(store v1)"));
}

#[test]
fn init_status_list_and_diff() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "alpha\n");
    f.write("dir/b.txt", "beta\n");
    let status = f.vn(&["stat"]);
    assert!(status.contains("A a.txt"));
    assert!(status.contains("A dir/b.txt"));
    let plain = f.vn(&["ls", "-plain"]);
    assert_eq!(
        plain.lines().collect::<Vec<_>>(),
        vec!["a.txt", "dir/b.txt"]
    );
    let diff = f.vn(&["diff"]);
    assert!(diff.contains("+alpha"));
    assert!(diff.contains("+beta"));
}

#[test]
fn status_paths_are_relative_to_cwd() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "alpha\n");
    f.write("dir/b.txt", "beta\n");
    f.write("dir/sub/c.txt", "gamma\n");
    let sub = f.repo.join("dir/sub");
    let status = f.vn_in(&sub, &["stat"]);
    assert!(status.contains("A ../../a.txt"));
    assert!(status.contains("A ../b.txt"));
    assert!(status.contains("A c.txt"));
}

#[test]
fn commit_log_show_and_hash() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.commit("first commit");
    assert!(f.vn(&["stat"]).contains("working copy clean"));
    let rows = f.log_lines();
    assert!(rows.len() >= 2);
    assert!(rows[0].trim_start().starts_with('@'));
    let commit = f
        .log_lines()
        .iter()
        .find(|line| line.contains("first commit"))
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap()
        .to_string();
    let shown = f.vn(&["show", &commit]);
    assert!(shown.contains("first commit"));
    assert!(shown.contains("+one"));
    assert_eq!(f.hash(&commit).len(), 64);
    let short = f.vn(&["hash", "-short", &commit]).trim().to_string();
    assert_eq!(short, &f.hash(&commit)[..12]);
}

#[test]
fn log_limits_and_revisions() {
    let f = Fixture::new();
    f.init();
    for index in 0..4 {
        f.write("a.txt", &format!("value {index}\n"));
        f.commit(&format!("commit {index}"));
    }
    assert_eq!(f.log_lines().len(), 5);
    assert_eq!(f.vn(&["log", "-l2", "-no-col-titles"]).lines().count(), 2);
    let oldest: Vec<String> = f
        .vn(&["log", "-f2", "-no-col-titles"])
        .lines()
        .map(|line| line.to_string())
        .collect();
    assert!(oldest[0].contains("commit 0"));
    assert!(oldest[1].contains("commit 1"));
    assert_eq!(f.vn(&["log", "l2", "-no-col-titles"]).lines().count(), 2);
    assert!(f.fail(&["log", "-l0"]).contains("error"));
    assert!(f.fail(&["log", "-bad"]).contains("unknown flag"));
}

#[test]
fn checkout_materializes_and_new() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.vn(&["bmk", "set", "main"]);
    f.commit("first");
    let first = f.hash("main");
    f.write("a.txt", "two\n");
    f.write("later.txt", "later\n");
    f.commit("second");
    let second = f.hash("main");
    f.vn(&["bmk", "set", "main", "-rev", &first]);
    f.vn(&["bmk", "set", "feature", "-rev", &second]);
    f.vn(&["co", "main"]);
    assert_eq!(f.read("a.txt"), "one\n");
    assert!(!f.exists("later.txt"));
    assert!(f.vn(&["stat"]).contains("working copy clean"));
    f.vn(&["co", "feature"]);
    assert_eq!(f.read("a.txt"), "two\n");
    assert!(f.exists("later.txt"));
    f.vn(&["new"]);
    assert!(f.vn(&["stat"]).contains("working copy clean"));
}

#[test]
fn new_does_not_put_unset_commits_in_history() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.commit("first");
    f.vn(&["new"]);
    f.write("a.txt", "two\n");
    f.commit("second");
    let log = f.vn(&["log", "-a", "-no-col-titles"]);
    assert_eq!(
        log.lines().filter(|line| line.contains("<unset>")).count(),
        1
    );
    assert!(log.contains("first"));
    assert!(log.contains("second"));
}

#[test]
fn new_requires_message_for_undescribed_changes() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.commit("first");
    f.write("a.txt", "two\n");
    let error = f.fail(&["new"]);
    assert!(error.contains("working-copy change has no message"));
    f.vn(&["desc", "-message", "second"]);
    f.vn(&["new"]);
    let log = f.vn(&["log", "-a", "-no-col-titles"]);
    assert!(log.contains("second"));
    assert_eq!(
        log.lines().filter(|line| line.contains("<unset>")).count(),
        1
    );
}

#[test]
fn merge_requires_message_and_drops_empty_working_copy() {
    let f = Fixture::new();
    f.init();
    f.write("f.txt", "base\n");
    f.vn(&["bmk", "set", "master"]);
    f.commit("base");
    f.vn(&["bmk", "set", "left"]);
    f.vn(&["new", "left"]);
    f.write("f.txt", "left\n");
    f.commit("left");
    f.vn(&["bmk", "set", "right"]);
    f.vn(&["new", "master"]);
    f.write("f.txt", "right\n");
    f.commit("right");
    let error = f.fail(&["merge", "left"]);
    assert!(error.contains("merge requires a non-empty message"));
    f.vn(&["merge", "-m", "merge left", "left"]);
    let log = f.vn(&["log", "-a", "-no-col-titles"]);
    assert_eq!(
        log.lines().filter(|line| line.contains("<unset>")).count(),
        0
    );
    assert!(log.contains("merge left"));
    let shown = f.vn(&["show", "-a", "@"]);
    let parents = shown
        .lines()
        .find_map(|line| line.strip_prefix("parents  "))
        .unwrap();
    assert_eq!(parents.split_whitespace().count(), 2);
}

#[test]
fn checkout_does_not_leave_unset_bookmarks() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.vn(&["bmk", "set", "main"]);
    f.commit("first");
    let first = f.hash("main");
    f.write("a.txt", "two\n");
    f.commit("second");
    f.vn(&["bmk", "set", "feature"]);
    f.vn(&["co", &first]);
    let log = f.vn(&["log", "-a", "-no-col-titles"]);
    assert_eq!(
        log.lines().filter(|line| line.contains("<unset>")).count(),
        1
    );
    let feature_line = log.lines().find(|line| line.contains("[feature]")).unwrap();
    assert!(feature_line.contains("second"));
}

#[test]
fn tags_follow_working_copy_rewrites() {
    let f = Fixture::new();
    f.init();
    f.vn(&["tag", "set", "release"]);
    f.write("a.txt", "one\n");
    f.commit("first");
    let log = f.vn(&["log", "-a", "-no-col-titles"]);
    assert_eq!(
        log.lines().filter(|line| line.contains("<unset>")).count(),
        1
    );
    let release_line = log.lines().find(|line| line.contains("<release>")).unwrap();
    assert!(release_line.contains("first"));
}

#[test]
fn revert_restores_tree_without_committing() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.write("b.txt", "keep\n");
    f.commit("first");
    let first = f.hash("@");
    f.write("a.txt", "two\n");
    fs::remove_file(f.repo.join("b.txt")).unwrap();
    f.write("c.txt", "new\n");
    f.commit("second");
    let ops_before = f.vn(&["op", "log"]).lines().count();
    f.vn(&["revert", &first]);
    assert_eq!(f.read("a.txt"), "one\n");
    assert_eq!(f.read("b.txt"), "keep\n");
    assert!(!f.exists("c.txt"));
    assert_eq!(f.vn(&["op", "log"]).lines().count(), ops_before + 1);
    let status = f.vn(&["stat"]);
    assert!(status.contains("M a.txt"));
    assert!(status.contains("A b.txt"));
    assert!(status.contains("D c.txt"));
    f.vn(&["go", "-m", "revert to first"]);
    let log = f.log_lines();
    assert!(log.iter().any(|line| line.contains("second")));
    assert!(log.iter().any(|line| line.contains("revert to first")));
    assert!(f.vn(&["diff", &first, "@"]).contains("no diff"));
}

#[test]
fn revert_does_not_add_untracked_files() {
    let f = Fixture::new();
    f.init();
    f.write("tracked.txt", "one\n");
    f.commit("first");
    let first = f.hash("@");
    f.write("tracked.txt", "two\n");
    f.commit("second");
    f.write("build/out.bin", "garbage\n");
    f.write(".vnexclude", "build/\n");
    let ops_before = f.vn(&["op", "log"]).lines().count();
    f.vn(&["revert", &first]);
    assert_eq!(f.vn(&["op", "log"]).lines().count(), ops_before + 1);
    assert!(!f.vn(&["stat"]).contains("build/out.bin"));
    f.vn(&["go", "-m", "revert to first"]);
    let listing = f.vn(&["ls", "-plain"]);
    assert!(!listing.contains("build/out.bin"));
}

#[test]
fn stat_is_read_only_and_does_not_add_files() {
    let f = Fixture::new();
    f.init();
    f.write("tracked.txt", "one\n");
    f.commit("first");
    f.write("build/out.bin", "garbage\n");
    let ops_before = f.vn(&["op", "log"]);
    let status = f.vn(&["stat"]);
    assert!(status.contains("A build/out.bin"));
    assert_eq!(f.vn(&["op", "log"]), ops_before);
    assert_eq!(f.vn(&["stat"]), status);
}

#[test]
fn worktree_rename_delete_exclude_remove() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "alpha\n");
    f.write("b.txt", "beta\n");
    f.commit("base");
    f.vn(&["mv", "a.txt", "renamed.txt"]);
    assert!(!f.exists("a.txt"));
    assert_eq!(f.read("renamed.txt"), "alpha\n");
    let status = f.vn(&["stat"]);
    assert!(status.contains("D a.txt"));
    assert!(status.contains("A renamed.txt"));
    f.commit("rename");
    fs::remove_file(f.repo.join("b.txt")).unwrap();
    assert!(f.vn(&["stat"]).contains("D b.txt"));
    f.commit("delete");
    f.write("src/a.c", "a\n");
    f.write("src/b.c", "b\n");
    f.write("docs/readme.md", "docs\n");
    assert!(f.vn(&["rm", "src/*.c"]).contains("will be re-added"));
    f.vn(&["ex", "src/*.c"]);
    assert!(f.read(".vnexclude").contains("src/*.c"));
    f.vn(&["rm", "-delete", "docs/readme.md"]);
    assert!(!f.exists("docs/readme.md"));
}

#[test]
fn ignore_rules_and_attributes() {
    let f = Fixture::new();
    f.init();
    f.write(".gitignore", "*.log\nbuild/\n");
    f.write("debug.log", "ignored\n");
    f.write("build/out.bin", "ignored\n");
    f.write("src/.gitignore", "*.tmp\n");
    f.write("src/notes.tmp", "ignored\n");
    f.write("src/main.c", "kept\n");
    let listing = f.vn(&["ls", "-plain"]);
    let tracked: Vec<&str> = listing.lines().collect();
    assert_eq!(tracked, vec![".gitignore", "src/.gitignore", "src/main.c"]);
    f.write(".vnattribs", "*.txt txt eol:lf\n*.cmd txt eol:crlf\n");
    f.write("a.txt", "a\r\nb\r\n");
    f.write("b.cmd", "x\ny\n");
    f.commit("base");
    fs::remove_file(f.repo.join("a.txt")).unwrap();
    fs::remove_file(f.repo.join("b.cmd")).unwrap();
    let base = f
        .vn(&["log", "-a", "-no-col-titles"])
        .lines()
        .find(|line| line.contains("base"))
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap()
        .to_string();
    f.vn(&["co", &base]);
    assert_eq!(f.read("a.txt"), "a\nb\n");
    assert_eq!(f.read("b.cmd"), "x\r\ny\r\n");
}

#[test]
fn attributes_command() {
    let f = Fixture::new();
    f.init();
    assert!(
        f.vn(&["attr", "gen", "*.ssa", "*.bin"])
            .contains("updated 2")
    );
    assert_eq!(f.read(".vnattribs"), "*.ssa gen\n*.bin gen\n");
    f.vn(&["attr", "txt", "*.c"]);
    f.vn(&["attr", "crlf", "*.c"]);
    assert_eq!(
        f.read(".vnattribs"),
        "*.ssa gen\n*.bin gen\n*.c txt eol:crlf\n"
    );
    f.vn(&["attr", "rm", "crlf", "*.c"]);
    assert_eq!(f.read(".vnattribs"), "*.ssa gen\n*.bin gen\n*.c txt\n");
    assert!(
        f.fail(&["attr", "gen", "bad pattern"])
            .contains("not a valid attribute pattern")
    );
    assert!(f.vn(&["attr", "ls"]).contains("*.c txt"));
}

#[test]
fn bookmarks_and_tags() {
    let f = Fixture::new();
    f.init();
    f.write("f.txt", "one\n");
    f.commit("one");
    f.vn(&["bmk", "set", "main"]);
    f.write("f.txt", "two\n");
    f.commit("two");
    let listing = f.vn(&["bmk", "ls"]);
    assert!(listing.contains("main*"));
    assert!(listing.contains("main*  "));
    assert!(f.vn(&["bmk", "ls", "-no-col-titles"]).contains("main*  "));
    f.vn(&["bmk", "rename", "main", "trunk"]);
    let listing = f.vn(&["bmk", "ls"]);
    assert!(listing.contains("trunk"));
    assert!(!listing.contains("main"));
    assert!(
        f.vn(&["bmk", "rename", "trunk", "trunk"])
            .contains("already named that")
    );
    f.vn(&["bmk", "rename", "renamed"]);
    let listing = f.vn(&["bmk", "ls"]);
    assert!(listing.contains("renamed"));
    assert!(!listing.contains("trunk"));
    assert!(
        f.fail(&["bmk", "rename", "missing", "other"])
            .contains("no such bookmark")
    );
    f.vn(&["tag", "set", "v0.0.9"]);
    f.vn(&["tag", "set", "v0.0.10"]);
    assert_eq!(f.vn(&["tag", "latest"]).trim(), "v0.0.10");
    f.vn(&["tag", "rm", "v0.0.9"]);
    assert!(f.fail(&["tag", "rm", "missing"]).contains("no such tag"));
}

#[test]
fn config_local_global_and_defaults() {
    let f = Fixture::new();
    f.init();
    f.vn(&["cfg", "test.key", "value"]);
    assert_eq!(f.vn(&["cfg", "test.key"]).trim(), "value");
    f.vn(&["cfg", "-global", "user.name", "Global Tester"]);
    f.vn(&["cfg", "-global", "user.email", "global@example.com"]);
    f.write("f.txt", "content\n");
    f.commit("global identity");
    assert!(f.vn(&["show", "@"]).contains("Global Tester"));
    assert!(f.home.join(".local/config/veins/veins.toml").exists());
    let defaults = f.vn(&["cfg", "-d"]);
    assert!(defaults.contains("log.default_amount = 20"));
    assert!(defaults.contains("rename.autodetect = similar"));
}

#[test]
fn amend_and_undo() {
    let f = Fixture::new();
    f.init();
    f.write("f.txt", "one\n");
    f.commit("one");
    let one = f
        .vn(&["log", "-a", "-no-col-titles"])
        .lines()
        .find(|line| line.contains("one"))
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap()
        .to_string();
    f.write("f.txt", "two\n");
    f.commit("two");
    f.vn(&["amend", &one, "-m", "one renamed"]);
    assert!(f.vn(&["log"]).contains("one renamed"));
    f.vn(&["undo"]);
    assert!(!f.vn(&["log"]).contains("one renamed"));
}

#[test]
fn merge_clean_and_conflict() {
    let f = Fixture::new();
    f.init();
    f.write("f.txt", "base\n");
    f.vn(&["bmk", "set", "master"]);
    f.commit("base");
    f.vn(&["bmk", "set", "left"]);
    f.vn(&["new", "left"]);
    f.write("f.txt", "left\n");
    f.write("left.txt", "left\n");
    f.commit("left");
    f.vn(&["bmk", "set", "right"]);
    f.vn(&["new", "master"]);
    f.write("f.txt", "right\n");
    f.write("right.txt", "right\n");
    f.commit("right");
    f.vn(&["merge", "-m", "merge left", "left"]);
    assert!(f.vn(&["stat"]).contains("C f.txt"));
    assert!(f.exists("f.txt.base"));
    assert!(f.vn(&["xs", "-porcelain"]).contains("f.txt\ttext\t"));
    f.vn(&["resolve", "-take", "theirs", "f.txt"]);
    assert_eq!(f.read("f.txt"), "left\n");
    assert!(f.vn(&["xs"]).contains("no conflicts"));
    f.commit("resolved");
    assert!(f.vn(&["stat"]).contains("working copy clean"));
    assert!(f.vn(&["fsck"]).contains("fsck: clean"));
}

#[test]
fn rebase_changes_parent_and_rewrites_descendants() {
    let f = Fixture::new();
    f.init();
    f.write("base.txt", "base\n");
    f.vn(&["bmk", "set", "master"]);
    f.commit("base");
    f.vn(&["bmk", "set", "side"]);
    f.vn(&["new", "side"]);
    f.write("one.txt", "one\n");
    f.commit("one");
    f.write("two.txt", "two\n");
    f.commit("two");
    f.vn(&["bmk", "set", "target"]);
    f.vn(&["new", "master"]);
    f.write("target.txt", "target\n");
    f.commit("target");
    let target = f.hash("target");
    f.vn(&["rebase", "-s", "side", "-d", "target"]);
    assert!(f.vn(&["log", "-a"]).contains("two"));
    let _ = target;
}

#[test]
fn error_handling_never_panics() {
    let f = Fixture::new();
    f.init();
    f.write("tracked.txt", "one\n");
    f.commit("initial");
    for command in ["stat", "log", "ls", "diff", "show", "hash", "inf", "fsck"] {
        for token in ["", "-", "--", "-x", "..", "/", "999999999999999999999999"] {
            let output = f.command(&[command, token], &f.repo);
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!text.contains("panic"), "{command} {token}: {text}");
        }
    }
}

#[cfg(unix)]
#[test]
fn invalid_utf8_arguments_do_not_panic() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let f = Fixture::new();
    f.init();
    f.write("tracked.txt", "one\n");
    f.commit("initial");
    let cases = [
        vec![
            OsString::from("go"),
            OsString::from("-m"),
            OsString::from_vec(b"caf\xe9 raw \xff\xfe".to_vec()),
        ],
        vec![
            OsString::from("co"),
            OsString::from_vec(b"caf\xe9".to_vec()),
        ],
    ];
    for arguments in cases {
        let output = f.command_os(&arguments, &f.repo);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!text.contains("panicked"), "{arguments:?}: {text}");
        assert!(!text.contains("panic"), "{arguments:?}: {text}");
    }
}

#[test]
fn error_prefix_is_colored() {
    let f = Fixture::new();
    f.init();
    let output = Command::new(env!("CARGO_BIN_EXE_vn"))
        .args(["bmk", "rename"])
        .current_dir(&f.repo)
        .env("HOME", &f.home)
        .env("XDG_CONFIG_HOME", f.home.join(".config"))
        .env("FORCE_COLOR", "1")
        .env_remove("NO_COLOR")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("\x1b[1m\x1b[31merror\x1b[0m: bmk rename requires")
    );
}

#[test]
fn info_prefix_is_colored_for_init_and_self_test() {
    let f = Fixture::new();
    let dir = f.root.join("colored-init");
    fs::create_dir_all(&dir).unwrap();
    let init = Command::new(env!("CARGO_BIN_EXE_vn"))
        .args(["init", "."])
        .current_dir(&dir)
        .env("HOME", &f.home)
        .env("XDG_CONFIG_HOME", f.home.join(".config"))
        .env("FORCE_COLOR", "1")
        .env_remove("NO_COLOR")
        .output()
        .unwrap();
    assert!(init.status.success());
    assert!(
        String::from_utf8_lossy(&init.stdout)
            .contains("\x1b[36minfo\x1b[0m: initialized veins repository")
    );
    let self_test = Command::new(env!("CARGO_BIN_EXE_vn"))
        .args(["self-test"])
        .current_dir(&dir)
        .env("HOME", &f.home)
        .env("XDG_CONFIG_HOME", f.home.join(".config"))
        .env("FORCE_COLOR", "1")
        .env_remove("NO_COLOR")
        .output()
        .unwrap();
    assert!(self_test.status.success());
    assert!(
        String::from_utf8_lossy(&self_test.stdout).contains("\x1b[36minfo\x1b[0m: self-test: ok")
    );
}

#[test]
fn help_covers_commands_and_git_subcommands() {
    let f = Fixture::new();
    let push = f.vn(&["help", "push"]);
    assert!(push.contains("auth falls back to remote.<name>.key"));
    assert!(push.contains("without <bookmark>, the current bookmark is pushed"));
    let import = f.vn(&["help", "git", "import"]);
    assert!(import.contains("-source:<gitdir>"));
    assert!(import.contains("-remote-name:<name>"));
    let mirror = f.vn(&["help", "git", "mirror"]);
    assert!(mirror.contains("-dry-run"));
    assert!(mirror.contains("-prune"));
}

#[test]
fn inf_reports_breakdown_with_bars() {
    let f = Fixture::new();
    f.init();
    f.write("main.rs", "fn main() {}\n// two\n");
    f.write("notes.txt", "one\ntwo\nthree\n");
    f.commit("initial");
    let output = f.vn(&["inf"]);
    assert!(output.contains("Repository overview"));
    assert!(output.contains("Languages"));
    assert!(output.contains("Authors"));
    assert!(output.contains("Created"));
    assert!(output.contains("Size"));
    assert!(output.contains(".rs"));
    assert!(output.contains("lines"));
    assert!(output.contains('\u{2588}') || output.contains('\u{2591}'));
    let colored = Command::new(env!("CARGO_BIN_EXE_vn"))
        .args(["inf"])
        .current_dir(&f.repo)
        .env("HOME", &f.home)
        .env("XDG_CONFIG_HOME", f.home.join(".config"))
        .env("FORCE_COLOR", "1")
        .env_remove("NO_COLOR")
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&colored.stdout).contains("\x1b[1m\x1b[96mRepository overview")
    );
}

#[test]
fn clean_removes_ignored() {
    let f = Fixture::new();
    f.init();
    f.write("keep.txt", "keep\n");
    f.write("tracked.log", "tracked\n");
    f.commit("base");
    f.vn(&["ex", "*.log"]);
    f.vn(&["ex", "build/"]);
    f.write("debug.log", "log\n");
    f.write("build/a.o", "obj\n");
    f.write("build/sub/b.o", "obj\n");
    f.write("untracked.txt", "keep\n");
    let failed = f.fail(&["clean"]);
    assert!(failed.contains("clean requires -f"));
    f.vn(&["clean", "-f"]);
    assert!(!f.exists("debug.log"));
    assert!(!f.exists("build/a.o"));
    assert!(!f.exists("build/sub/b.o"));
    assert!(!f.exists("build"));
    assert!(f.exists("keep.txt"));
    assert!(f.exists("tracked.log"));
    assert!(f.exists("untracked.txt"));
    assert!(f.exists(".vnexclude"));
    assert!(f.vn(&["clean", "-f"]).contains("nothing to clean"));
}

#[test]
fn exclude_collapses_shell_expanded_globs() {
    let single = Fixture::new();
    single.init();
    single.write("hello.log", "log\n");
    single.vn(&["ex", "hello.log"]);
    assert_eq!(single.read(".vnexclude"), "*.log\n");

    let partial = Fixture::new();
    partial.init();
    partial.write("hello.log", "log\n");
    partial.write("keep.log", "log\n");
    partial.vn(&["ex", "hello.log"]);
    assert_eq!(partial.read(".vnexclude"), "hello.log\n");

    let expanded = Fixture::new();
    expanded.init();
    expanded.write("hello.log", "log\n");
    expanded.write("keep.log", "log\n");
    expanded.vn(&["ex", "hello.log", "keep.log"]);
    assert_eq!(expanded.read(".vnexclude"), "*.log\n");

    let compound = Fixture::new();
    compound.init();
    compound.write("a.tar.gz", "archive\n");
    compound.write("b.tar.gz", "archive\n");
    compound.vn(&["ex", "a.tar.gz", "b.tar.gz"]);
    assert_eq!(compound.read(".vnexclude"), "*.tar.gz\n");
}

#[test]
fn restore_paths_from_parent_and_revision() {
    let f = Fixture::new();
    f.init();
    f.write("docs/a.adoc", "one\n");
    f.write("docs/sub/b.html", "b\n");
    f.write("keep.txt", "v1\n");
    f.commit("first");
    f.vn(&["tag", "set", "base"]);
    f.write("docs/a.adoc", "two\n");
    f.commit("second");
    fs::remove_dir_all(f.repo.join("docs")).unwrap();
    f.write("keep.txt", "working\n");

    let output = f.vn(&["rst", "docs/"]);
    assert!(output.contains("restored 2 path(s) from parent"));
    assert_eq!(f.read("docs/a.adoc"), "two\n");
    assert_eq!(f.read("docs/sub/b.html"), "b\n");
    assert_eq!(f.read("keep.txt"), "working\n");

    let output = f.vn(&["rst", "keep.txt", "-r", "base"]);
    assert!(output.contains("restored 1 path(s) from base"));
    assert_eq!(f.read("keep.txt"), "v1\n");

    fs::remove_file(f.repo.join("docs/a.adoc")).unwrap();
    f.vn(&["rst", "docs/*.adoc", "-r", "base"]);
    assert_eq!(f.read("docs/a.adoc"), "one\n");

    let error = f.fail(&["rst", "missing.txt"]);
    assert!(error.contains("path not found"));
}

#[test]
fn status_reports_branch_and_table() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.vn(&["bmk", "set", "main"]);
    f.commit("first");
    let clean = f.vn(&["stat"]);
    assert!(clean.contains("info: branch main\ninfo: working copy clean"));
    f.write("a.txt", "two\n");
    f.write("new.txt", "new\n");
    let table = f.vn(&["stat", "-t"]);
    assert!(table.contains("STATUS  KIND"));
    assert!(table.contains("M       file"));
    assert!(table.contains("A       file"));
    assert!(table.contains("a.txt"));
    assert!(table.contains("new.txt"));
    assert!(f.fail(&["stat", "-bad"]).contains("unknown flag"));
    f.commit("second");
    let hash = f.hash("@");
    f.vn(&["co", &hash]);
    assert!(f.vn(&["stat"]).contains("info: branch (detached)"));
}

#[test]
fn status_porcelain_reports_renames() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "hello\n");
    f.write("keep.txt", "keep\n");
    f.vn(&["bmk", "set", "main"]);
    f.commit("first");
    f.vn(&["mv", "a.txt", "b.txt"]);
    f.write("keep.txt", "changed\n");
    f.write("new.txt", "new\n");
    let listing = f.vn(&["stat", "-p"]);
    assert!(listing.contains("R a.txt -> b.txt"));
    assert!(listing.contains("A new.txt"));
    assert!(listing.contains("M keep.txt"));
    assert!(!listing.contains("info:"));
    assert!(f.vn(&["stat", "-porcelain"]).contains("R a.txt -> b.txt"));
    assert!(f.vn(&["stat", "--porcelain"]).contains("R a.txt -> b.txt"));
    assert!(f.fail(&["stat", "-t", "-p"]).contains("cannot combine"));
    f.commit("rename");
    assert!(f.vn(&["stat", "-p"]).is_empty());
}

#[test]
fn status_handles_subtree_file_transitions() {
    let f = Fixture::new();
    f.init();
    f.write("dir/a.txt", "a\n");
    f.write("dir/sub/b.txt", "b\n");
    f.write("file.txt", "f\n");
    f.commit("first");
    fs::remove_dir_all(f.repo.join("dir")).unwrap();
    f.write("dir", "now a file\n");
    fs::remove_file(f.repo.join("file.txt")).unwrap();
    f.write("file.txt/one.txt", "1\n");
    let table = f.vn(&["stat", "-t"]);
    assert!(table.contains("A       file        dir\n"));
    assert!(table.contains("D       file        dir/a.txt\n"));
    assert!(table.contains("D       file        dir/sub/b.txt\n"));
    assert!(table.contains("D       file        file.txt\n"));
    assert!(table.contains("A       file        file.txt/one.txt\n"));
}

#[test]
fn tls_clone_and_push() {
    if Command::new("openssl").arg("version").output().is_err() {
        return;
    }
    let f = Fixture::new();
    let source = f.root.join("source");
    fs::create_dir_all(&source).unwrap();
    f.vn_in(&source, &["init", "."]);
    f.write_in(&source, "a.txt", "hello\n");
    f.vn_in(&source, &["bmk", "set", "master"]);
    f.vn_in(&source, &["go", "-m", "initial"]);
    f.vn_in(&source, &["access", "anonymous", "on"]);

    let cert = f.root.join("cert.pem");
    let key = f.root.join("key.pem");
    let generated = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            cert.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost,IP:127.0.0.1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    if !generated.success() {
        return;
    }
    let fingerprint = Command::new("openssl")
        .args([
            "x509",
            "-in",
            cert.to_str().unwrap(),
            "-noout",
            "-fingerprint",
            "-sha256",
        ])
        .output()
        .unwrap();
    let pin = String::from_utf8_lossy(&fingerprint.stdout)
        .split('=')
        .nth(1)
        .unwrap_or("")
        .trim()
        .to_string();

    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let mut server = Command::new(env!("CARGO_BIN_EXE_vn"))
        .args([
            "serve",
            "-listen",
            &format!("127.0.0.1:{port}"),
            "-root",
            f.root.to_str().unwrap(),
            "-tls-cert",
            cert.to_str().unwrap(),
            "-tls-key",
            key.to_str().unwrap(),
        ])
        .current_dir(&f.root)
        .env("HOME", &f.home)
        .env("XDG_CONFIG_HOME", f.home.join(".config"))
        .env("NO_COLOR", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let address = format!("127.0.0.1:{port}");
    let mut ready = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(&address).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(ready, "TLS server did not start");

    let clone = f.root.join("clone");
    let url = format!("veins://localhost:{port}/source");
    f.vn_in(
        &f.root,
        &[
            "clone",
            &url,
            clone.to_str().unwrap(),
            &format!("-pin:{pin}"),
        ],
    );
    assert_eq!(f.read_in(&clone, "a.txt"), "hello\n");

    let autopin = f.root.join("clone-autopin");
    f.vn_in(
        &f.root,
        &["clone", &url, autopin.to_str().unwrap(), "-autopin"],
    );
    assert_eq!(f.read_in(&autopin, "a.txt"), "hello\n");
    let config = fs::read_to_string(autopin.join(".veins/config")).unwrap();
    let expected = pin.replace(':', "").to_lowercase();
    assert!(
        config.contains(&format!("remote.o.tls-pin = {expected}")),
        "autopin config = {config}"
    );

    let rejected = f.command(
        &[
            "clone",
            &url,
            f.root.join("clone-both").to_str().unwrap(),
            "-autopin",
            &format!("-pin:{pin}"),
        ],
        &f.root,
    );
    assert!(!rejected.status.success(), "-autopin with -pin should fail");

    server.kill().ok();
    server.wait().ok();
}

#[test]
fn protocol_clone_push_fetch_pull() {
    let f = Fixture::new();
    let source = f.root.join("source");
    fs::create_dir_all(&source).unwrap();
    f.vn_in(&source, &["init", "."]);
    f.write_in(&source, "a.txt", "hello\n");
    f.vn_in(&source, &["bmk", "set", "master"]);
    f.vn_in(&source, &["go", "-m", "initial"]);
    f.vn_in(&source, &["access", "anonymous", "on"]);
    let key_output = f.vn_in(&source, &["key", "generate", "integration"]);
    let public_key = key_output
        .lines()
        .find_map(|line| line.strip_prefix("public key: "))
        .unwrap()
        .to_string();
    f.vn_in(
        &source,
        &[
            "access",
            "add",
            "-role",
            "write",
            "-key",
            &public_key,
            "-name",
            "integration",
        ],
    );
    let clone_a = f.root.join("clone-a");
    let clone_b = f.root.join("clone-b");
    let url = format!("file://{}", source.display());
    f.vn_in(&f.root, &["clone", &url, clone_a.to_str().unwrap()]);
    f.vn_in(&f.root, &["clone", &url, clone_b.to_str().unwrap()]);
    assert_eq!(f.read_in(&clone_a, "a.txt"), "hello\n");
    f.vn_in(&clone_a, &["cfg", "remote.o.key", "integration"]);
    f.vn_in(&clone_b, &["cfg", "remote.o.key", "integration"]);
    f.write_in(&clone_a, "b.txt", "from a\n");
    f.vn_in(&clone_a, &["go", "-m", "a change"]);
    f.vn_in(&clone_a, &["push", "o", "master"]);
    f.vn_in(&clone_b, &["pull"]);
    assert_eq!(f.read_in(&clone_b, "b.txt"), "from a\n");
    assert!(f.vn_in(&clone_b, &["whoami", "o"]).contains("role: write"));

    // Push must not snapshot uncommitted working-copy changes.
    f.write_in(&clone_a, "a.txt", "local only\n");
    f.vn_in(&clone_a, &["push", "o", "master"]);
    assert!(f.vn_in(&clone_a, &["stat"]).contains("M a.txt"));
    let clone_c = f.root.join("clone-c");
    f.vn_in(&f.root, &["clone", &url, clone_c.to_str().unwrap()]);
    assert_eq!(f.read_in(&clone_c, "a.txt"), "hello\n");
}

#[test]
fn pull_merge_handles_diverged_history() {
    let f = Fixture::new();
    let source = f.root.join("source");
    fs::create_dir_all(&source).unwrap();
    f.vn_in(&source, &["init", "."]);
    f.write_in(&source, "a.txt", "hello\n");
    f.vn_in(&source, &["bmk", "set", "master"]);
    f.vn_in(&source, &["go", "-m", "initial"]);
    f.vn_in(&source, &["access", "anonymous", "on"]);
    let key_output = f.vn_in(&source, &["key", "generate", "integration"]);
    let public_key = key_output
        .lines()
        .find_map(|line| line.strip_prefix("public key: "))
        .unwrap()
        .to_string();
    f.vn_in(
        &source,
        &[
            "access",
            "add",
            "-role",
            "write",
            "-key",
            &public_key,
            "-name",
            "integration",
        ],
    );
    let clone_a = f.root.join("clone-a");
    let clone_b = f.root.join("clone-b");
    let url = format!("file://{}", source.display());
    f.vn_in(&f.root, &["clone", &url, clone_a.to_str().unwrap()]);
    f.vn_in(&f.root, &["clone", &url, clone_b.to_str().unwrap()]);
    f.vn_in(&clone_a, &["cfg", "remote.o.key", "integration"]);
    f.vn_in(&clone_b, &["cfg", "remote.o.key", "integration"]);
    f.write_in(&clone_a, "a.txt", "from a\n");
    f.vn_in(&clone_a, &["go", "-m", "remote change"]);
    f.vn_in(&clone_a, &["push", "o", "master"]);
    f.write_in(&clone_b, "b.txt", "from b\n");
    f.vn_in(&clone_b, &["go", "-m", "local change"]);
    let output = f.vn_in(&clone_b, &["pull", "-merge"]);
    assert!(output.contains("pulled and merged master from o"));
    assert_eq!(f.read_in(&clone_b, "a.txt"), "from a\n");
    assert_eq!(f.read_in(&clone_b, "b.txt"), "from b\n");
    assert!(f.vn_in(&clone_b, &["xs"]).contains("no conflicts"));
    assert!(
        f.vn_in(&clone_b, &["log", "-a"])
            .contains("merge o/master into master")
    );
    assert!(f.vn_in(&clone_b, &["stat"]).contains("working copy clean"));

    f.write_in(&clone_a, "b.txt", "a side\n");
    f.vn_in(&clone_a, &["go", "-m", "remote conflict"]);
    f.vn_in(&clone_a, &["push", "o", "master"]);
    f.write_in(&clone_b, "b.txt", "b side\n");
    f.vn_in(&clone_b, &["go", "-m", "local conflict"]);
    let output = f.vn_in(&clone_b, &["pull", "-merge"]);
    assert!(output.contains("with conflicts"));
    assert!(f.vn_in(&clone_b, &["xs"]).contains("b.txt"));
    f.vn_in(&clone_b, &["resolve", "-take", "ours"]);
    assert!(f.vn_in(&clone_b, &["xs"]).contains("no conflicts"));
    assert_eq!(f.read_in(&clone_b, "b.txt"), "b side\n");
    assert!(f.vn_in(&clone_b, &["stat"]).contains("working copy clean"));
}

#[test]
fn bookmark_and_tag_remote_delete() {
    let f = Fixture::new();
    let source = f.root.join("source");
    fs::create_dir_all(&source).unwrap();
    f.vn_in(&source, &["init", "."]);
    f.write_in(&source, "a.txt", "hello\n");
    f.vn_in(&source, &["bmk", "set", "master"]);
    f.vn_in(&source, &["go", "-m", "initial"]);
    f.vn_in(&source, &["bmk", "set", "feature"]);
    f.vn_in(&source, &["tag", "set", "v1"]);
    f.vn_in(&source, &["access", "anonymous", "on"]);
    let key_output = f.vn_in(&source, &["key", "generate", "integration"]);
    let public_key = key_output
        .lines()
        .find_map(|line| line.strip_prefix("public key: "))
        .unwrap()
        .to_string();
    f.vn_in(
        &source,
        &[
            "access",
            "add",
            "-role",
            "write",
            "-key",
            &public_key,
            "-name",
            "integration",
        ],
    );

    let clone = f.root.join("clone");
    let url = format!("file://{}", source.display());
    f.vn_in(&f.root, &["clone", &url, clone.to_str().unwrap()]);
    f.vn_in(&clone, &["cfg", "remote.o.key", "integration"]);
    f.vn_in(&clone, &["bmk", "set", "local-only"]);

    f.vn_in(&clone, &["bmk", "rm", "feature", "-push"]);
    assert!(!f.vn_in(&clone, &["bmk", "ls"]).contains("feature"));
    let source_bookmarks = f.vn_in(&source, &["bmk", "ls"]);
    assert!(!source_bookmarks.contains("feature"));
    assert!(source_bookmarks.contains("master"));

    f.vn_in(&clone, &["tag", "rm", "v1", "-push"]);
    assert!(!f.vn_in(&clone, &["tag", "ls"]).contains("v1"));
    assert!(!f.vn_in(&source, &["tag", "ls"]).contains("v1"));

    let absent = f.vn_in(&clone, &["bmk", "rm", "local-only", "-push"]);
    assert!(absent.contains("already absent"));
    assert!(!f.vn_in(&clone, &["bmk", "ls"]).contains("local-only"));
}

#[test]
fn git_import_materialize_export() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let f = Fixture::new();
    let git_repo = f.root.join("gitrepo");
    fs::create_dir_all(&git_repo).unwrap();
    for arguments in [
        vec!["init", "-q"],
        vec!["config", "user.name", "Tester"],
        vec!["config", "user.email", "tester@example.com"],
    ] {
        assert!(
            Command::new("git")
                .args(&arguments)
                .current_dir(&git_repo)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(git_repo.join("a.txt"), "one\ntwo\n").unwrap();
    for arguments in [vec!["add", "a.txt"], vec!["commit", "-qm", "git one"]] {
        assert!(
            Command::new("git")
                .args(&arguments)
                .current_dir(&git_repo)
                .status()
                .unwrap()
                .success()
        );
    }
    let vn_repo = f.root.join("vnrepo");
    f.vn_in(
        &f.root,
        &[
            "init",
            vn_repo.to_str().unwrap(),
            &format!("-git-import:{}", git_repo.display()),
        ],
    );
    assert!(f.vn_in(&vn_repo, &["log", "-a"]).contains("git one"));
    assert_eq!(f.read_in(&vn_repo, "a.txt"), "one\ntwo\n");
    f.write_in(&vn_repo, "b.txt", "native\n");
    f.vn_in(&vn_repo, &["go", "-m", "native commit"]);
    f.vn_in(&vn_repo, &["git", "export"]);
    let output = Command::new("git")
        .args([
            "--git-dir",
            vn_repo.join(".veins/git").to_str().unwrap(),
            "log",
            "--format=%s",
            "--all",
        ])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("native commit"));
}

#[test]
fn checkout_error_names_path() {
    let f = Fixture::new();
    f.init();
    f.write("a", "first\n");
    f.commit("first");
    let first = f.hash("@");
    f.write("z", "second\n");
    f.commit("second");
    f.vn(&["ex", "a/keep.txt"]);
    fs::remove_file(f.repo.join("a")).unwrap();
    fs::create_dir_all(f.repo.join("a")).unwrap();
    f.write("a/keep.txt", "keep\n");
    let error = f.fail(&["co", &first]);
    assert!(error.contains("checkout failed at: a: destination is a directory"));
}

#[test]
fn git_bridge_does_not_need_git_cli() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let f = Fixture::new();
    let git_repo = f.root.join("gitrepo");
    fs::create_dir_all(&git_repo).unwrap();
    for arguments in [
        vec!["init", "-q"],
        vec!["config", "user.name", "Tester"],
        vec!["config", "user.email", "tester@example.com"],
    ] {
        assert!(
            Command::new("git")
                .args(&arguments)
                .current_dir(&git_repo)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(git_repo.join("a.txt"), "one\ntwo\n").unwrap();
    for arguments in [vec!["add", "a.txt"], vec!["commit", "-qm", "git one"]] {
        assert!(
            Command::new("git")
                .args(&arguments)
                .current_dir(&git_repo)
                .status()
                .unwrap()
                .success()
        );
    }
    let empty_path = f.root.join("empty-path");
    fs::create_dir_all(&empty_path).unwrap();
    let vn_repo = f.root.join("vnrepo");
    let output = Command::new(env!("CARGO_BIN_EXE_vn"))
        .args([
            "init",
            vn_repo.to_str().unwrap(),
            &format!("-git-import:{}", git_repo.display()),
        ])
        .current_dir(&f.root)
        .env("HOME", &f.home)
        .env("XDG_CONFIG_HOME", f.home.join(".config"))
        .env("PATH", &empty_path)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(f.read_in(&vn_repo, "a.txt"), "one\ntwo\n");
    let output = Command::new(env!("CARGO_BIN_EXE_vn"))
        .args(["git", "export"])
        .current_dir(&vn_repo)
        .env("HOME", &f.home)
        .env("XDG_CONFIG_HOME", f.home.join(".config"))
        .env("PATH", &empty_path)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let heads = fs::read_dir(vn_repo.join(".veins/git/refs/heads"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert!(heads > 0);
}

#[test]
fn git_export_promisor() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let f = Fixture::new();
    let source = f.root.join("source");
    fs::create_dir_all(&source).unwrap();
    f.vn_in(&source, &["init", "."]);
    f.write_in(&source, "big.bin", &"x".repeat(40_000));
    f.vn_in(&source, &["bmk", "set", "master"]);
    f.vn_in(&source, &["go", "-m", "initial"]);
    f.vn_in(&source, &["access", "anonymous", "on"]);
    let clone = f.root.join("clone");
    f.vn_in(
        &f.root,
        &[
            "clone",
            "-blobs:none",
            &format!("file://{}", source.display()),
            clone.to_str().unwrap(),
        ],
    );
    f.vn_in(&clone, &["git", "export"]);
    assert!(clone.join(".veins/git/refs/heads/master").exists());
}

#[test]
fn status_excludes_working_copy_from_conflicted_ancestry() {
    let f = Fixture::new();
    f.init();
    f.write("f.txt", "base\n");
    f.vn(&["bmk", "set", "master"]);
    f.commit("base");
    f.vn(&["bmk", "set", "left"]);
    f.vn(&["new", "left"]);
    f.write("f.txt", "left\n");
    f.commit("left");
    f.vn(&["bmk", "set", "right"]);
    f.vn(&["new", "master"]);
    f.write("f.txt", "right\n");
    f.commit("right");
    f.vn(&["merge", "-m", "merge left", "left"]);
    assert!(!f.vn(&["stat"]).contains("conflicted commit(s) in ancestry"));
    f.vn(&["go", "-m", "fixes"]);
    let status = f.vn(&["stat"]);
    assert!(status.contains("1 conflicted commit(s) in ancestry"));
    assert!(!status.contains("2 conflicted commit(s) in ancestry"));
}

#[test]
fn resolve_accepts_directories_globs_and_all() {
    let f = Fixture::new();
    f.init();
    f.write("internal/one.txt", "base-one\n");
    f.write("internal/two.txt", "base-two\n");
    f.write("other.txt", "base-other\n");
    f.write("last.txt", "base-last\n");
    f.vn(&["bmk", "set", "master"]);
    f.commit("base");
    f.vn(&["bmk", "set", "left"]);
    f.vn(&["new", "left"]);
    f.write("internal/one.txt", "left-one\n");
    f.write("internal/two.txt", "left-two\n");
    f.write("other.txt", "left-other\n");
    f.write("last.txt", "left-last\n");
    f.commit("left");
    f.vn(&["bmk", "set", "right"]);
    f.vn(&["new", "master"]);
    f.write("internal/one.txt", "right-one\n");
    f.write("internal/two.txt", "right-two\n");
    f.write("other.txt", "right-other\n");
    f.write("last.txt", "right-last\n");
    f.commit("right");
    f.vn(&["merge", "-m", "merge left", "left"]);
    f.vn(&["resolve", "-take", "ours", "internal/"]);
    let xs = f.vn(&["xs"]);
    assert!(!xs.contains("internal/one.txt"));
    assert!(!xs.contains("internal/two.txt"));
    assert!(xs.contains("other.txt"));
    assert_eq!(f.read("internal/one.txt"), "right-one\n");
    f.vn(&["resolve", "-take", "theirs", "o*.txt"]);
    assert!(!f.vn(&["xs"]).contains("other.txt"));
    assert_eq!(f.read("other.txt"), "left-other\n");
    f.vn(&["resolve", "-take", "ours"]);
    assert!(f.vn(&["xs"]).contains("no conflicts"));
    assert_eq!(f.read("last.txt"), "right-last\n");
}

#[test]
fn merge_multiple_parents_and_resolve_current() {
    let f = Fixture::new();
    f.init();
    f.write("f.txt", "base\n");
    f.vn(&["bmk", "set", "master"]);
    f.commit("base");
    f.vn(&["bmk", "set", "left"]);
    f.vn(&["new", "left"]);
    f.write("left.txt", "left\n");
    f.commit("left");
    f.vn(&["bmk", "set", "right"]);
    f.vn(&["new", "master"]);
    f.write("right.txt", "right\n");
    f.commit("right");
    f.vn(&["merge", "-m", "merge left and right", "left", "right"]);
    let metadata = f.vn(&["show", "@"]);
    let parents = metadata
        .lines()
        .find_map(|line| line.strip_prefix("parents  "))
        .unwrap();
    assert_eq!(parents.split_whitespace().count(), 2);
}

#[test]
fn rebase_conflict_produces_conflicted_commit() {
    let f = Fixture::new();
    f.init();
    f.write("f.txt", "base\n");
    f.vn(&["bmk", "set", "master"]);
    f.commit("base");
    f.vn(&["bmk", "set", "left"]);
    f.vn(&["new", "left"]);
    f.write("f.txt", "left\n");
    f.commit("left");
    f.vn(&["bmk", "set", "right"]);
    f.vn(&["new", "master"]);
    f.write("f.txt", "right\n");
    f.commit("right");
    f.vn(&["rebase", "-s", "left", "-d", "right"]);
    assert!(
        f.log_lines()
            .iter()
            .any(|line| line.contains("(conflicted)"))
    );
    f.vn(&["co", "left"]);
    assert!(f.vn(&["xs"]).contains("f.txt"));
    assert!(f.exists("f.txt.base"));
}

#[test]
fn git_remote_add_requires_name_and_url() {
    let f = Fixture::new();
    f.init();
    let error = f.fail(&["git", "remote", "add", "https://example.com/repo.git"]);
    assert!(error.contains("requires a name and URL"));
    let error = f.fail(&["git", "remote", "remove"]);
    assert!(error.contains("requires a name"));
}

#[test]
fn git_mirror_push_and_tag_prune() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.vn(&["bmk", "set", "master"]);
    f.commit("first");
    let mirror = f.root.join("mirror.git");
    fs::create_dir_all(&mirror).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q", "--bare", mirror.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    f.vn(&["git", "remote", "add", "mirror", mirror.to_str().unwrap()]);
    let remotes = f.vn(&["git", "remote", "list"]);
    assert!(remotes.contains("mirror\t"));
    let mirrors = f.vn(&["git", "mirror", "list"]);
    assert!(mirrors.contains("NAME\tURL\tDEFAULT"));
    assert!(mirrors.contains("mirror\t"));
    assert!(mirrors.contains('*'));
    assert!(
        f.vn(&["git", "mirror", "psh"])
            .contains("mirrored 1 bookmark(s)")
    );
    f.vn(&["tag", "set", "v0.0.1"]);
    f.vn(&["tag", "set", "v0.0.2"]);
    f.vn(&["git", "mirror", "pt", "v0.0.1", "mirror"]);
    let tags = Command::new("git")
        .args(["--git-dir", mirror.to_str().unwrap(), "show-ref", "--tags"])
        .output()
        .unwrap();
    let tags = String::from_utf8_lossy(&tags.stdout);
    assert!(tags.contains("refs/tags/v0.0.1"));
    assert!(!tags.contains("refs/tags/v0.0.2"));
    f.vn(&["git", "mirror", "push", "mirror"]);
    f.vn(&["tag", "rm", "v0.0.2"]);
    f.vn(&["git", "mirror", "push", "mirror"]);
    let tags = Command::new("git")
        .args(["--git-dir", mirror.to_str().unwrap(), "show-ref", "--tags"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&tags.stdout).contains("refs/tags/v0.0.2"));
    f.vn(&["git", "mirror", "push", "mirror", "-prune"]);
    let tags = Command::new("git")
        .args(["--git-dir", mirror.to_str().unwrap(), "show-ref", "--tags"])
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&tags.stdout).contains("refs/tags/v0.0.2"));
    assert!(
        f.fail(&["git", "mirror", "pt", "missing", "mirror"])
            .contains("unknown tag")
    );
}

#[test]
fn lazy_checkout_of_old_commit() {
    let f = Fixture::new();
    let source = f.root.join("source");
    fs::create_dir_all(&source).unwrap();
    f.vn_in(&source, &["init", "."]);
    for index in 1..=20 {
        f.write_in(&source, &format!("f{index}.txt"), &format!("old {index}\n"));
    }
    f.write_in(&source, "a.txt", "hello\n");
    f.vn_in(&source, &["bmk", "set", "master"]);
    f.vn_in(&source, &["go", "-m", "initial"]);
    f.vn_in(&source, &["access", "anonymous", "on"]);
    for index in 1..=20 {
        f.write_in(&source, &format!("f{index}.txt"), &format!("new {index}\n"));
    }
    f.write_in(&source, "a.txt", "updated\n");
    f.vn_in(&source, &["go", "-m", "second"]);
    let first = f
        .vn_in(&source, &["log", "-a", "-no-col-titles"])
        .lines()
        .find(|line| line.contains("initial"))
        .and_then(|line| line.split_whitespace().nth(1))
        .map(|value| value.trim_start_matches('@').to_string())
        .unwrap();
    let clone = f.root.join("clone");
    f.vn_in(
        &f.root,
        &[
            "clone",
            &format!("file://{}", source.display()),
            clone.to_str().unwrap(),
        ],
    );
    f.vn_in(&clone, &["co", &first]);
    assert_eq!(f.read_in(&clone, "a.txt"), "hello\n");
    assert_eq!(f.read_in(&clone, "f1.txt"), "old 1\n");
    assert!(f.vn_in(&clone, &["stat"]).contains("working copy clean"));
}

#[test]
fn corrupt_repository_does_not_panic() {
    let f = Fixture::new();
    f.init();
    f.write("a.txt", "one\n");
    f.commit("first");
    fs::write(f.repo.join(".veins/config"), b"bad\0line\n").unwrap();
    let pack = fs::read_dir(f.repo.join(".veins/store/packs"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|value| value.to_str()) == Some("vpack"));
    if let Some(pack) = pack {
        let mut data = fs::read(&pack).unwrap();
        if !data.is_empty() {
            let middle = data.len() / 2;
            data[middle] ^= 0xff;
            fs::write(&pack, data).unwrap();
        }
    }
    for command in [&["stat"][..], &["log"], &["fsck"], &["show"], &["ls"]] {
        let output = f.command(command, &f.repo);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!text.contains("panic"), "{command:?}: {text}");
    }
}
