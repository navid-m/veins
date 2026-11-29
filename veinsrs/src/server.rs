use std::path::{Path, PathBuf};

use crate::crypto;
use crate::error::Result;
use crate::object::blob::{self, BlobForm};
use crate::object::conflict;
use crate::object::id::{Id, object_id};
use crate::object::tree::{self, KIND_SUBTREE};
use crate::object::view::{Bookmark, TagRef};
use crate::object::{TYPE_BLOB, TYPE_CHUNK, TYPE_COMMIT, TYPE_CONFLICT, TYPE_TREE};
use crate::protocol::messages::{self, RefInfo};
use crate::protocol::wire::{self, Stream};
use crate::store::Txn;
use crate::store::graph;
use crate::store::ops;
use crate::store::reader::Store;
use crate::store::writer::Writer;

const MAX_CHUNKS: usize = 4096;

struct Session {
    stream: Stream,
    repo: PathBuf,
    store: Store,
    access: crypto::Access,
    hello_repo: String,
    client_nonce: Vec<u8>,
    server_nonce: Vec<u8>,
    version: u16,
    authed: bool,
    role: u8,
    public_key: Option<crypto::PublicKey>,
    fingerprint: Vec<u8>,
    haves: Vec<Id>,
}

fn deny(session: &mut Session, request_id: u32, write: bool) -> bool {
    let role = session.role;
    if write {
        if role == 2 {
            return false;
        }
        let code = if session.authed {
            wire::error_code::FORBIDDEN
        } else {
            wire::error_code::UNAUTHENTICATED
        };
        session
            .stream
            .write_error(request_id, code, "permission denied");
        return true;
    }
    if role == 1 || role == 2 {
        return false;
    }
    let code = if session.authed {
        wire::error_code::FORBIDDEN
    } else {
        wire::error_code::UNAUTHENTICATED
    };
    session
        .stream
        .write_error(request_id, code, "permission denied");
    true
}

fn change_id(store: &mut Store, id: Id) -> String {
    graph::load_commit(store, id)
        .ok()
        .flatten()
        .map(|commit| String::from_utf8_lossy(&commit.change_id).into_owned())
        .unwrap_or_default()
}

fn send_record(
    stream: &mut Stream,
    request_id: u32,
    hasher: &mut blake3::Hasher,
    id: Id,
    kind: u8,
    body: &[u8],
) -> bool {
    let record = wire::make_record(id, kind, body);
    hasher.update(&record);
    stream.write_frame(wire::kind::RECORDS, request_id, &record)
}

fn send_end(stream: &mut Stream, request_id: u32, hasher: &blake3::Hasher) -> bool {
    let digest = hasher.finalize();
    stream.write_frame(wire::kind::END, request_id, digest.as_bytes())
}

fn send_tree(
    session: &mut Session,
    request_id: u32,
    hasher: &mut blake3::Hasher,
    id: Id,
    seen: &mut std::collections::HashSet<Id>,
) -> Result<()> {
    if !seen.insert(id) {
        return Ok(());
    }
    let Some(body) = session.store.body(id, TYPE_TREE)? else {
        return Err(crate::error::Error::new("missing tree"));
    };
    if !send_record(
        &mut session.stream,
        request_id,
        hasher,
        id,
        TYPE_TREE,
        &body,
    ) {
        return Err(crate::error::Error::new("write failed"));
    }
    let tree = tree::decode(&body)?;
    for entry in tree.entries {
        match entry.kind {
            KIND_SUBTREE => send_tree(session, request_id, hasher, entry.target, seen)?,
            tree::KIND_CONFLICT => send_object(
                session,
                request_id,
                hasher,
                entry.target,
                TYPE_CONFLICT,
                seen,
            )?,
            tree::KIND_SUBMODULE => {}
            _ => send_object(session, request_id, hasher, entry.target, TYPE_BLOB, seen)?,
        }
    }
    Ok(())
}

