use std::collections::{HashMap, HashSet};
use std::path::Path;

use rayon::prelude::*;

use crate::core;
use crate::error::{Error, Result};
use crate::object::tree::{self, KIND_CONFLICT, KIND_SUBTREE};
use crate::object::{TYPE_BLOB, TYPE_COMMIT, TYPE_CONFLICT, TYPE_OPERATION, TYPE_TREE, TYPE_VIEW};
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;
use crate::worktree::attributes::{AttributeRules, AttributeText};

use super::output;

pub fn version() -> Result<u8> {
    match current_short_hash() {
        Some(hash) => println!("veins v{} {} (store v1)", env!("CARGO_PKG_VERSION"), hash),
        None => println!("veins v{} (store v1)", env!("CARGO_PKG_VERSION")),
    }
    Ok(0)
}

fn current_short_hash() -> Option<String> {
    let root = output::open_repo()?;
    let mut store = Store::open(&root).ok()?;
    let view = ops::current_view(&root, &mut store).ok()??;
    ops::working_copy_id(&view).map(|id| id.short())
}

pub fn help(arguments: &[String]) -> Result<u8> {
    let Some(command) = arguments.first() else {
        super::usage();
        return Ok(0);
    };
    let text = match command.as_str() {
        "init" => {
            r#"usage: vn init [path] [-git-import:<gitdir>] [-remote:<url>] [-remote-name:<name>]

create a veins repository, optionally importing an existing git repository

arguments:
  [path]                    directory to create (default: .)

options:
  -git-import:<gitdir>      import from <gitdir> (a directory containing .git)
  -remote:<url>             configure a native remote after import
  -remote-name:<name>       remote name to configure (default: o)

without -remote:, no native remote is configured and 'vn psh o'
will fail until one is added with 'vn remote add o <url>'
"#
        }
        "stat" | "status" => {
            r#"usage: vn stat [-t] [-p|-porcelain]

show working-copy changes relative to the parent commit

options:
  -t, --table      show changes as STATUS/KIND/PATH columns
  -p, -porcelain   print status lines; renames appear as R <old> -> <new>

aliases: status
"#
        }
        "ls" => {
            r#"usage: vn ls [rev] [-plain]

list tracked files as an ASCII tree

arguments:
  [rev]                     revision to list (default: @)

options:
  -rev <rev>                revision to list
  -plain, -p                print one tracked path per line
"#
        }
        "inf" => {
            r#"usage: vn inf [-inc-gen]

show a repository overview with a language breakdown by file extension,
line-of-code shares, author commit shares, and repository metadata

options:
  -inc-gen                  include files marked generated in .vnattribs
"#
        }
        "log" | "l" => {
            r#"usage: vn log [-a] [-rev <revset>] [-lN | -fN] [-no-col-titles] [-p]

show commit history, newest first

options:
  -a, -all                  show the entire history
  -rev <revset>             show only the given revision set
  -lN, -l <N>               show the last N commits (newest N)
  -fN, -f <N>               show the first N commits (oldest N)
  -no-col-titles            omit column titles
  -p                        page the full history through the pager

without -a, -l, -f or -p, the last log.default_amount commits are shown
(global config, default 20)
"#
        }
        "show" => {
            r#"usage: vn show [-a] [rev] [-no-col-titles]

show a commit's metadata and its diff against its first parent,
paged when stdout is a terminal

arguments:
  [rev]                     revision to show (default: @)

options:
  -a, -all                  print the whole output at once
  -no-col-titles            omit the metadata labels
"#
        }
        "hash" => {
            r#"usage: vn hash [rev] [-short|-long]

print the commit hash for a revision

arguments:
  [rev]                     revision to hash (default: @)

options:
  -rev <rev>                revision to hash
  -short                    print the 12-character abbreviated hash
  -long                     print the full 64-character hash (default)
"#
        }
        "diff" | "d" => {
            r#"usage: vn diff [-a] [-rev <rev>] [<rev> <rev>] [<path>]

show a unified diff, paged when stdout is a terminal

options:
  -a, -all                  print the whole diff at once
  -rev <rev>                compare a revision with its parent
"#
        }
        "new" => {
            r#"usage: vn new [<rev>...]

start a new empty change on top of the working copy or a revision

an undescribed working-copy change with changes must be described first;
an empty undescribed working copy is replaced instead of entering history
"#
        }
        "desc" | "describe" => {
            r#"usage: vn desc [-message <message>] [<message>]

set the working-copy commit message

aliases: describe
"#
        }
        "go" | "commit" => {
            r#"usage: vn go -message <message>

set the message and start a new change

a non-empty commit message is required

aliases: commit
"#
        }
        "amend" => {
            r#"usage: vn amend <rev> -m <message>

rewrite a revision's message and update its descendants

options:
  -m, -message <message>    new commit message

revisions reachable from a remote ref cannot be amended
"#
        }
        "co" | "checkout" => {
            r#"usage: vn co [rev]

write a revision into the working directory

aliases: checkout

arguments:
  [rev]                     revision to check out
"#
        }
        "fsck" => {
            r#"usage: vn fsck [path] [-verbose]

verify pack, index, object, and operation-log integrity

arguments:
  [path]                    repository to check (default: .)

options:
  -v, -verbose              print verbose output
"#
        }
        "repack" | "gc" => {
            r#"usage: vn repack [path] [-level:<n>] [-verbose]

rewrite all packs into one delta-compressed pack

arguments:
  [path]                    repository to rewrite (default: .)

options:
  -level:<n>                zstd level, 1-19 (default: 6)
  -v, -verbose              print the size change
"#
        }
        "bmk" | "b" => {
            r#"usage: vn bmk <set|mv|rename|ls|rm> ...

manage named, movable pointers to commits (branches)

subcommands:
  set <name> [-rev <rev>]   create or move a bookmark (default: @)
  mv <name> [-rev <rev>]    alias of set
  rename [<old>] <new>      rename a bookmark (default: current)
  ls [-no-col-titles]       list bookmarks (* marks the current one)
  rm <name> [-push]         delete a bookmark, and from the remote with -push

examples:
  vn bmk set main
  vn bmk rename main trunk
  vn bmk rename trunk
  vn new main
  vn co main
"#
        }
        "tag" => {
            r#"usage: vn tag <set|ls|rm|latest> ...

manage named pointers to commits (tags)

subcommands:
  set <name> [-rev <rev>]   create or move a tag (default: @)
  ls [-no-col-titles]       list tags
  rm <name> [-push]         delete a tag, and from the remote with -push
  latest                    print the latest tag name

the latest tag is the one whose target commit has the newest
committer timestamp; equal timestamps use natural name order
"#
        }
        "cfg" => {
            r#"usage: vn cfg [<key>] [<value>]
       vn cfg [<get|set|unset|list>] [<key>] [<value>]
       vn cfg -list
       vn cfg -unset <key>

read and write local repository configuration

  vn cfg                      list all keys
  vn cfg <key>                print a value
  vn cfg <key> <value>        set a value
  vn cfg -unset <key>         remove a key
  vn cfg -global ...          use the user config instead

the global editor command is read from 'editor' or 'core.editor'
  vn cfg -global editor "code --wait"
"#
        }
        "edit" => {
            r#"usage: vn edit [<path>...]

open paths in the configured text editor

the editor is read from the global 'editor' or 'core.editor' key,
then $VN_EDITOR, $VISUAL, and $EDITOR. With no paths, opens '.'.
"#
        }
        "rm" => {
            r#"usage: vn rm [-delete] <path>...

remove paths from the working-copy tree

files stay on disk by default. Arguments may be paths or globs and are
resolved relative to the current directory. Supported wildcards are
'*', '?', and '**'; '*' and '?' do not cross directory separators.

options:
  -delete                   delete matching files from disk after untracking
"#
        }
        "mv" => {
            r#"usage: vn mv <from> <to>

move a tracked file; the following snapshot records the rename
"#
        }
        "ex" => {
            r#"usage: vn ex <pattern>...

append ignore patterns to the repository root .vnexclude

patterns use gitignore syntax and are resolved relative to the current
directory. A shell-expanded simple glob is stored back as the glob, so
vn ex *.log writes *.log. Quote a pattern to keep it literal, or pass an
explicit path such as ./hello.log.
"#
        }
        "clean" => {
            r#"usage: vn clean [-f]

delete untracked files matched by .vnexclude or .gitignore rules

options:
  -f, --force     delete without prompting (required when stdin is not a terminal)
"#
        }
        "attr" => {
            r#"usage: vn attr <gen|txt|bin|lf|crlf|cr> <glob>...
       vn attr rm <gen|txt|bin|lf|crlf|cr> <glob>...
       vn attr ls

set or remove .vnattribs rules for generated files, text/binary
classification, and line endings

subcommands:
  gen <glob>...             mark paths as generated
  txt <glob>...             force text classification
  bin <glob>...             force binary classification
  lf|crlf|cr <glob>...      set the checkout line ending
  rm <attr> <glob>...       remove an attribute from matching rules
  ls                        list parsed rules

an existing rule for the same glob is updated in place; otherwise a new
rule is appended. Quote globs so the shell does not expand them:
  vn attr gen '*.ssa' '*.bin'
  vn attr bin '*.exe'
  vn attr lf '*.c'
  vn attr rm lf '*.c'
"#
        }
        "undo" => {
            r#"usage: vn undo

record an operation that restores the previous operation view
"#
        }
        "op" => {
            r#"usage: vn op <log|restore|revert> [<op>]

inspect and restore operations
"#
        }
        "revert" => {
            r#"usage: vn revert <rev>

set the working-copy tree to the tree of <rev> without committing

only already-tracked paths are refreshed before the tree is replaced;
untracked files are never added. The result is left as the current
working-copy change, so run 'vn go -message <message>' to record it.
"#
        }
        "rst" | "restore" => {
            r#"usage: vn rst [-rev <rev>] <path>...

restore paths in the working directory from a revision

options:
  -r, -rev <rev>            revision to restore from (default: parent)

paths may be files, directories, or globs. Only matching paths are
written; other working-copy changes are left untouched. Alias: restore
"#
        }
        "merge" => {
            r#"usage: vn merge -message <message> <rev>...

create a merge commit from the working-copy commit and the revisions
the merge never fails; conflicts are stored as conflict values

options:
  -m, -message <message>    merge commit message (required)

an empty undescribed working copy is collapsed into its parent
"#
        }
        "rebase" => {
            r#"usage: vn rebase -s <rev> -d <rev>

rewrite the source change and its descendants onto the destination

options:
  -s, -source <rev>         first change to rewrite
  -d, -destination <rev>    new parent
"#
        }
        "xs" => {
            r#"usage: vn xs [-porcelain]

list conflicted paths and, for text conflicts, conflicting line ranges

porcelain columns (tab-separated):
  path, kind, base-ranges, ours-ranges, theirs-ranges
"#
        }
        "resolve" => {
            r#"usage: vn resolve [-take ours|theirs|base] [-tool <cmd>] [<path>...]
       vn resolve -list

resolve conflicted paths. <path> may be a file, a directory, or a glob.
With no paths, -take or -tool selects all conflicted paths.

Without -take, the current file content is recorded as the resolution.
-tool substitutes $BASE, $OURS, $THEIRS, and $OUTPUT in the command.
"#
        }
        "self-test" => {
            r#"usage: vn self-test

run the format self-tests
"#
        }
        "version" => {
            r#"usage: vn version

print version information

includes the short working-copy revision when run inside a repository
"#
        }
        "help" => {
            r#"usage: vn help [command]

show help for the program or a command

arguments:
  [command]                 command to describe
"#
        }
        "about" => {
            r#"usage: vn about

print project information
"#
        }
        "remote" => {
            r#"usage: vn remote <add|set-url|list|remove> ...

manage native remotes stored in .veins/config

subcommands:
  add <name> <url> [-key:<name>] [-pin:<hash>]
                            add a remote
  set-url <name> <url> [-key:<name>] [-pin:<hash>]
                            change a remote URL (and optionally key/pin)
  list                      list remotes
  remove <name>             remove a remote

an empty -key: or -pin: value clears that setting

examples:
  vn remote add o veins://127.0.0.1:7419/navid-m/veins2
  vn remote set-url o veins://example/repo -key:my-key
"#
        }
        "clone" => {
            r#"usage: vn clone <url> [-blobs:<head|none|all>] [-key:<name>] [-pin:<sha256>] [-autopin] [path]

clone a repository over file://, ssh://, or veins://

records the URL as remote 'o' and makes it the active remote
without -key, the key stored by 'vn auth use' is used when available

-pin:<sha256> matches the server certificate fingerprint
-autopin trusts and stores the certificate on first use (trust on
first use); later connections fail if the certificate changes
"#
        }
        "fetch" => {
            r#"usage: vn fetch [-key:<name>] [-pin:<sha256>] [-autopin] [<remote>] [path]

fetch new history and chunks from a configured native remote

without <remote>, the active remote is used
auth falls back to remote.<name>.key, then 'vn auth use'
-autopin pins the server certificate when the remote has no pin yet
"#
        }
        "pull" | "pl" => {
            r#"usage: vn pull [-merge] [-key:<name>] [-pin:<sha256>] [-autopin] [<remote>] [path]

fetch the active remote and fast-forward the current bookmark

the working copy is checked out after a fast-forward
with -merge, diverged history is merged into the current bookmark
-autopin pins the server certificate when the remote has no pin yet
alias: pl
"#
        }
        "gg" => {
            r#"usage: vn gg [<remote>] [path]
       vn gg <url> [path]

fetch the active remote, or clone when given a URL

the active remote is remote.current, then remote.default,
then o, then the first configured remote
"#
        }
        "push" | "psh" => {
            r#"usage: vn push [-key:<name>] [-pin:<sha256>] [-autopin] [<remote>] [<bookmark>] [path]

push a bookmark to a configured native remote

without <remote>, the active remote is used
without <bookmark>, the current bookmark is pushed
tags reachable from the pushed bookmark are pushed too
auth falls back to remote.<name>.key, then 'vn auth use'
-autopin pins the server certificate when the remote has no pin yet
"#
        }
        "serve" => {
            r#"usage: vn serve -stdio <repo> [-quota <bytes>]
       vn serve -listen <addr:port> -root <dir> -tls-cert <file> -tls-key <file> [-quota <bytes>]

run the native server over standard input/output or TLS 1.3
-quota limits stored pack and index bytes per top-level namespace
"#
        }
        "key" => {
            r#"usage: vn key <generate|list|show> [name]

manage local Ed25519 keys in the user key directory
"#
        }
        "auth" => {
            r#"usage: vn auth <use|list|remove> ...

remember which key clone/fetch/push should use

  vn auth use <key> [<host|url>]   set the default or host key
  vn auth list                     show stored key mappings
  vn auth remove [<host|url>]      remove a mapping
"#
        }
        "access" => {
            r#"usage: vn access <add|list|remove|anonymous> ...

manage a served repository's .veins/access policy
"#
        }
        "whoami" => {
            r#"usage: vn whoami [-autopin] [<remote>|<url>]

connect to a server and report the granted role and key fingerprint
-autopin pins the server certificate when the remote has no pin yet
"#
        }
        "git" => {
            if let Some(sub) = arguments.get(1) {
                match sub.as_str() {
                    "import" => {
                        r#"usage: vn git import [-source:<gitdir>] [-remote:<url>] [-remote-name:<name>] [path]

import commits and refs reachable from a git repository

an empty working tree is checked out to the imported head

arguments:
  [path]                    veins repository (default: .)

options:
  -source:<gitdir>          source git root to mirror (a directory containing .git)
  -remote:<url>             configure a native remote after import
  -remote-name:<name>       remote name to configure (default: o)

without -remote:, no native remote is configured and 'vn psh o'
will fail until one is added with 'vn remote add o <url>'
"#
                    }
                    "export" => {
                        r#"usage: vn git export [path]

export commits reachable from bookmarks and tags into .veins/git
"#
                    }
                    "materialize" => {
                        r#"usage: vn git materialize [path]

replace lazy git-backed blobs with canonical stored blobs.
rewrites affected trees, commits, and refs and records one operation
"#
                    }
                    "fetch" => "usage: vn git fetch [<remote>] [path]\n",
                    "push" => "usage: vn git push [<remote>] <bookmark> [path]\n",
                    "mirror" => git_mirror_usage_text(),
                    "remote" => "usage: vn git remote <add|list|remove> ...\n",
                    other => {
                        return Err(Error::new(format!("unknown git subcommand: {other}")));
                    }
                }
            } else {
                r#"usage: vn git <subcommand> [arguments]

git bridge commands:
  import [-source:<gitdir>] [path]
                            import reachable git commits and refs
  export [path]             export commits into the git mirror
  materialize [path]        replace lazy git blobs with stored blobs
  fetch [<remote>] [path]   git fetch into the mirror, then import
  push [<remote>] <bookmark> [path]
                            export and git push a bookmark
  mirror <push|list|pt> ... mirror all refs or one tag to a git remote
  remote <add|list|remove>  manage git remotes

run 'vn help git <subcommand>' for details
"#
            }
        }
        other => {
            super::usage();
            return Err(Error::new(format!("unknown command: {other}")));
        }
    };
    print!("{text}");
    Ok(0)
}

