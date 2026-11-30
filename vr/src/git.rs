use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::core;
use crate::error::{Error, Result};
use crate::identity;
use crate::object::blob;
use crate::object::commit::{self, Commit, Sig};
use crate::object::id::Id;
use crate::object::tree::{self, FlatEntry, TreeEntry};
use crate::object::view::{Bookmark, TagRef};
use crate::object::{TYPE_COMMIT, TYPE_TREE};
use crate::protocol::promisor;
use crate::store::Txn;
use crate::store::graph;
use crate::store::layout;
use crate::store::ops;
use crate::store::reader::Store;

#[derive(Clone, Copy)]
pub struct Oid(pub [u8; 20]);

impl Oid {
    pub fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 40 {
            return None;
        }
        let mut value = [0u8; 20];
        for index in 0..20 {
            let high = hex_value(text.as_bytes()[index * 2])?;
            let low = hex_value(text.as_bytes()[index * 2 + 1])?;
            value[index] = (high << 4) | low;
        }
        Some(Self(value))
    }

    pub fn hex(self) -> String {
        let mut output = String::with_capacity(40);
        for byte in self.0 {
            output.push_str(&format!("{byte:02x}"));
        }
        output
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn mirror_dir(root: &Path) -> PathBuf {
    layout::git_dir(root)
}

fn run_git(arguments: &[&str], cwd: Option<&Path>, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    command.args(arguments);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().map_err(Error::from)?;
    if let Some(data) = stdin {
        use std::io::Write;
        let mut pipe = child
            .stdin
            .take()
            .ok_or_else(|| Error::new("cannot open git stdin"))?;
        pipe.write_all(data).map_err(Error::from)?;
    }
    let output = child.wait_with_output().map_err(Error::from)?;
    if !output.status.success() {
        return Err(Error::new(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(output.stdout)
}

fn git_dir_command(arguments: &[&str], mirror: &Path, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut full = vec!["--git-dir", mirror.to_str().unwrap_or("")];
    full.extend_from_slice(arguments);
    run_git(&full, None, stdin)
}

pub fn prepare_mirror(root: &Path, source: &str) -> i32 {
    let source_path = Path::new(source);
    if !source_path.join(".git").exists() {
        return 2;
    }
    let mirror = mirror_dir(root);
    let _ = std::fs::remove_dir_all(&mirror);
    if let Some(parent) = mirror.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mirror_text = mirror.to_str().unwrap_or("");
    match run_git(&["clone", "--mirror", source, mirror_text], None, None) {
        Ok(_) => 0,
        Err(_) => 1,
    }
}

pub fn configure_remote(root: &Path, url: &str, name: &str) {
    if url.is_empty() {
        crate::cli::output::warning_prefix();
        println!(
            "no native remote configured; set one with 'vn remote add o <url>' and push with 'vn psh o'"
        );
        return;
    }
    core::repo_config_set(root, &format!("remote.{name}.url"), url);
    core::repo_config_set(root, "remote.default", name);
}

pub fn import(root: &Path) -> i32 {
    match import_inner(root) {
        Ok(()) => 0,
        Err(error) => {
            crate::cli::output::error_prefix();
            println!("git import failed: {error}");
            1
        }
    }
}

fn import_inner(root: &Path) -> Result<()> {
    let mirror = mirror_dir(root);
    let refs_output = git_dir_command(&["for-each-ref", "--format=%(refname)"], &mirror, None)?;
    let refs_text = String::from_utf8_lossy(&refs_output);
    let mut bookmarks = Vec::new();
    let mut tags = Vec::new();
    for line in refs_text.lines() {
        let name = line.trim();
        if name.is_empty() {
            continue;
        }
        let Some(oid_text) =
            git_dir_command(&["rev-parse", &format!("{name}^{{commit}}")], &mirror, None)
                .ok()
                .and_then(|data| String::from_utf8(data).ok())
        else {
            continue;
        };
        let Some(oid) = Oid::from_hex(oid_text.trim()) else {
            continue;
        };
        if let Some(short) = name.strip_prefix("refs/heads/") {
            bookmarks.push((short.to_string(), oid));
        } else if let Some(short) = name.strip_prefix("refs/tags/") {
            tags.push((short.to_string(), oid));
        }
    }
    let revs = git_dir_command(&["rev-list", "--all", "--reverse"], &mirror, None)?;
    let revs_text = String::from_utf8_lossy(&revs);
    let mut store = Store::open(root)?;
    let mut txn = Txn::begin(root, &mut store)?;
    let mut mapped: HashMap<String, Id> = HashMap::new();
    let mut ordered: Vec<String> = revs_text
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    ordered.reverse();
    ordered.reverse();
    let progress = crate::core::Progress::new("importing commits", ordered.len());
    for oid_text in ordered {
        let Some(oid) = Oid::from_hex(&oid_text) else {
            continue;
        };
        import_commit(&mirror, &mut txn, &mut store, oid, &mut mapped)?;
        progress.advance(1);
    }
    progress.finish();
    for (name, oid) in bookmarks {
        if let Some(target) = mapped.get(&oid.hex()) {
            set_bookmark(txn.view_mut(), &name, *target);
        }
    }
    for (name, oid) in tags {
        if let Some(target) = mapped.get(&oid.hex()) {
            set_tag(txn.view_mut(), &name, *target);
        }
    }
    ops::rebuild_heads(txn.view_mut());
    let default = bookmarks_default(&txn.view().bookmarks);
    let default_name = bookmarks_default_name(&txn.view().bookmarks);
    txn.finish("git import")?;
    store.refresh()?;
    if let Some(target) = default {
        let mut checkout_txn = Txn::begin(root, &mut store)?;
        let child = create_working_copy(&mut checkout_txn, &mut store, target)?;
        ops::set_workspace(checkout_txn.view_mut(), child);
        ops::rebuild_heads(checkout_txn.view_mut());
        checkout_txn.finish("checkout")?;
    }
    if let Some(name) = default_name {
        core::set_current_bookmark(root, &name);
    }
    materialize(root);
    Ok(())
}

fn bookmarks_default(bookmarks: &[Bookmark]) -> Option<Id> {
    for bookmark in bookmarks {
        if matches!(bookmark.name.as_slice(), b"main" | b"master") {
            return bookmark.targets.adds.first().copied().flatten();
        }
    }
    bookmarks
        .iter()
        .find_map(|bookmark| bookmark.targets.adds.first().copied().flatten())
}

fn bookmarks_default_name(bookmarks: &[Bookmark]) -> Option<String> {
    for bookmark in bookmarks {
        if matches!(bookmark.name.as_slice(), b"main" | b"master") {
            return Some(String::from_utf8_lossy(&bookmark.name).into_owned());
        }
    }
    bookmarks
        .first()
        .map(|bookmark| String::from_utf8_lossy(&bookmark.name).into_owned())
}

fn set_bookmark(view: &mut crate::object::view::View, name: &str, target: Id) {
    ops::set_bookmark_target(view, name.as_bytes(), target);
}

fn set_tag(view: &mut crate::object::view::View, name: &str, target: Id) {
    view.tags.push(TagRef {
        name: name.as_bytes().to_vec(),
        target,
    });
}

fn create_working_copy(txn: &mut Txn, store: &mut Store, parent: Id) -> Result<Id> {
    let loaded = graph::load_commit(store, parent)?
        .ok_or_else(|| Error::new("cannot read parent commit"))?;
    let signature = identity::signature(store.root());
    let commit = Commit {
        version: 1,
        parents: vec![parent],
        root_tree: loaded.root_tree,
        change_id: identity::random_change_id(),
        author: signature.clone(),
        committer: signature,
        message: Vec::new(),
        renames_state: commit::RENAMES_RECORDED,
        renames: Vec::new(),
        extra: Vec::new(),
    };
    Ok(txn.add_object(TYPE_COMMIT, commit::encode(&commit)))
}

struct ParsedCommit {
    parents: Vec<String>,
    author: Sig,
    committer: Sig,
    message: Vec<u8>,
    extra: Vec<(Vec<u8>, Vec<u8>)>,
}

fn parse_sig(text: &str) -> Sig {
    let (name, rest) = text.split_once(" <").unwrap_or((text, "> 0 +0000"));
    let (email, rest) = rest.split_once('>').unwrap_or((rest, " 0 +0000"));
    let mut parts = rest.split_whitespace();
    let seconds = parts
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let tz = parts.next().unwrap_or("+0000");
    let tz_min = parse_tz(tz);
    Sig {
        name: name.as_bytes().to_vec(),
        email: email.as_bytes().to_vec(),
        seconds,
        tz_min,
    }
}

fn parse_tz(text: &str) -> i16 {
    if text.len() != 5 {
        return 0;
    }
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let hours: i16 = text[1..3].parse().unwrap_or(0);
    let minutes: i16 = text[3..5].parse().unwrap_or(0);
    sign * (hours * 60 + minutes)
}

fn parse_git_commit(data: &[u8]) -> Option<ParsedCommit> {
    let split = data
        .windows(2)
        .position(|window| window == b"\n\n")
        .unwrap_or(data.len());
    let header = String::from_utf8_lossy(&data[..split]);
    let message = if split + 2 <= data.len() {
        data[split + 2..].to_vec()
    } else {
        Vec::new()
    };
    let mut parents = Vec::new();
    let mut author = Sig::default();
    let mut committer = Sig::default();
    let mut extra = Vec::new();
    for line in header.lines() {
        if let Some(value) = line.strip_prefix("parent ") {
            parents.push(value.to_string());
        } else if let Some(value) = line.strip_prefix("author ") {
            author = parse_sig(value);
        } else if let Some(value) = line.strip_prefix("committer ") {
            committer = parse_sig(value);
        } else if let Some((key, value)) = line.split_once(' ')
            && !line.starts_with(' ')
            && key != "gpgsig"
        {
            extra.push((key.as_bytes().to_vec(), value.as_bytes().to_vec()));
        }
    }
    Some(ParsedCommit {
        parents,
        author,
        committer,
        message,
        extra,
    })
}

fn import_commit(
    mirror: &Path,
    txn: &mut Txn,
    store: &mut Store,
    oid: Oid,
    mapped: &mut HashMap<String, Id>,
) -> Result<()> {
    if mapped.contains_key(&oid.hex()) {
        return Ok(());
    }
    let data = git_dir_command(&["cat-file", "commit", &oid.hex()], mirror, None)?;
    let parsed = parse_git_commit(&data).ok_or_else(|| Error::new("corrupt git commit"))?;
    for parent in &parsed.parents {
        if let Some(parent_oid) = Oid::from_hex(parent)
            && !mapped.contains_key(&oid.hex())
        {
            import_commit(mirror, txn, store, parent_oid, mapped)?;
        }
    }
    let entries = git_flat_entries(mirror, &oid.hex())?;
    let root_tree = build_tree(txn, &entries)?;
    let parents: Vec<Id> = parsed
        .parents
        .iter()
        .filter_map(|parent| mapped.get(parent).copied())
        .collect();
    let change_hash = blake3::hash(oid.hex().as_bytes());
    let mut change_id = [0u8; 16];
    change_id.copy_from_slice(&change_hash.as_bytes()[..16]);
    let commit = Commit {
        version: 1,
        parents,
        root_tree,
        change_id,
        author: parsed.author,
        committer: parsed.committer,
        message: parsed.message,
        renames_state: commit::RENAMES_UNKNOWN,
        renames: Vec::new(),
        extra: parsed.extra,
    };
    let id = txn.add_object(TYPE_COMMIT, commit::encode(&commit));
    mapped.insert(oid.hex(), id);
    Ok(())
}

fn git_flat_entries(mirror: &Path, revision: &str) -> Result<Vec<FlatEntry>> {
    let output = git_dir_command(&["ls-tree", "-r", "-z", revision], mirror, None)?;
    let mut entries = Vec::new();
    for record in output.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&record[..tab]).into_owned();
        let path = record[tab + 1..].to_vec();
        let mut parts = meta.split_whitespace();
        let mode = parts.next().unwrap_or("100644");
        let kind = parts.next().unwrap_or("blob");
        let oid_text = parts.next().unwrap_or("");
        let kind = if kind == "commit" || mode == "160000" {
            tree::KIND_SUBMODULE
        } else if mode == "120000" {
            tree::KIND_SYMLINK
        } else if mode == "100755" {
            tree::KIND_EXECUTABLE
        } else {
            tree::KIND_FILE
        };
        let target = if kind == tree::KIND_SUBMODULE {
            let Some(oid) = Oid::from_hex(oid_text) else {
                continue;
            };
            let mut id = [0u8; 32];
            id[..20].copy_from_slice(&oid.0);
            Id(id)
        } else {
            let data = git_dir_command(&["cat-file", "blob", oid_text], mirror, None)?;
            let build = blob::build(&data);
            for object in build.objects {
                txn_add_later(&object);
            }
            build.root
        };
        entries.push(FlatEntry { path, kind, target });
    }
    Ok(entries)
}

thread_local! {
    static PENDING: std::cell::RefCell<Vec<crate::object::RawObject>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn txn_add_later(object: &crate::object::RawObject) {
    PENDING.with(|pending| pending.borrow_mut().push(object.clone()));
}

fn drain_pending(txn: &mut Txn) {
    PENDING.with(|pending| {
        for object in pending.borrow_mut().drain(..) {
            txn.add_known(object.kind, object.id, object.body);
        }
    });
}

fn build_tree(txn: &mut Txn, entries: &[FlatEntry]) -> Result<Id> {
    drain_pending(txn);
    let mut sorted = entries.to_vec();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));
    build_level(txn, &sorted, 0, sorted.len(), 0)
}

fn build_level(
    txn: &mut Txn,
    entries: &[FlatEntry],
    start: usize,
    end: usize,
    prefix: usize,
) -> Result<Id> {
    let mut output = Vec::new();
    let mut index = start;
    while index < end {
        let entry = &entries[index];
        let cut = entry.path[prefix..]
            .iter()
            .position(|byte| *byte == b'/')
            .map(|offset| prefix + offset)
            .unwrap_or(entry.path.len());
        let name = entry.path[prefix..cut].to_vec();
        if cut == entry.path.len() {
            output.push(TreeEntry {
                name,
                kind: entry.kind,
                target: entry.target,
            });
            index += 1;
        } else {
            let mut next = index + 1;
            while next < end {
                let other = &entries[next];
                let other_cut = other.path[prefix..]
                    .iter()
                    .position(|byte| *byte == b'/')
                    .map(|offset| prefix + offset)
                    .unwrap_or(other.path.len());
                if other_cut != cut || other.path[prefix..cut] != entry.path[prefix..cut] {
                    break;
                }
                next += 1;
            }
            let child = build_level(txn, entries, index, next, cut + 1)?;
            output.push(TreeEntry {
                name,
                kind: tree::KIND_SUBTREE,
                target: child,
            });
            index = next;
        }
    }
    Ok(txn.add_object(TYPE_TREE, tree::encode(&output)?))
}

pub fn materialize(root: &Path) -> i32 {
    let result = (|| -> Result<()> {
        let mut store = Store::open(root)?;
        let view =
            ops::current_view(root, &mut store)?.ok_or_else(|| Error::new("no operation state"))?;
        if let Some(working) = ops::working_copy_id(&view)
            && let Some(commit) = graph::load_commit(&mut store, working)?
        {
            let progress = crate::core::Progress::new("checking out files", 0);
            crate::worktree::checkout::materialize_with_progress(
                root,
                &mut store,
                None,
                commit.root_tree,
                Some(&progress),
            )?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            crate::cli::output::error_prefix();
            println!("git materialize failed: {error}");
            1
        }
    }
}

pub fn export(root: &Path) -> i32 {
    match export_inner(root) {
        Ok(()) => 0,
        Err(error) => {
            crate::cli::output::error_prefix();
            println!("git export failed: {error}");
            1
        }
    }
}

fn export_inner(root: &Path) -> Result<()> {
    let mirror = mirror_dir(root);
    if !mirror.is_dir() {
        std::fs::create_dir_all(&mirror)?;
        run_git(
            &["init", "--bare", mirror.to_str().unwrap_or("")],
            None,
            None,
        )?;
    }
    let mut store = Store::open(root)?;
    let view = ops::current_view(root, &mut store)?.unwrap_or_default();
    let commits = graph::collect_commits(&mut store, &graph::view_roots(&view))?;
    let nodes: Vec<graph::LogNode> = {
        let mut output = Vec::new();
        for id in &commits {
            if let Some(commit) = graph::load_commit(&mut store, *id)? {
                output.push(graph::LogNode {
                    id: *id,
                    seconds: commit.committer.seconds,
                    parents: commit.parents,
                });
            }
        }
        output
    };
    let order = graph::order_log_nodes(&nodes);
    let mut ordered = Vec::new();
    for index in order.into_iter().rev() {
        ordered.push(nodes[index].id);
    }
    if store.has_promisor() {
        store.preload()?;
        let mut seen_blobs = HashSet::new();
        let mut chunks = Vec::new();
        for id in &ordered {
            let Some(commit) = graph::load_commit(&mut store, *id)? else {
                continue;
            };
            for entry in tree::flatten(&mut store, commit.root_tree)? {
                if matches!(
                    entry.kind,
                    tree::KIND_FILE | tree::KIND_EXECUTABLE | tree::KIND_SYMLINK
                ) {
                    crate::worktree::checkout::collect_blob_chunks(
                        &store,
                        entry.target,
                        &mut seen_blobs,
                        &mut chunks,
                    )?;
                }
            }
        }
        let mut missing = Vec::new();
        for id in chunks {
            if !store.contains(id) {
                missing.push(id);
            }
        }
        if !missing.is_empty() {
            promisor::fetch_chunks(root, &missing)?;
            store.refresh()?;
        }
    }
    let mut stream: Vec<u8> = Vec::new();
    let mut marks: HashMap<Id, usize> = HashMap::new();
    let mut blob_marks: HashMap<Id, usize> = HashMap::new();
    let mut next_mark = 1usize;
    let mut next_blob = 1_000_000usize;
    for id in &ordered {
        let Some(commit) = graph::load_commit(&mut store, *id)? else {
            return Err(Error::new(format!(
                "commit {}: cannot load commit",
                id.short()
            )));
        };
        let entries = tree::flatten(&mut store, commit.root_tree)?;
        let mut file_lines = Vec::new();
        for entry in &entries {
            if matches!(entry.kind, tree::KIND_CONFLICT | tree::KIND_SUBMODULE) {
                continue;
            }
            let mark = if let Some(mark) = blob_marks.get(&entry.target) {
                *mark
            } else {
                let Some(data) = graph::read_blob(&mut store, entry.target)? else {
                    return Err(Error::new(format!(
                        "commit {}: cannot read blob {} for {}",
                        id.short(),
                        entry.target.to_hex(),
                        String::from_utf8_lossy(&entry.path)
                    )));
                };
                let mark = next_blob;
                next_blob += 1;
                blob_marks.insert(entry.target, mark);
                stream.extend_from_slice(
                    format!("blob\nmark :{mark}\ndata {}\n", data.len()).as_bytes(),
                );
                stream.extend_from_slice(&data);
                stream.push(b'\n');
                mark
            };
            let mode = match entry.kind {
                tree::KIND_EXECUTABLE => "100755",
                tree::KIND_SYMLINK => "120000",
                _ => "100644",
            };
            let mut line = format!("M {mode} :{mark} ").into_bytes();
            line.extend_from_slice(&entry.path);
            line.push(b'\n');
            file_lines.push(line);
        }
        let mark = next_mark;
        next_mark += 1;
        marks.insert(*id, mark);
        stream.extend_from_slice(b"commit refs/veins/export\n");
        stream.extend_from_slice(format!("mark :{mark}\n").as_bytes());
        stream.extend_from_slice(
            format!(
                "author {} <{}> {} {}\n",
                String::from_utf8_lossy(&commit.author.name),
                String::from_utf8_lossy(&commit.author.email),
                commit.author.seconds,
                format_tz(commit.author.tz_min)
            )
            .as_bytes(),
        );
        stream.extend_from_slice(
            format!(
                "committer {} <{}> {} {}\n",
                String::from_utf8_lossy(&commit.committer.name),
                String::from_utf8_lossy(&commit.committer.email),
                commit.committer.seconds,
                format_tz(commit.committer.tz_min)
            )
            .as_bytes(),
        );
        stream.extend_from_slice(format!("data {}\n", commit.message.len()).as_bytes());
        stream.extend_from_slice(&commit.message);
        stream.push(b'\n');
        if let Some(parent) = commit.parents.first()
            && let Some(parent_mark) = marks.get(parent)
        {
            stream.extend_from_slice(format!("from :{parent_mark}\n").as_bytes());
        }
        for parent in commit.parents.iter().skip(1) {
            if let Some(parent_mark) = marks.get(parent) {
                stream.extend_from_slice(format!("merge :{parent_mark}\n").as_bytes());
            }
        }
        stream.extend_from_slice(b"deleteall\n");
        for line in file_lines {
            stream.extend_from_slice(&line);
        }
        stream.push(b'\n');
    }
    for bookmark in &view.bookmarks {
        if let Some(target) = bookmark.targets.adds.first().copied().flatten()
            && let Some(mark) = marks.get(&target)
        {
            stream.extend_from_slice(b"reset refs/heads/");
            stream.extend_from_slice(&bookmark.name);
            stream.extend_from_slice(format!("\nfrom :{mark}\n\n").as_bytes());
        }
    }
    for tag in &view.tags {
        if let Some(mark) = marks.get(&tag.target) {
            stream.extend_from_slice(b"reset refs/tags/");
            stream.extend_from_slice(&tag.name);
            stream.extend_from_slice(format!("\nfrom :{mark}\n\n").as_bytes());
        }
    }
    git_dir_command(
        &["fast-import", "--quiet", "--force"],
        &mirror,
        Some(&stream),
    )?;
    sync_mirror_refs(&mirror, &view)?;
    Ok(())
}

fn sync_mirror_refs(mirror: &Path, view: &crate::object::view::View) -> Result<()> {
    let output = git_dir_command(&["for-each-ref", "--format=%(refname)"], mirror, None)?;
    let text = String::from_utf8_lossy(&output);
    for line in text.lines() {
        let name = line.trim();
        if let Some(tag) = name.strip_prefix("refs/tags/") {
            if ops::find_tag(view, tag.as_bytes()).is_none() {
                let _ = git_dir_command(&["update-ref", "-d", name], mirror, None);
            }
        } else if let Some(bookmark) = name.strip_prefix("refs/heads/") {
            if ops::find_bookmark(view, bookmark.as_bytes()).is_none() {
                let _ = git_dir_command(&["update-ref", "-d", name], mirror, None);
            }
        }
    }
    Ok(())
}

fn format_tz(minutes: i16) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let value = minutes.abs();
    format!("{sign}{:02}{:02}", value / 60, value % 60)
}

pub fn fetch(root: &Path, remote: &str) -> i32 {
    let mirror = mirror_dir(root);
    if !mirror.is_dir() {
        std::fs::create_dir_all(&mirror).ok();
        let _ = run_git(
            &["init", "--bare", mirror.to_str().unwrap_or("")],
            None,
            None,
        );
    }
    let remote_name = if remote.is_empty() { "origin" } else { remote };
    if run_git(
        &[
            "--git-dir",
            mirror.to_str().unwrap_or(""),
            "config",
            "remote.real.url",
        ],
        None,
        None,
    )
    .is_err()
    {
        let _ = remote_name;
    }
    match git_dir_command(&["fetch", "--prune", remote_name], &mirror, None) {
        Ok(_) => import(root),
        Err(_) => 1,
    }
}

pub fn push(root: &Path, remote: &str, bookmark: &str) -> i32 {
    if export(root) != 0 {
        return 1;
    }
    let mirror = mirror_dir(root);
    let status = run_git(
        &[
            "--git-dir",
            mirror.to_str().unwrap_or(""),
            "push",
            remote,
            &format!("refs/heads/{bookmark}:refs/heads/{bookmark}"),
        ],
        None,
        None,
    );
    if status.is_err() {
        return 1;
    }
    0
}

pub struct MirrorOptions {
    pub force: bool,
    pub prune: bool,
    pub dry_run: bool,
}

pub fn mirror_push(root: &Path, remote: &str, options: &MirrorOptions) -> i32 {
    if export(root) != 0 {
        return 1;
    }
    let mirror = mirror_dir(root);
    let mut arguments = vec!["--git-dir", mirror.to_str().unwrap_or(""), "push"];
    if options.prune {
        arguments.push("--mirror");
        arguments.push("--prune");
    }
    if options.force {
        arguments.push("--force");
    }
    if options.dry_run {
        arguments.push("--dry-run");
    }
    arguments.push(remote);
    if !options.prune {
        arguments.push("refs/heads/*:refs/heads/*");
        arguments.push("refs/tags/*:refs/tags/*");
    }
    if run_git(&arguments, None, None).is_err() {
        return 1;
    }
    0
}

pub fn mirror_tag(root: &Path, remote: &str, tag: &str, options: &MirrorOptions) -> i32 {
    if export(root) != 0 {
        return 1;
    }
    let mirror = mirror_dir(root);
    let mut arguments = vec!["--git-dir", mirror.to_str().unwrap_or(""), "push"];
    if options.force {
        arguments.push("--force");
    }
    if options.dry_run {
        arguments.push("--dry-run");
    }
    let reference = format!("refs/tags/{tag}:refs/tags/{tag}");
    arguments.push(remote);
    arguments.push(&reference);
    if run_git(&arguments, None, None).is_err() {
        return 1;
    }
    0
}

pub fn mirror_remote(root: &Path, sub: &str, name: &str, url: &str) -> i32 {
    let mirror = mirror_dir(root);
    if !mirror.is_dir() {
        std::fs::create_dir_all(&mirror).ok();
        let _ = run_git(
            &["init", "--bare", mirror.to_str().unwrap_or("")],
            None,
            None,
        );
    }
    let result = match sub {
        "add" => git_dir_command(&["remote", "add", name, url], &mirror, None),
        "remove" | "rm" => git_dir_command(&["remote", "remove", name], &mirror, None),
        _ => Ok(Vec::new()),
    };
    if result.is_err() { 1 } else { 0 }
}

pub fn mirror_remote_list(root: &Path) -> Vec<String> {
    let mirror = mirror_dir(root);
    git_dir_command(&["remote"], &mirror, None)
        .map(|data| {
            String::from_utf8_lossy(&data)
                .lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn mirror_remote_url(root: &Path, name: &str) -> String {
    let mirror = mirror_dir(root);
    git_dir_command(&["remote", "get-url", name], &mirror, None)
        .map(|data| String::from_utf8_lossy(&data).trim().to_string())
        .unwrap_or_default()
}

pub fn read_lazy_blob(_root: &Path, _id: Id) -> Option<Vec<u8>> {
    None
}