fn send_object(
    session: &mut Session,
    request_id: u32,
    hasher: &mut blake3::Hasher,
    id: Id,
    kind: u8,
    seen: &mut std::collections::HashSet<Id>,
) -> Result<()> {
    if !seen.insert(id) {
        return Ok(());
    }
    let Some(body) = session.store.body(id, kind)? else {
        return Err(crate::error::Error::new("missing object"));
    };
    if !send_record(&mut session.stream, request_id, hasher, id, kind, &body) {
        return Err(crate::error::Error::new("write failed"));
    }
    if kind == TYPE_BLOB {
        let blob = blob::decode(&body)?;
        match blob.form {
            BlobForm::Leaf => {
                for entry in blob.entries {
                    if seen.insert(entry.id)
                        && let Some(chunk) = session.store.body(entry.id, TYPE_CHUNK)?
                        && !send_record(
                            &mut session.stream,
                            request_id,
                            hasher,
                            entry.id,
                            TYPE_CHUNK,
                            &chunk,
                        )
                    {
                        return Err(crate::error::Error::new("write failed"));
                    }
                }
            }
            BlobForm::Interior => {
                for entry in blob.entries {
                    send_object(session, request_id, hasher, entry.id, TYPE_BLOB, seen)?;
                }
            }
            BlobForm::Inline => {}
        }
    } else if kind == TYPE_CONFLICT {
        let value = conflict::decode(&body)?;
        for item in value.adds.iter().chain(value.removes.iter()) {
            let Some(target) = item.target else {
                continue;
            };
            let child = match item.kind {
                4 => TYPE_TREE,
                6 => TYPE_CONFLICT,
                0 | 5 => continue,
                _ => TYPE_BLOB,
            };
            if child == TYPE_TREE {
                send_tree(session, request_id, hasher, target, seen)?;
            } else {
                send_object(session, request_id, hasher, target, child, seen)?;
            }
        }
    }
    Ok(())
}

fn handle_hello(session: &mut Session, frame: &wire::Frame) -> bool {
    let Some(hello) = messages::decode_hello(&frame.payload) else {
        session
            .stream
            .write_error(frame.request_id, wire::error_code::BAD_FRAME, "bad HELLO");
        return false;
    };
    if hello.min_version > messages::PROTOCOL_VERSION
        || hello.max_version < messages::PROTOCOL_VERSION
    {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::UNSUPPORTED_VERSION,
            "no common version",
        );
        return false;
    }
    session.hello_repo = hello.repo;
    session.client_nonce = hello.client_nonce;
    if !session.repo.join(".veins").join("format").is_file() {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::NOT_FOUND,
            "repository not found",
        );
        return false;
    }
    session.access = crypto::load_access(&session.repo);
    session.role = crypto::role_for(&session.access, None);
    if !session.access.valid {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::INTERNAL,
            "invalid access file",
        );
        return false;
    }
    session.store = match Store::open(&session.repo) {
        Ok(store) => store,
        Err(_) => {
            session.stream.write_error(
                frame.request_id,
                wire::error_code::INTERNAL,
                "cannot open store",
            );
            return false;
        }
    };
    let nonce = crypto::secure_random(32);
    if nonce.len() != 32 {
        return false;
    }
    session.server_nonce = nonce.clone();
    let hello_ok = messages::HelloOk {
        version: messages::PROTOCOL_VERSION,
        capabilities: vec![
            "zstd-records".to_string(),
            "lazy-chunks".to_string(),
            "push".to_string(),
            "auth-ed25519".to_string(),
        ],
        server_nonce: session.server_nonce.clone(),
        auth_required: u8::from(!session.access.anonymous_read),
    };
    session.stream.write_frame(
        wire::kind::HELLO_OK,
        frame.request_id,
        &messages::encode_hello_ok(&hello_ok),
    )
}

fn handle_auth(session: &mut Session, frame: &wire::Frame) -> bool {
    let Some(auth) = messages::decode_auth(&frame.payload) else {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::AUTH_FAILED,
            "authentication failed",
        );
        return true;
    };
    let public_key = if auth.public_key.len() == 32 {
        let mut value = [0u8; 32];
        value.copy_from_slice(&auth.public_key);
        Some(value)
    } else {
        None
    };
    let role = crypto::role_for(&session.access, public_key.as_ref());
    let message = messages::auth_message(
        session.version,
        &session.hello_repo,
        &session.server_nonce,
        &session.client_nonce,
        &[],
    );
    let valid = role != 255
        && public_key.is_some_and(|key| crypto::ed25519_verify(&key, &message, &auth.signature));
    if !valid {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::AUTH_FAILED,
            "authentication failed",
        );
        return true;
    }
    let public_key = public_key.unwrap();
    session.authed = true;
    session.role = role;
    session.public_key = Some(public_key);
    session.fingerprint = crypto::key_fingerprint_bytes(&public_key).to_vec();
    let ok = messages::AuthOk {
        role,
        fingerprint: session.fingerprint.clone(),
    };
    session.stream.write_frame(
        wire::kind::AUTH_OK,
        frame.request_id,
        &messages::encode_auth_ok(&ok),
    )
}