pub fn git_mirror_usage_text() -> &'static str {
    r#"usage: vn git mirror <push|list|pt> ...

mirror veins refs to a git remote

subcommands:
  list, ls [path]           list git mirror remotes
  push, psh [<remote>] [path]
                            export and push all bookmarks and tags
  pt <tag> [<remote>] [path]
                            export and push one tag

options:
  -dry-run                  show what would be pushed
  -prune                    delete remote refs absent from Veins
  -strict                   fail if any ref cannot be exported
  -no-force                 do not force-push

the default remote is git.mirror, then origin, then the only
configured git remote
"#
}

pub fn fsck(arguments: &[String]) -> Result<u8> {
    let mut path = ".".to_string();
    let mut verbose = false;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && matches!(argument.as_str(), "-v" | "-verbose") {
            verbose = true;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            path = argument.clone();
        }
    }
    let root = layout::discover(Path::new(&path))
        .map_err(|_| Error::new(format!("not a veins repository: {path}")))?;
    fsck_repository(&root, verbose)
}

fn fsck_repository(root: &Path, verbose: bool) -> Result<u8> {
    let mut errors = 0usize;
    let mut warnings = 0usize;
    let format = core::read_file_opt(&layout::format_path(root), 0);
    match format {
        Some(data) if data == b"veins-store 1" || data == b"veins-store 1\n" => {}
        _ => {
            output::error_prefix();
            println!("fsck: {}: invalid .veins/format", root.display());
            errors += 1;
        }
    }
    let promisor = core::read_file_opt(&layout::config_path(root), 0)
        .is_some_and(|data| data.windows(8).any(|window| window == b"promisor"));
    let packs = layout::packs_dir(root);
    let names = core::list_directory(&packs);
    let mut store = Store::open(root)?;
    let mut seen_objects: HashMap<_, ()> = HashMap::new();
    for name in &names {
        let text = String::from_utf8_lossy(name);
        if !text.ends_with(".vpack") {
            continue;
        }
        let path = packs.join(core::path_from_bytes(name));
        let Some(data) = core::read_file_opt(&path, crate::object::MAX_STORE_PACK_BYTES) else {
            output::error_prefix();
            println!("fsck: {}: cannot read pack", path.display());
            errors += 1;
            continue;
        };
        let pack = match crate::store::pack::decode(data) {
            Ok(pack) => pack,
            Err(_) => {
                output::error_prefix();
                println!("fsck: {}: invalid pack", path.display());
                errors += 1;
                continue;
            }
        };
        let stem = &text[..text.len() - 6];
        let index_path = packs.join(format!("{stem}.vidx"));
        let Some(index_data) =
            core::read_file_opt(&index_path, crate::object::MAX_STORE_PACK_BYTES)
        else {
            output::error_prefix();
            println!("fsck: {}: pack has no index", path.display());
            errors += 1;
            continue;
        };
        let index = match crate::store::index::decode(&index_data, Some(pack.trailer)) {
            Ok(index) => index,
            Err(_) => {
                output::error_prefix();
                println!("fsck: {}: invalid index", index_path.display());
                errors += 1;
                continue;
            }
        };
        if index.entries.len() != pack.records.len() {
            output::error_prefix();
            println!(
                "fsck: {}: pack and index object counts differ",
                path.display()
            );
            errors += 1;
            continue;
        }
        let mut visited = vec![false; pack.records.len()];
        for entry in &index.entries {
            let Some(position) = pack.find_by_offset(entry.offset) else {
                output::error_prefix();
                println!(
                    "fsck: {}: index offset names no record for {}",
                    path.display(),
                    entry.id.to_hex()
                );
                errors += 1;
                continue;
            };
            if pack.records[position].id != entry.id {
                output::error_prefix();
                println!(
                    "fsck: {}: index id does not match record for {}",
                    path.display(),
                    entry.id.to_hex()
                );
                errors += 1;
            }
            if visited[position] {
                output::error_prefix();
                println!(
                    "fsck: {}: record indexed more than once {}",
                    path.display(),
                    entry.id.to_hex()
                );
                errors += 1;
            }
            visited[position] = true;
        }
        for position in 0..pack.records.len() {
            if !visited[position] {
                output::error_prefix();
                println!(
                    "fsck: {}: record is not indexed {}",
                    path.display(),
                    pack.records[position].id.to_hex()
                );
                errors += 1;
            }
            let record = &pack.records[position];
            let Ok(body) = pack.get(position) else {
                output::error_prefix();
                println!(
                    "fsck: {}: invalid record {}",
                    path.display(),
                    record.id.to_hex()
                );
                errors += 1;
                continue;
            };
            if crate::object::id::object_id(record.kind, &body) != record.id {
                output::error_prefix();
                println!(
                    "fsck: {}: hash mismatch for {}",
                    path.display(),
                    record.id.to_hex()
                );
                errors += 1;
                continue;
            }
            if seen_objects.insert(record.id, ()).is_some() {
                warnings += 1;
            }
            check_object_refs(
                &mut store,
                &body,
                record.kind,
                promisor,
                &mut errors,
                &mut warnings,
            )?;
        }
    }
    let heads = ops::read_heads(root)?;
    for head in heads {
        if store.operation(head)?.is_none() {
            output::error_prefix();
            println!("fsck: operation head is missing: {}", head.to_hex());
            errors += 1;
        }
    }
    if verbose && warnings > 0 {
        output::warning_prefix();
        println!("{warnings} warning(s)");
    }
    if errors == 0 {
        output::info_prefix();
        println!("fsck: clean");
        Ok(0)
    } else {
        output::error_prefix();
        println!("{errors} error(s)");
        Ok(1)
    }
}

fn check_object_refs(
    store: &mut Store,
    body: &[u8],
    kind: u8,
    promisor: bool,
    errors: &mut usize,
    warnings: &mut usize,
) -> Result<()> {
    let mut check = |id: crate::object::id::Id, expected: u8| -> Result<()> {
        if store.contains(id) {
            return Ok(());
        }
        if promisor && matches!(expected, crate::object::TYPE_CHUNK | TYPE_BLOB) {
            *warnings += 1;
        } else {
            output::error_prefix();
            println!("fsck: missing object {}", id.to_hex());
            *errors += 1;
        }
        Ok(())
    };
    match kind {
        TYPE_BLOB => {
            if let Ok(blob) = crate::object::blob::decode(body) {
                if blob.form != crate::object::blob::BlobForm::Inline {
                    let expected = if blob.form == crate::object::blob::BlobForm::Leaf {
                        crate::object::TYPE_CHUNK
                    } else {
                        TYPE_BLOB
                    };
                    for entry in blob.entries {
                        check(entry.id, expected)?;
                    }
                }
            }
        }
        TYPE_TREE => {
            if let Ok(tree) = tree::decode(body) {
                for entry in tree.entries {
                    match entry.kind {
                        tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK => {
                            check(entry.target, TYPE_BLOB)?;
                        }
                        KIND_SUBTREE => check(entry.target, TYPE_TREE)?,
                        KIND_CONFLICT => check(entry.target, TYPE_CONFLICT)?,
                        _ => {}
                    }
                }
            }
        }
        TYPE_CONFLICT => {
            if let Ok(conflict) = crate::object::conflict::decode(body) {
                for value in conflict.adds.iter().chain(conflict.removes.iter()) {
                    if let Some(target) = value.target {
                        let expected = match value.kind {
                            1 | 2 | 3 => TYPE_BLOB,
                            4 => TYPE_TREE,
                            6 => TYPE_CONFLICT,
                            _ => continue,
                        };
                        check(target, expected)?;
                    }
                }
            }
        }
        TYPE_COMMIT => {
            if let Ok(commit) = crate::object::commit::decode(body) {
                for parent in commit.parents {
                    check(parent, TYPE_COMMIT)?;
                }
                check(commit.root_tree, TYPE_TREE)?;
            }
        }
        TYPE_OPERATION => {
            if let Ok(operation) = crate::object::view::decode_operation(body) {
                for parent in operation.parents {
                    check(parent, TYPE_OPERATION)?;
                }
                check(operation.view, TYPE_VIEW)?;
            }
        }
        TYPE_VIEW => {
            if let Ok(view) = crate::object::view::decode_view(body) {
                for head in view.heads {
                    check(head, TYPE_COMMIT)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn repack(arguments: &[String]) -> Result<u8> {
    let mut path = ".".to_string();
    let mut verbose = false;
    let mut level = 6;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags && matches!(argument.as_str(), "-v" | "-verbose") {
            verbose = true;
        } else if !end_flags && let Some(value) = argument.strip_prefix("-level:") {
            level = value
                .parse::<i32>()
                .map_err(|_| Error::new("-level: requires a value (1-19)"))?;
            if !(1..=19).contains(&level) {
                return Err(Error::new("compression level must be between 1 and 19"));
            }
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        } else {
            path = argument.clone();
        }
    }
    let root = layout::discover(Path::new(&path))
        .map_err(|_| Error::new(format!("not a veins repository: {path}")))?;
    let packs = layout::packs_dir(&root);
    let mut objects = Vec::new();
    let mut seen = crate::store::pack::IdSet::default();
    let mut before = 0u64;
    let mut names = core::list_directory(&packs);
    names.sort();
    for name in names {
        let text = String::from_utf8_lossy(&name);
        if !text.ends_with(".vpack") {
            continue;
        }
        let path = packs.join(core::path_from_bytes(&name));
        let Some(data) = core::read_file_opt(&path, crate::object::MAX_STORE_PACK_BYTES) else {
            output::error_prefix();
            println!("cannot read pack {text}");
            return Ok(1);
        };
        before += data.len() as u64;
        let Ok(pack) = crate::store::pack::decode(data) else {
            output::error_prefix();
            println!("cannot decode pack {text}");
            return Ok(1);
        };
        for (index, record) in pack.records.iter().enumerate() {
            if !seen.insert(record.id) {
                continue;
            }
            let Ok(body) = pack.get(index) else {
                output::error_prefix();
                println!("cannot read object {}", record.id.to_hex());
                return Ok(1);
            };
            objects.push(crate::object::RawObject::known(
                record.kind,
                record.id,
                body,
            ));
        }
    }
    if objects.is_empty() {
        output::info_prefix();
        println!("no objects to repack");
        return Ok(0);
    }
    let output_pack = crate::store::pack::encode(&objects, level);
    if crate::store::pack::write_output(&root, &output_pack, 0) != 0 {
        output::error_prefix();
        println!("cannot write repacked pack");
        return Ok(1);
    }
    for name in core::list_directory(&packs) {
        let text = String::from_utf8_lossy(&name);
        let is_pack = text.ends_with(".vpack");
        let is_index = text.ends_with(".vidx");
        if !is_pack && !is_index {
            continue;
        }
        let stem = if is_pack {
            &text[..text.len() - 6]
        } else {
            &text[..text.len() - 5]
        };
        if stem == output_pack.name {
            continue;
        }
        let _ = core::remove_file(&packs.join(core::path_from_bytes(&name)));
    }
    if verbose {
        output::info_prefix();
        println!(
            "repacked {} objects, {} KiB -> {} KiB",
            output_pack.count,
            before / 1024,
            (output_pack.pack.len() + output_pack.index.len()) as u64 / 1024
        );
    }
    Ok(0)
}

pub fn inf(arguments: &[String]) -> Result<u8> {
    let mut include_generated = false;
    let mut end_flags = false;
    for argument in arguments {
        if !end_flags && argument == "--" {
            end_flags = true;
        } else if !end_flags
            && matches!(
                argument.as_str(),
                "-inc-gen" | "-include-generated" | "--include-generated"
            )
        {
            include_generated = true;
        } else if !end_flags && core::is_flag(argument) {
            return Err(Error::new(format!("unknown flag: {argument}")));
        }
    }
    let root = output::open_repo().ok_or_else(|| Error::new("not a veins repository"))?;
    let mut store = Store::open(&root)?;
    let view = ops::current_view(&root, &mut store)?.unwrap_or_default();
    let working = ops::working_copy_id(&view);
    let rules = AttributeRules::load(&root);

    let mut total_files = 0u64;
    let mut total_lines = 0u64;
    let mut generated_files = 0u64;
    let mut generated_lines = 0u64;
    let mut generated_bytes = 0u64;
    let mut by_ext: HashMap<String, (u64, u64, u64)> = HashMap::new();

    let tree = match working {
        Some(working) => graph::load_commit(&mut store, working)?.map(|commit| commit.root_tree),
        None => None,
    };
    if let Some(tree) = tree {
        // Load every pack index up front so the per-file lookups below go
        // through the merged store index instead of scanning each pack.
        store.preload()?;
        let entries = tree::flatten(&mut store, tree)?;
        let files: Vec<&tree::FlatEntry> = entries
            .iter()
            .filter(|entry| matches!(entry.kind, tree::KIND_FILE | tree::KIND_EXECUTABLE))
            .collect();

        // Identical blobs are common (licenses, generated headers, empty
        // files), so measure every distinct object once.
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for entry in &files {
            if seen.insert(entry.target) {
                unique.push(entry.target);
            }
        }
        let measure =
            |id: &crate::object::id::Id| -> (crate::object::id::Id, Option<graph::BlobMeasure>) {
                let mut measured = graph::BlobMeasure::default();
                let ok = graph::measure_blob_loaded(&store, *id, &mut measured)
                    .ok()
                    .unwrap_or(false);
                (*id, ok.then_some(measured))
            };

        let mut workers = std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(1);
        workers = workers.min(unique.len()).min(16);
        let measured: Vec<(crate::object::id::Id, Option<graph::BlobMeasure>)> = if workers <= 1 {
            unique.iter().map(measure).collect()
        } else {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .map_err(|error| Error::new(error.to_string()))?;
            pool.install(|| unique.par_iter().map(measure).collect())
        };
        let measured: HashMap<crate::object::id::Id, Option<graph::BlobMeasure>> =
            measured.into_iter().collect();

        for entry in &files {
            let attributes = rules.lookup(&String::from_utf8_lossy(&entry.path));
            let measured = measured.get(&entry.target).copied().flatten();
            let binary = attributes.text == AttributeText::Binary
                || (attributes.text == AttributeText::Auto
                    && measured.is_some_and(|value| value.has_nul));
            let lines = if binary {
                0
            } else {
                measured.map_or(0, |value| value.lines)
            };
            let bytes = measured.map_or(0, |value| value.bytes);
            if attributes.generated {
                generated_files += 1;
                generated_lines += lines;
                generated_bytes += bytes;
                if !include_generated {
                    continue;
                }
            }
            total_files += 1;
            total_lines += lines;
            let stat = by_ext.entry(ext_of(&entry.path)).or_insert((0, 0, 0));
            stat.0 += 1;
            stat.1 += lines;
            stat.2 += bytes;
        }
    }

    let mut commits = 0u64;
    let mut has_time = false;
    let mut created = 0i64;
    let mut last = 0i64;
    let mut authors: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut stack = graph::view_roots(&view);
    let mut seen = HashSet::new();
    stack.retain(|id| seen.insert(*id));
    while let Some(id) = stack.pop() {
        let Some(commit) = graph::load_commit(&mut store, id)? else {
            continue;
        };
        commits += 1;
        let seconds = commit.committer.seconds;
        if has_time {
            created = created.min(seconds);
            last = last.max(seconds);
        } else {
            created = seconds;
            last = seconds;
            has_time = true;
        }
        let mut name = commit.author.name;
        if name.is_empty() {
            name = b"(unknown)".to_vec();
        }
        *authors.entry(name).or_insert(0) += 1;
        for parent in commit.parents {
            if seen.insert(parent) {
                stack.push(parent);
            }
        }
    }

    println!();
    println!("{}", output::bold_cyan("Repository overview"));
    println!();
    row_value(
        "Project",
        &root.file_name().unwrap_or_default().to_string_lossy(),
    );
    print_left("HEAD", 14, None, true);
    match working {
        Some(id) => println!("{}", id.short()),
        None => println!("<none>"),
    }
    row_number("Changes", commits);
    row_number("Bookmarks", view.bookmarks.len() as u64);
    row_number("Tags", view.tags.len() as u64);
    row_number("Files", total_files);
    row_number("Lines", total_lines);
    row_number("Authors", authors.len() as u64);
    if has_time {
        show_date("Created", created);
        show_date("Last change", last);
    }
    print_left("Size", 14, None, true);
    println!("{}", size_text(dir_size(&layout::veins_dir(&root), 0)));
    if generated_files > 0 {
        print_left("Generated", 14, None, true);
        print!(
            "{generated_files} files  {generated_lines} lines  {}",
            size_text(generated_bytes)
        );
        if !include_generated {
            print!("  (excluded; use -inc-gen)");
        }
        println!();
    }
    println!();

    println!("{}", output::bold_cyan("Languages"));
    println!();
    if by_ext.is_empty() {
        println!("  no tracked files");
    } else {
        let mut entries: Vec<_> = by_ext.into_iter().collect();
        entries.sort_by(|left, right| {
            right
                .1
                .1
                .cmp(&left.1.1)
                .then_with(|| left.0.as_bytes().cmp(right.0.as_bytes()))
        });
        let width = entries
            .iter()
            .fold(6usize, |width, (ext, _)| width.max(ext.len()));
        for (index, (ext, (files, lines, _))) in entries.into_iter().enumerate() {
            print_left(&ext, width, None, false);
            print!("  ");
            print_bar(lines, total_lines, index);
            print!("  ");
            print_percent(percent(lines, total_lines));
            println!("%  {lines} lines  {files} files");
        }
    }
    println!();

    println!("{}", output::bold_cyan("Authors"));
    println!();
    if authors.is_empty() {
        println!("  no commits");
    } else {
        let mut entries: Vec<_> = authors.into_iter().collect();
        entries.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        let width = entries.iter().fold(6usize, |width, (name, _)| {
            width.max(String::from_utf8_lossy(name).len())
        });
        for (index, (name, count)) in entries.into_iter().enumerate() {
            let name = String::from_utf8_lossy(&name);
            print_left(&name, width, Some("36"), false);
            print!("  ");
            print_bar(count, commits, index);
            print!("  ");
            print_percent(percent(count, commits));
            println!("%  {count} commits");
        }
    }
    println!();
    Ok(0)
}

fn percent(value: u64, total: u64) -> u64 {
    if total == 0 {
        0
    } else {
        (value * 100 + total / 2) / total
    }
}

fn print_percent(value: u64) {
    if value < 10 {
        print!("  {value}");
    } else if value < 100 {
        print!(" {value}");
    } else {
        print!("{value}");
    }
}

fn bar_color(index: usize) -> &'static str {
    const COLORS: [&str; 8] = ["96", "92", "93", "95", "94", "91", "36", "32"];
    COLORS[index % COLORS.len()]
}

fn print_bar(value: u64, total: u64, index: usize) {
    let mut filled = 0u64;
    if total > 0 && value > 0 {
        filled = (value * 24 + total / 2) / total;
        if filled == 0 {
            filled = 1;
        }
        if filled > 24 {
            filled = 24;
        }
    }
    for _ in 0..filled {
        output::print_styled(bar_color(index), "\u{2588}");
    }
    for _ in filled..24 {
        output::print_styled("90", "\u{2591}");
    }
}

fn print_left(text: &str, width: usize, color: Option<&str>, dim: bool) {
    if dim {
        output::print_styled("2", text);
    } else if let Some(color) = color {
        output::print_styled(color, text);
    } else {
        print!("{text}");
    }
    for _ in text.len()..width {
        print!(" ");
    }
}

fn row_value(label: &str, value: &str) {
    print_left(label, 14, None, true);
    println!("{value}");
}

fn row_number(label: &str, value: u64) {
    print_left(label, 14, None, true);
    println!("{value}");
}

fn show_date(label: &str, seconds: i64) {
    let stamp = crate::time::format_utc(seconds);
    print_left(label, 14, None, true);
    println!("{}", &stamp[..10.min(stamp.len())]);
}

fn dir_size(path: &Path, depth: usize) -> u64 {
    if depth > 64 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_file() {
            total += metadata.len();
        } else if metadata.is_dir() {
            total += dir_size(&entry.path(), depth + 1);
        }
    }
    total
}

fn size_text(value: u64) -> String {
    if value >= 1_073_741_824 {
        format!(
            "{}.{} GiB",
            value / 1_073_741_824,
            ((value % 1_073_741_824) * 10) / 1_073_741_824
        )
    } else if value >= 1_048_576 {
        format!(
            "{}.{} MiB",
            value / 1_048_576,
            ((value % 1_048_576) * 10) / 1_048_576
        )
    } else if value >= 1024 {
        format!("{}.{} KiB", value / 1024, ((value % 1024) * 10) / 1024)
    } else {
        format!("{value} B")
    }
}

fn ext_of(path: &[u8]) -> String {
    let text = String::from_utf8_lossy(path);
    let base_start = text.rfind('/').map(|index| index + 1).unwrap_or(0);
    let dot = text.rfind('.');
    match dot {
        Some(position) if position > base_start && position + 1 < text.len() => {
            text[position..].to_ascii_lowercase()
        }
        _ => "(none)".to_string(),
    }
}