fn handle_list_refs(session: &mut Session, frame: &wire::Frame) -> Result<bool> {
    if deny(session, frame.request_id, false) {
        return Ok(true);
    }
    let view = ops::current_view(&session.repo, &mut session.store)?.unwrap_or_default();
    let mut refs = Vec::new();
    for bookmark in &view.bookmarks {
        if bookmark.targets.adds.len() != 1 {
            continue;
        }
        let Some(target) = bookmark.targets.adds[0] else {
            continue;
        };
        refs.push(RefInfo {
            name: String::from_utf8_lossy(&bookmark.name).into_owned(),
            target,
            change_id: change_id(&mut session.store, target),
            kind: 0,
        });
    }
    for tag in &view.tags {
        refs.push(RefInfo {
            name: String::from_utf8_lossy(&tag.name).into_owned(),
            target: tag.target,
            change_id: change_id(&mut session.store, tag.target),
            kind: 1,
        });
    }
    Ok(session.stream.write_frame(
        wire::kind::REFS,
        frame.request_id,
        &messages::encode_refs(&refs),
    ))
}

fn handle_fetch(session: &mut Session, frame: &wire::Frame) -> Result<bool> {
    if deny(session, frame.request_id, false) {
        return Ok(true);
    }
    let Some(wants) = messages::decode_ids(&frame.payload, 1_000_000) else {
        session
            .stream
            .write_error(frame.request_id, wire::error_code::BAD_FRAME, "bad wants");
        return Ok(true);
    };
    let commits = graph::collect_commits(&mut session.store, &wants)?;
    let mut exclude = std::collections::HashSet::new();
    for have in &session.haves {
        for id in graph::collect_commits(&mut session.store, &[*have])? {
            exclude.insert(id);
        }
    }
    let mut hasher = blake3::Hasher::new();
    let mut seen = std::collections::HashSet::new();
    for id in commits {
        if exclude.contains(&id) {
            continue;
        }
        let Some(commit) = graph::load_commit(&mut session.store, id)? else {
            continue;
        };
        let body = crate::object::commit::encode(&commit);
        if !send_record(
            &mut session.stream,
            frame.request_id,
            &mut hasher,
            id,
            TYPE_COMMIT,
            &body,
        ) {
            return Ok(false);
        }
        send_tree(
            session,
            frame.request_id,
            &mut hasher,
            commit.root_tree,
            &mut seen,
        )?;
    }
    send_end(&mut session.stream, frame.request_id, &hasher);
    Ok(true)
}

fn handle_get_chunks(session: &mut Session, frame: &wire::Frame) -> Result<bool> {
    if deny(session, frame.request_id, false) {
        return Ok(true);
    }
    let Some(ids) = messages::decode_ids(&frame.payload, MAX_CHUNKS) else {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::BAD_FRAME,
            "bad chunk list",
        );
        return Ok(true);
    };
    let mut hasher = blake3::Hasher::new();
    for id in ids {
        let Some(body) = session.store.body(id, TYPE_CHUNK)? else {
            session.stream.write_error(
                frame.request_id,
                wire::error_code::NOT_FOUND,
                "chunk not found",
            );
            return Ok(true);
        };
        if !send_record(
            &mut session.stream,
            frame.request_id,
            &mut hasher,
            id,
            TYPE_CHUNK,
            &body,
        ) {
            return Ok(false);
        }
    }
    send_end(&mut session.stream, frame.request_id, &hasher);
    Ok(true)
}

fn handle_negotiate(session: &mut Session, frame: &wire::Frame) -> Result<bool> {
    if deny(session, frame.request_id, false) {
        return Ok(true);
    }
    let Some(negotiate) = messages::decode_negotiate(&frame.payload) else {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::BAD_FRAME,
            "bad NEGOTIATE",
        );
        return Ok(true);
    };
    session.haves = negotiate.haves.clone();
    let mut known = Vec::with_capacity(negotiate.haves.len());
    let mut any = false;
    for id in negotiate.haves {
        let found = session.store.contains(id);
        known.push(u8::from(found));
        any |= found;
    }
    let enough = u8::from(session.haves.is_empty() || any);
    Ok(session.stream.write_frame(
        wire::kind::NEGOTIATE_OK,
        frame.request_id,
        &messages::encode_negotiate_ok(&known, enough),
    ))
}

fn handle_have_query(session: &mut Session, frame: &wire::Frame) -> Result<bool> {
    if deny(session, frame.request_id, true) {
        return Ok(true);
    }
    let Some(ids) = messages::decode_ids(&frame.payload, 1_000_000) else {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::BAD_FRAME,
            "bad HAVE_QUERY",
        );
        return Ok(true);
    };
    let mut bits = Vec::with_capacity(ids.len());
    for id in ids {
        bits.push(u8::from(session.store.contains(id)));
    }
    Ok(session.stream.write_frame(
        wire::kind::HAVE_BITMAP,
        frame.request_id,
        &messages::encode_bitmap(&bits),
    ))
}

fn handle_put_records(session: &mut Session, frame: &wire::Frame) -> Result<bool> {
    if deny(session, frame.request_id, true) {
        return Ok(true);
    }
    let mut writer = Writer::default();
    let mut hasher = blake3::Hasher::new();
    loop {
        let Some(incoming) = session.stream.read_frame() else {
            return Ok(false);
        };
        if incoming.kind == wire::kind::END {
            if incoming.payload.as_slice() != hasher.finalize().as_bytes() {
                session.stream.write_error(
                    frame.request_id,
                    wire::error_code::HASH_MISMATCH,
                    "transfer checksum mismatch",
                );
            }
            break;
        }
        if incoming.kind != wire::kind::RECORDS {
            return Ok(false);
        }
        hasher.update(&incoming.payload);
        let Some(record) = wire::parse_record(&incoming.payload) else {
            session
                .stream
                .write_error(frame.request_id, wire::error_code::BAD_FRAME, "bad record");
            return Ok(true);
        };
        if object_id(record.kind, &record.body) != record.id {
            session.stream.write_error(
                frame.request_id,
                wire::error_code::HASH_MISMATCH,
                "record hash mismatch",
            );
            return Ok(true);
        }
        writer.add_known(record.kind, record.id, record.body);
    }
    if writer.finish(&session.repo) != 0 {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::INTERNAL,
            "pack write failed",
        );
        return Ok(true);
    }
    session.store.refresh()?;
    Ok(session
        .stream
        .write_frame(wire::kind::END, frame.request_id, &[]))
}

fn ref_matches(view: &crate::object::view::View, name: &str, expected: Option<Id>) -> bool {
    let current = if let Some(tag) = name.strip_prefix("refs/tags/") {
        ops::find_tag(view, tag.as_bytes()).map(|index| view.tags[index].target)
    } else {
        ops::find_bookmark(view, name.as_bytes())
            .and_then(|index| {
                view.bookmarks[index]
                    .targets
                    .adds
                    .first()
                    .copied()
                    .flatten()
            })
            .or_else(|| ops::find_tag(view, name.as_bytes()).map(|index| view.tags[index].target))
    };
    match expected {
        None => current.is_none(),
        Some(expected) => current == Some(expected),
    }
}

fn apply_ref(view: &mut crate::object::view::View, name: &str, target: Option<Id>) {
    if let Some(tag) = name.strip_prefix("refs/tags/") {
        match (ops::find_tag(view, tag.as_bytes()), target) {
            (Some(index), Some(target)) => view.tags[index].target = target,
            (Some(index), None) => {
                view.tags.remove(index);
            }
            (None, Some(target)) => view.tags.push(TagRef {
                name: tag.as_bytes().to_vec(),
                target,
            }),
            (None, None) => {}
        }
        return;
    }
    if let Some(target) = target {
        if let Some(index) = ops::find_bookmark(view, name.as_bytes()) {
            view.bookmarks[index].targets.adds = vec![Some(target)];
            view.bookmarks[index].targets.removes.clear();
        } else if let Some(index) = ops::find_tag(view, name.as_bytes()) {
            view.tags[index].target = target;
        } else {
            view.bookmarks.push(Bookmark {
                name: name.as_bytes().to_vec(),
                targets: crate::object::view::TargetSet {
                    adds: vec![Some(target)],
                    removes: Vec::new(),
                },
            });
        }
    } else {
        if let Some(index) = ops::find_bookmark(view, name.as_bytes()) {
            view.bookmarks.remove(index);
        }
        if let Some(index) = ops::find_tag(view, name.as_bytes()) {
            view.tags.remove(index);
        }
    }
}

fn valid_ref_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > crate::object::MAX_NAME_LEN
        || matches!(name, "@" | "." | "..")
    {
        return false;
    }
    if matches!(name.as_bytes()[0], b'-' | b'/')
        || matches!(name.as_bytes()[name.len() - 1], b'/' | b'.')
    {
        return false;
    }
    if name.contains("..") || name.contains("@{") || name.contains("//") || name.ends_with(".lock")
    {
        return false;
    }
    name.bytes().all(|byte| {
        byte >= 32
            && byte != 127
            && byte != b' '
            && !matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    })
}

fn handle_update_refs(session: &mut Session, frame: &wire::Frame) -> Result<bool> {
    if deny(session, frame.request_id, true) {
        return Ok(true);
    }
    let Some(updates) = messages::decode_update_refs(&frame.payload) else {
        session.stream.write_error(
            frame.request_id,
            wire::error_code::BAD_FRAME,
            "bad UPDATE_REFS",
        );
        return Ok(true);
    };
    let mut txn = Txn::begin(&session.repo, &mut session.store)?;
    for update in &updates {
        let ref_name = update
            .name
            .strip_prefix("refs/tags/")
            .unwrap_or(&update.name);
        if update.target.is_some() && !valid_ref_name(ref_name) {
            session.stream.write_error(
                frame.request_id,
                wire::error_code::REJECTED,
                "invalid ref name",
            );
            return Ok(true);
        }
        if !ref_matches(txn.view(), &update.name, update.expected) {
            session.stream.write_error(
                frame.request_id,
                wire::error_code::REF_CONFLICT,
                "ref changed",
            );
            return Ok(true);
        }
    }
    for update in &updates {
        apply_ref(txn.view_mut(), &update.name, update.target);
    }
    ops::rebuild_heads(txn.view_mut());
    txn.finish("remote push")?;
    session.store.refresh()?;
    Ok(session
        .stream
        .write_simple(wire::kind::UPDATE_REFS_OK, frame.request_id))
}

fn dispatch(session: &mut Session, frame: &wire::Frame) -> Result<bool> {
    match frame.kind {
        wire::kind::HELLO => Ok(handle_hello(session, frame)),
        wire::kind::AUTH => Ok(handle_auth(session, frame)),
        wire::kind::WHOAMI => {
            let mut payload = Vec::new();
            payload.push(session.role);
            crate::encoding::Writer::varint_into(&mut payload, session.fingerprint.len() as u64);
            payload.extend_from_slice(&session.fingerprint);
            Ok(session
                .stream
                .write_frame(wire::kind::WHOAMI_OK, frame.request_id, &payload))
        }
        wire::kind::LIST_REFS => handle_list_refs(session, frame),
        wire::kind::NEGOTIATE => handle_negotiate(session, frame),
        wire::kind::FETCH_SKELETON => handle_fetch(session, frame),
        wire::kind::GET_CHUNKS => handle_get_chunks(session, frame),
        wire::kind::HAVE_QUERY => handle_have_query(session, frame),
        wire::kind::PUT_RECORDS => handle_put_records(session, frame),
        wire::kind::UPDATE_REFS => handle_update_refs(session, frame),
        _ => {
            session.stream.write_error(
                frame.request_id,
                wire::error_code::BAD_FRAME,
                "unknown request",
            );
            Ok(true)
        }
    }
}

pub fn serve_stdio(repo: &Path, _quota: u64) -> Result<()> {
    let mut session = Session {
        stream: Stream::stdio(),
        repo: repo.to_path_buf(),
        store: Store::open(repo)?,
        access: crypto::empty_access(),
        hello_repo: String::new(),
        client_nonce: Vec::new(),
        server_nonce: Vec::new(),
        version: messages::PROTOCOL_VERSION,
        authed: false,
        role: 0,
        public_key: None,
        fingerprint: Vec::new(),
        haves: Vec::new(),
    };
    loop {
        let Some(frame) = session.stream.read_frame() else {
            break;
        };
        match dispatch(&mut session, &frame) {
            Ok(true) => {}
            Ok(false) | Err(_) => break,
        }
    }
    Ok(())
}
