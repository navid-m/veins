use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use std::io::Write;

use crate::error::{Error, Result};
use crate::object::commit::Sig;
use crate::object::id::Id;
use crate::store::layout;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    Commit = 1,
    Tree = 2,
    Blob = 3,
    Tag = 4,
}

pub const KIND_NONE: u8 = 0;
pub const KIND_COMMIT: u8 = 1;
pub const KIND_TREE: u8 = 2;
pub const KIND_BLOB: u8 = 3;
pub const KIND_TAG: u8 = 4;
pub const KIND_OFS_DELTA: u8 = 6;
pub const KIND_REF_DELTA: u8 = 7;

pub const MAX_GIT_OBJECT_BODY: usize = 1 << 30;
pub const MAX_GIT_PACK_BYTES: u64 = 8 << 30;
pub const MAX_GIT_DELTA_DEPTH: usize = 128;
pub const MAX_TREE_DEPTH: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Oid(pub [u8; 20]);

impl Oid {
    pub fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 40 {
            return None;
        }
        let mut value = [0u8; 20];
        let bytes = text.as_bytes();
        for index in 0..20 {
            let high = hex_value(bytes[index * 2])?;
            let low = hex_value(bytes[index * 2 + 1])?;
            value[index] = (high << 4) | low;
        }
        Some(Self(value))
    }

    pub fn hex(self) -> String {
        pub const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut output = String::with_capacity(40);
        for byte in self.0 {
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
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

pub fn sha1(data: &[u8]) -> Oid {
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, data);
    let mut out = [0u8; 20];
    out.copy_from_slice(digest.as_ref());
    Oid(out)
}

pub fn kind_name(kind: u8) -> &'static str {
    match kind {
        KIND_COMMIT => "commit",
        KIND_TREE => "tree",
        KIND_BLOB => "blob",
        KIND_TAG => "tag",
        _ => "unknown",
    }
}

pub fn kind_from_name(name: &[u8]) -> u8 {
    match name {
        b"commit" => KIND_COMMIT,
        b"tree" => KIND_TREE,
        b"blob" => KIND_BLOB,
        b"tag" => KIND_TAG,
        _ => KIND_NONE,
    }
}

pub fn object_hash(kind: u8, body: &[u8]) -> Option<Oid> {
    let name = kind_name(kind);
    if name == "unknown" {
        return None;
    }
    let mut data = Vec::with_capacity(name.len() + 24 + body.len());
    data.extend_from_slice(name.as_bytes());
    data.push(b' ');
    data.extend_from_slice(body.len().to_string().as_bytes());
    data.push(0);
    data.extend_from_slice(body);
    Some(sha1(&data))
}

#[derive(Clone)]
pub struct Object {
    pub kind: u8,
    pub body: Vec<u8>,
}

pub struct Pack {
    pub data: Vec<u8>,
    pub oids: Vec<Oid>,
    pub offsets: Vec<u64>,
}

pub struct Repo {
    pub git_dir: PathBuf,
    pub packs: Vec<Pack>,
}

#[derive(Clone)]
pub struct Ref {
    pub name: String,
    pub oid: Oid,
}

#[derive(Default)]
pub struct RefSet {
    pub branches: Vec<Ref>,
    pub tags: Vec<Ref>,
    pub remotes: Vec<Ref>,
    pub head: Option<Oid>,
}

pub struct RawTreeEntry {
    pub mode: String,
    pub name: Vec<u8>,
    pub oid: Oid,
}

pub struct ParsedTree {
    pub entries: Vec<RawTreeEntry>,
    pub canonical: bool,
}

pub struct ParsedTag {
    pub target: Oid,
    pub target_kind: u8,
}

pub struct ParsedCommit {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub author: Sig,
    pub committer: Sig,
    pub message: Vec<u8>,
    pub extras: Vec<(Vec<u8>, Vec<u8>)>,
    pub change_id: Option<[u8; 16]>,
    pub canonical: bool,
}

impl Default for ParsedCommit {
    fn default() -> Self {
        Self {
            tree: Oid([0; 20]),
            parents: Vec::new(),
            author: Sig::default(),
            committer: Sig::default(),
            message: Vec::new(),
            extras: Vec::new(),
            change_id: None,
            canonical: true,
        }
    }
}

fn inflate(data: &[u8], expected: Option<usize>, max_output: usize) -> Option<Vec<u8>> {
    let limit = expected.unwrap_or(max_output).min(max_output);
    if limit > MAX_GIT_OBJECT_BODY {
        return None;
    }
    let mut decoder = ZlibDecoder::new(data);
    let mut out = Vec::with_capacity(limit.min(4096));
    let mut chunk = [0u8; 8192];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                if out.len().saturating_add(count) > limit {
                    return None;
                }
                out.extend_from_slice(&chunk[..count]);
            }
            Err(_) => return None,
        }
    }
    if let Some(expected) = expected
        && out.len() != expected
    {
        return None;
    }
    Some(out)
}

fn be32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn be64(data: &[u8], offset: usize) -> Option<u64> {
    let high = u64::from(be32(data, offset)?);
    let low = u64::from(be32(data, offset + 4)?);
    Some((high << 32) | low)
}

struct Varint {
    value: u64,
    next: usize,
}

fn read_be_varint(data: &[u8], start: usize) -> Option<Varint> {
    let c0 = *data.get(start)?;
    let mut value = u64::from(c0 & 0x0f);
    let mut shift = 4u32;
    let mut pos = start + 1;
    let mut more = (c0 & 0x80) != 0;
    while more {
        if pos >= data.len() || shift >= 64 {
            return None;
        }
        let c = data[pos];
        pos += 1;
        if shift == 63 && (c & 0x7f) > 1 {
            return None;
        }
        value |= u64::from(c & 0x7f) << shift;
        shift += 7;
        more = (c & 0x80) != 0;
    }
    Some(Varint { value, next: pos })
}

fn read_delta_varint(data: &[u8], start: usize) -> Option<Varint> {
    let mut value = 0u64;
    let mut shift = 0u32;
    let mut pos = start;
    loop {
        let c = *data.get(pos)?;
        pos += 1;
        if shift > 63 {
            return None;
        }
        value |= u64::from(c & 0x7f) << shift;
        shift += 7;
        if (c & 0x80) == 0 {
            return Some(Varint { value, next: pos });
        }
    }
}

fn apply_delta(base: &[u8], delta: &[u8]) -> Option<Vec<u8>> {
    let src_size = read_delta_varint(delta, 0)?;
    if src_size.value != base.len() as u64 {
        return None;
    }
    let dst_size = read_delta_varint(delta, src_size.next)?;
    if dst_size.value > MAX_GIT_OBJECT_BODY as u64 {
        return None;
    }
    let cap = usize::try_from(dst_size.value).ok()?;
    let mut out = vec![0u8; cap];
    let mut written = 0usize;
    let mut pos = dst_size.next;
    while pos < delta.len() {
        let op = delta[pos];
        pos += 1;
        if (op & 0x80) != 0 {
            let mut offset = 0u64;
            let mut size = 0u64;
            for bit in 0..4 {
                if (op & (1u8 << bit)) != 0 {
                    offset |= u64::from(*delta.get(pos)?) << (8 * bit);
                    pos += 1;
                }
            }
            for bit in 0..3 {
                if (op & (1u8 << (4 + bit))) != 0 {
                    size |= u64::from(*delta.get(pos)?) << (8 * bit);
                    pos += 1;
                }
            }
            if size == 0 {
                size = 65536;
            }
            let offset = usize::try_from(offset).ok()?;
            let size = usize::try_from(size).ok()?;
            if offset > base.len() || size > base.len() - offset || size > cap - written {
                return None;
            }
            out[written..written + size].copy_from_slice(&base[offset..offset + size]);
            written += size;
        } else {
            if op == 0 {
                return None;
            }
            let size = usize::from(op);
            if pos + size > delta.len() || size > cap - written {
                return None;
            }
            out[written..written + size].copy_from_slice(&delta[pos..pos + size]);
            pos += size;
            written += size;
        }
    }
    if written != cap {
        return None;
    }
    Some(out)
}

fn parse_idx(data: &[u8], pack_count: usize, pack_trailer: &Oid) -> Option<(Vec<Oid>, Vec<u64>)> {
    if data.len() < 40 {
        return None;
    }
    let trailer_off = data.len() - 20;
    let check = sha1(&data[..trailer_off]);
    if check.0[..] != data[trailer_off..] {
        return None;
    }
    if data[data.len() - 40..data.len() - 20] != pack_trailer.0[..] {
        return None;
    }
    let is_v2 = data.len() >= 4 && data[0..4] == [0xff, 0x74, 0x4f, 0x63];
    let fanout_off = if is_v2 { 8 } else { 0 };
    if is_v2 && be32(data, 4)? != 2 {
        return None;
    }
    if data.len() < fanout_off + 1024 + 40 {
        return None;
    }
    let count = be32(data, fanout_off + 255 * 4)? as usize;
    if count != pack_count {
        return None;
    }
    let names_off = fanout_off + 1024;
    let min_entry = if is_v2 { 28 } else { 24 };
    if count > (data.len() - 40 - names_off) / min_entry {
        return None;
    }
    let mut oids = vec![Oid([0; 20]); count];
    let mut offsets = vec![0u64; count];
    if is_v2 {
        let crcs_off = names_off + count * 20;
        let offs_off = crcs_off + count * 4;
        let large_off = offs_off + count * 4;
        if large_off + 40 > data.len() {
            return None;
        }
        let large_bytes = data.len() - 40 - large_off;
        if large_bytes % 8 != 0 {
            return None;
        }
        for index in 0..count {
            oids[index]
                .0
                .copy_from_slice(&data[names_off + index * 20..names_off + index * 20 + 20]);
            let raw = be32(data, offs_off + index * 4)?;
            let resolved = if (raw & 0x80000000) != 0 {
                let large_index = (raw & 0x7fffffff) as usize;
                if large_index * 8 + 8 > large_bytes {
                    return None;
                }
                be64(data, large_off + large_index * 8)?
            } else {
                u64::from(raw)
            };
            offsets[index] = resolved;
        }
    } else {
        let records_off = 1024;
        if records_off + count * 24 + 40 > data.len() {
            return None;
        }
        for index in 0..count {
            let record = records_off + index * 24;
            offsets[index] = u64::from(be32(data, record)?);
            oids[index]
                .0
                .copy_from_slice(&data[record + 4..record + 24]);
        }
    }
    Some((oids, offsets))
}

fn open_pack(pack_path: &Path, idx_path: &Path) -> Option<Pack> {
    let pdata = fs::read(pack_path).ok()?;
    if pdata.len() < 32 || pdata[0..4] != *b"PACK" {
        return None;
    }
    let version = be32(&pdata, 4)?;
    if version != 2 && version != 3 {
        return None;
    }
    let count = be32(&pdata, 8)? as usize;
    let trailer_off = pdata.len() - 20;
    let pack_trailer = sha1(&pdata[..trailer_off]);
    if pack_trailer.0[..] != pdata[trailer_off..] {
        return None;
    }
    let idata = fs::read(idx_path).ok()?;
    let (oids, offsets) = parse_idx(&idata, count, &pack_trailer)?;
    Some(Pack {
        data: pdata,
        oids,
        offsets,
    })
}

impl Repo {
    pub fn open(git_dir: &Path) -> Result<Self> {
        let mut packs = Vec::new();
        let pack_dir = git_dir.join("objects").join("pack");
        if let Ok(entries) = fs::read_dir(&pack_dir) {
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .filter(|name| name.ends_with(".idx"))
                .collect();
            names.sort();
            for name in names {
                let base = &name[..name.len() - 4];
                let pack_path = pack_dir.join(format!("{base}.pack"));
                let idx_path = pack_dir.join(&name);
                if !pack_path.is_file() {
                    continue;
                }
                let pack = open_pack(&pack_path, &idx_path)
                    .ok_or_else(|| Error::new("cannot read git pack"))?;
                packs.push(pack);
            }
        }
        Ok(Self {
            git_dir: git_dir.to_path_buf(),
            packs,
        })
    }

    fn find_oid(pack: &Pack, oid: Oid) -> Option<usize> {
        pack.oids
            .binary_search_by(|candidate| candidate.cmp(&oid))
            .ok()
    }

    fn read_at(&self, pack_index: usize, start: u64, verify: bool, depth: usize) -> Option<Object> {
        if depth > MAX_GIT_DELTA_DEPTH {
            return None;
        }
        let pack = self.packs.get(pack_index)?;
        let start = usize::try_from(start).ok()?;
        if start >= pack.data.len() {
            return None;
        }
        let c0 = pack.data[start];
        let kind = (c0 >> 4) & 7;
        let header = read_be_varint(&pack.data, start)?;
        if header.value > MAX_GIT_OBJECT_BODY as u64 {
            return None;
        }
        let size = usize::try_from(header.value).ok()?;
        let mut pos = header.next;
        let mut base_oid = None;
        let mut base_offset = None;
        if kind == KIND_OFS_DELTA {
            let mut c = *pack.data.get(pos)?;
            pos += 1;
            let mut acc = u64::from(c & 0x7f);
            let mut more = (c & 0x80) != 0;
            while more {
                c = *pack.data.get(pos)?;
                pos += 1;
                acc = ((acc + 1) << 7) | u64::from(c & 0x7f);
                more = (c & 0x80) != 0;
            }
            let start_u64 = u64::try_from(start).ok()?;
            if acc > start_u64 {
                return None;
            }
            base_offset = Some(start_u64 - acc);
        } else if kind == KIND_REF_DELTA {
            if pos + 20 > pack.data.len() {
                return None;
            }
            let mut oid = [0u8; 20];
            oid.copy_from_slice(&pack.data[pos..pos + 20]);
            base_oid = Some(Oid(oid));
            pos += 20;
        }
        let inflated = inflate(&pack.data[pos..], Some(size), MAX_GIT_OBJECT_BODY)?;
        if kind >= KIND_COMMIT && kind <= KIND_TAG {
            let object = Object {
                kind,
                body: inflated,
            };
            if verify {
                let hash = object_hash(kind, &object.body)?;
                let _ = hash;
            }
            return Some(object);
        }
        if kind != KIND_OFS_DELTA && kind != KIND_REF_DELTA {
            return None;
        }
        let base = if let Some(offset) = base_offset {
            self.read_at(pack_index, offset, verify, depth + 1)?
        } else if let Some(oid) = base_oid {
            self.read_object(oid, verify)?
        } else {
            return None;
        };
        let merged = apply_delta(&base.body, &inflated)?;
        Some(Object {
            kind: base.kind,
            body: merged,
        })
    }

    pub fn read_object(&self, oid: Oid, verify: bool) -> Option<Object> {
        for (index, pack) in self.packs.iter().enumerate() {
            if let Some(position) = Self::find_oid(pack, oid) {
                let object = self.read_at(index, pack.offsets[position], verify, 0)?;
                if verify {
                    let hash = object_hash(object.kind, &object.body)?;
                    if hash != oid {
                        return None;
                    }
                }
                return Some(object);
            }
        }
        self.read_loose(oid, verify)
    }

    fn read_loose(&self, oid: Oid, verify: bool) -> Option<Object> {
        let hex = oid.hex();
        let path = self.git_dir.join("objects").join(&hex[..2]).join(&hex[2..]);
        let compressed = fs::read(path).ok()?;
        let data = inflate(&compressed, None, MAX_GIT_OBJECT_BODY)?;
        let space = data.iter().position(|byte| *byte == b' ')?;
        let nul = data.iter().position(|byte| *byte == 0)?;
        if space == 0 || nul <= space {
            return None;
        }
        let kind = kind_from_name(&data[..space]);
        if kind == KIND_NONE {
            return None;
        }
        let declared: usize = std::str::from_utf8(&data[space + 1..nul])
            .ok()?
            .parse()
            .ok()?;
        let body = data[nul + 1..].to_vec();
        if body.len() != declared {
            return None;
        }
        if verify {
            let hash = object_hash(kind, &body)?;
            if hash != oid {
                return None;
            }
        }
        Some(Object { kind, body })
    }
}

pub fn read_refs(git_dir: &Path) -> RefSet {
    let mut refs = RefSet::default();
    read_packed_refs(git_dir, &mut refs.branches, &mut refs.tags);
    read_ref_dir(
        &git_dir.join("refs").join("heads"),
        "",
        &mut refs.branches,
        0,
    );
    read_ref_dir(&git_dir.join("refs").join("tags"), "", &mut refs.tags, 0);
    read_ref_dir(
        &git_dir.join("refs").join("remotes"),
        "",
        &mut refs.remotes,
        0,
    );
    refs.head = resolve_head(git_dir, &refs.branches, &refs.tags);
    refs
}

fn trim_line(text: &[u8]) -> Vec<u8> {
    let mut end = text.len();
    while end > 0 && (text[end - 1] == b'\n' || text[end - 1] == b'\r') {
        end -= 1;
    }
    text[..end].to_vec()
}

fn replace_ref(refs: &mut Vec<Ref>, name: String, oid: Oid) {
    if let Some(existing) = refs.iter_mut().find(|reference| reference.name == name) {
        existing.oid = oid;
        return;
    }
    refs.push(Ref { name, oid });
}

fn find_ref<'a>(refs: &'a [Ref], name: &str) -> Option<Oid> {
    refs.iter()
        .find(|reference| reference.name == name)
        .map(|reference| reference.oid)
}

fn read_packed_refs(git_dir: &Path, branches: &mut Vec<Ref>, tags: &mut Vec<Ref>) {
    let Ok(data) = fs::read(git_dir.join("packed-refs")) else {
        return;
    };
    for line in data.split(|byte| *byte == b'\n') {
        if line.is_empty() || line[0] == b'#' || line[0] == b'^' {
            continue;
        }
        let Some(space) = line.iter().position(|byte| *byte == b' ') else {
            continue;
        };
        if space == 0 {
            continue;
        }
        let Some(oid) = Oid::from_hex(&String::from_utf8_lossy(&line[..space])) else {
            continue;
        };
        let name = String::from_utf8_lossy(&line[space + 1..]).into_owned();
        if let Some(short) = name.strip_prefix("refs/heads/") {
            replace_ref(branches, short.to_string(), oid);
        } else if let Some(short) = name.strip_prefix("refs/tags/") {
            replace_ref(tags, short.to_string(), oid);
        }
    }
}

fn read_ref_dir(base: &Path, prefix: &str, refs: &mut Vec<Ref>, depth: usize) {
    if depth > 64 {
        return;
    }
    let directory = if prefix.is_empty() {
        base.to_path_buf()
    } else {
        base.join(prefix)
    };
    let Ok(entries) = fs::read_dir(&directory) else {
        return;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .collect();
    names.sort();
    for name in names {
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let path = base.join(&relative);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            read_ref_dir(base, &relative, refs, depth + 1);
            continue;
        }
        let Ok(content) = fs::read(&path) else {
            continue;
        };
        let line = String::from_utf8_lossy(&trim_line(&content)).into_owned();
        if let Some(oid) = Oid::from_hex(&line) {
            replace_ref(refs, relative, oid);
        }
    }
}

fn resolve_head(git_dir: &Path, branches: &[Ref], tags: &[Ref]) -> Option<Oid> {
    let data = fs::read(git_dir.join("HEAD")).ok()?;
    let line = String::from_utf8_lossy(&trim_line(&data)).into_owned();
    if let Some(name) = line.strip_prefix("ref: ") {
        if let Some(short) = name.strip_prefix("refs/heads/") {
            return find_ref(branches, short);
        }
        if let Some(short) = name.strip_prefix("refs/tags/") {
            return find_ref(tags, short);
        }
        return None;
    }
    Oid::from_hex(&line)
}

fn parse_sig(value: &[u8]) -> Option<Sig> {
    let text = String::from_utf8_lossy(value);
    let tz_space = text.rfind(' ')?;
    if tz_space == 0 {
        return None;
    }
    let sec_space = text[..tz_space].rfind(' ')?;
    let seconds = text[sec_space + 1..tz_space].parse::<i64>().ok()?;
    let tz = &text[tz_space + 1..];
    if tz.len() != 5 || (tz.as_bytes()[0] != b'+' && tz.as_bytes()[0] != b'-') {
        return None;
    }
    if !tz[1..].bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours: i16 = tz[1..3].parse().ok()?;
    let minutes: i16 = tz[3..5].parse().ok()?;
    let mut tz_min = hours * 60 + minutes;
    if tz.as_bytes()[0] == b'-' {
        tz_min = -tz_min;
    }
    let ident = &text[..sec_space];
    let lt = ident.rfind('<')?;
    let gt = ident.rfind('>')?;
    if gt <= lt {
        return None;
    }
    let mut name = &ident[..lt];
    if name.ends_with(' ') {
        name = &name[..name.len() - 1];
    }
    let email = &ident[lt + 1..gt];
    Some(Sig {
        name: name.as_bytes().to_vec(),
        email: email.as_bytes().to_vec(),
        seconds,
        tz_min,
    })
}

fn append_sig(out: &mut Vec<u8>, sig: &Sig) {
    out.extend_from_slice(&sig.name);
    out.extend_from_slice(b" <");
    out.extend_from_slice(&sig.email);
    out.extend_from_slice(b"> ");
    out.extend_from_slice(sig.seconds.to_string().as_bytes());
    out.push(b' ');
    let minutes = i64::from(sig.tz_min);
    let abs = minutes.abs();
    out.push(if minutes < 0 { b'-' } else { b'+' });
    let hours = abs / 60;
    let mins = abs % 60;
    out.push(b'0' + (hours / 10) as u8);
    out.push(b'0' + (hours % 10) as u8);
    out.push(b'0' + (mins / 10) as u8);
    out.push(b'0' + (mins % 10) as u8);
}

fn parse_change_id(value: &[u8]) -> Option<[u8; 16]> {
    if value.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    let text = std::str::from_utf8(value).ok()?;
    for index in 0..16 {
        let high = hex_value(text.as_bytes()[index * 2])?;
        let low = hex_value(text.as_bytes()[index * 2 + 1])?;
        out[index] = (high << 4) | low;
    }
    Some(out)
}

fn canonical_mode(mode: &[u8]) -> bool {
    matches!(
        mode,
        b"100644" | b"100755" | b"120000" | b"40000" | b"160000"
    )
}

pub fn parse_commit(body: &[u8]) -> Option<ParsedCommit> {
    let blank = body.windows(2).position(|window| window == b"\n\n")?;
    let mut out = ParsedCommit::default();
    out.message = body[blank + 2..].to_vec();
    let header = &body[..blank];
    let mut pos = 0usize;
    let mut last_extra: Option<usize> = None;
    let mut last_extra_start = 0usize;
    while pos < header.len() {
        let line_end = header[pos..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| pos + offset)
            .unwrap_or(header.len());
        let line = &header[pos..line_end];
        if !line.is_empty() && line[0] == b' ' {
            if let Some(index) = last_extra {
                out.extras[index].1 = header[last_extra_start..line_end].to_vec();
            } else {
                out.canonical = false;
            }
        } else {
            last_extra = None;
            if let Some(space) = line.iter().position(|byte| *byte == b' ') {
                if space == 0 {
                    out.canonical = false;
                } else {
                    let key = &line[..space];
                    let value = &line[space + 1..];
                    if key == b"tree" {
                        if let Some(oid) = Oid::from_hex(&String::from_utf8_lossy(value)) {
                            out.tree = oid;
                        } else {
                            out.canonical = false;
                        }
                    } else if key == b"parent" {
                        if let Some(oid) = Oid::from_hex(&String::from_utf8_lossy(value)) {
                            out.parents.push(oid);
                        } else {
                            out.canonical = false;
                        }
                    } else if key == b"author" {
                        if let Some(sig) = parse_sig(value) {
                            out.author = sig;
                        } else {
                            out.canonical = false;
                        }
                    } else if key == b"committer" {
                        if let Some(sig) = parse_sig(value) {
                            out.committer = sig;
                        } else {
                            out.canonical = false;
                        }
                    } else if key == b"veins-change-id" {
                        if let Some(change) = parse_change_id(value) {
                            out.change_id = Some(change);
                        } else {
                            out.canonical = false;
                        }
                    } else {
                        out.extras.push((key.to_vec(), value.to_vec()));
                        last_extra = Some(out.extras.len() - 1);
                        last_extra_start = pos + key.len() + 1;
                    }
                }
            } else {
                out.canonical = false;
            }
        }
        pos = line_end + 1;
    }
    Some(out)
}

pub fn serialize_commit(commit: &ParsedCommit) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"tree ");
    out.extend_from_slice(commit.tree.hex().as_bytes());
    out.push(b'\n');
    for parent in &commit.parents {
        out.extend_from_slice(b"parent ");
        out.extend_from_slice(parent.hex().as_bytes());
        out.push(b'\n');
    }
    out.extend_from_slice(b"author ");
    append_sig(&mut out, &commit.author);
    out.push(b'\n');
    out.extend_from_slice(b"committer ");
    append_sig(&mut out, &commit.committer);
    out.push(b'\n');
    for (key, value) in &commit.extras {
        out.extend_from_slice(key);
        out.push(b' ');
        out.extend_from_slice(value);
        out.push(b'\n');
    }
    out.push(b'\n');
    out.extend_from_slice(&commit.message);
    out
}

pub fn parse_tree(body: &[u8]) -> Option<ParsedTree> {
    let mut out = ParsedTree {
        entries: Vec::new(),
        canonical: true,
    };
    let mut pos = 0usize;
    while pos < body.len() {
        let mode_start = pos;
        while pos < body.len() && body[pos] != b' ' {
            pos += 1;
        }
        if pos >= body.len() {
            out.canonical = false;
            break;
        }
        let mode = body[mode_start..pos].to_vec();
        pos += 1;
        let name_start = pos;
        while pos < body.len() && body[pos] != 0 {
            pos += 1;
        }
        if pos >= body.len() {
            out.canonical = false;
            break;
        }
        let name = body[name_start..pos].to_vec();
        pos += 1;
        if pos + 20 > body.len() {
            out.canonical = false;
            break;
        }
        let mut oid = [0u8; 20];
        oid.copy_from_slice(&body[pos..pos + 20]);
        pos += 20;
        if !canonical_mode(&mode) {
            out.canonical = false;
        }
        out.entries.push(RawTreeEntry {
            mode: String::from_utf8_lossy(&mode).into_owned(),
            name,
            oid: Oid(oid),
        });
    }
    if pos != body.len() {
        out.canonical = false;
    }
    Some(out)
}

pub fn mode_for_kind(kind: u8) -> &'static str {
    match kind {
        crate::object::tree::KIND_EXECUTABLE => "100755",
        crate::object::tree::KIND_SYMLINK => "120000",
        crate::object::tree::KIND_SUBTREE => "40000",
        crate::object::tree::KIND_SUBMODULE => "160000",
        _ => "100644",
    }
}

pub fn mode_kind(mode: &[u8]) -> u8 {
    match mode {
        b"40000" | b"040000" => crate::object::tree::KIND_SUBTREE,
        b"120000" => crate::object::tree::KIND_SYMLINK,
        b"160000" => crate::object::tree::KIND_SUBMODULE,
        b"100755" => crate::object::tree::KIND_EXECUTABLE,
        _ => crate::object::tree::KIND_FILE,
    }
}

pub fn parse_tag(body: &[u8]) -> Option<ParsedTag> {
    let mut out = ParsedTag {
        target: Oid([0; 20]),
        target_kind: KIND_NONE,
    };
    for line in body.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            break;
        }
        let Some(space) = line.iter().position(|byte| *byte == b' ') else {
            continue;
        };
        if space == 0 {
            continue;
        }
        let key = &line[..space];
        let value = &line[space + 1..];
        if key == b"object" {
            out.target = Oid::from_hex(&String::from_utf8_lossy(value))?;
        } else if key == b"type" {
            out.target_kind = kind_from_name(value);
        }
    }
    Some(out)
}

#[derive(Default)]
pub struct IdMap {
    items: HashMap<Oid, Id>,
    reverse: HashMap<Id, Oid>,
}

impl IdMap {
    pub fn get(&self, oid: Oid) -> Option<Id> {
        self.items.get(&oid).copied()
    }

    pub fn put(&mut self, oid: Oid, id: Id) {
        self.items.insert(oid, id);
        self.reverse.insert(id, oid);
    }

    pub fn reverse(&self, id: Id) -> Option<Oid> {
        self.reverse.get(&id).copied()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn items(&self) -> &HashMap<Oid, Id> {
        &self.items
    }
}

fn map_path(root: &Path, name: &str) -> PathBuf {
    layout::git_map_dir(root).join(format!("{name}.map"))
}

pub fn load_map(root: &Path, name: &str) -> Result<IdMap> {
    let Ok(data) = fs::read(map_path(root, name)) else {
        return Ok(IdMap::default());
    };
    if data.len() < 9 || &data[..5] != b"VMAP1" {
        return Err(Error::new("corrupt git mapping table"));
    }
    let count = u32::from_le_bytes([data[5], data[6], data[7], data[8]]) as usize;
    if data.len() != 9 + count * 52 {
        return Err(Error::new("corrupt git mapping table"));
    }
    let mut map = IdMap::default();
    for index in 0..count {
        let offset = 9 + index * 52;
        let mut oid = [0u8; 20];
        oid.copy_from_slice(&data[offset..offset + 20]);
        let mut id = [0u8; 32];
        id.copy_from_slice(&data[offset + 20..offset + 52]);
        map.put(Oid(oid), Id(id));
    }
    Ok(map)
}

pub fn save_map(root: &Path, name: &str, map: &IdMap) -> Result<()> {
    let mut entries: Vec<(&Oid, &Id)> = map.items.iter().collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    let mut data = Vec::with_capacity(9 + entries.len() * 52);
    data.extend_from_slice(b"VMAP1");
    data.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (oid, id) in entries {
        data.extend_from_slice(&oid.0);
        data.extend_from_slice(&id.0);
    }
    if !crate::core::write_atomic_name(&map_path(root, name), &data) {
        return Err(Error::new("cannot write git mapping table"));
    }
    Ok(())
}

pub fn save_raw(root: &Path, id: Id, body: &[u8]) -> bool {
    let path = layout::git_map_dir(root).join("raw").join(id.to_hex());
    crate::core::write_atomic_name(&path, body)
}

pub fn load_raw(root: &Path, id: Id) -> Option<Vec<u8>> {
    fs::read(layout::git_map_dir(root).join("raw").join(id.to_hex())).ok()
}

pub fn lazy_blob_id(oid: Oid) -> Id {
    let mut id = [0u8; 32];
    id[..12].copy_from_slice(b"veins-gitoid");
    id[12..].copy_from_slice(&oid.0);
    Id(id)
}

pub fn lazy_blob_oid(id: Id) -> Option<Oid> {
    if id.0[..12] != *b"veins-gitoid" {
        return None;
    }
    let mut oid = [0u8; 20];
    oid.copy_from_slice(&id.0[12..]);
    Some(Oid(oid))
}

pub fn ensure_mirror(root: &Path) -> bool {
    let dir = layout::git_dir(root);
    let objects = dir.join("objects");
    let heads = dir.join("refs").join("heads");
    let tags = dir.join("refs").join("tags");
    if fs::create_dir_all(&objects).is_err()
        || fs::create_dir_all(&heads).is_err()
        || fs::create_dir_all(&tags).is_err()
    {
        return false;
    }
    if !dir.join("HEAD").is_file()
        && !crate::core::write_file(&dir.join("HEAD"), b"ref: refs/heads/main\n")
    {
        return false;
    }
    if !dir.join("config").is_file()
        && !crate::core::write_file(
            &dir.join("config"),
            b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n",
        )
    {
        return false;
    }
    true
}

fn resolve_source(source: &Path) -> Option<PathBuf> {
    let dotgit = source.join(".git");
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    if source.join("HEAD").is_file() && source.join("objects").is_dir() {
        return Some(source.to_path_buf());
    }
    None
}

fn copy_tree(source: &Path, target: &Path, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    if fs::create_dir_all(target).is_err() {
        return false;
    }
    let Ok(entries) = fs::read_dir(source) else {
        return false;
    };
    for entry in entries.flatten() {
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let Ok(metadata) = fs::symlink_metadata(&source_path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if !copy_tree(&source_path, &target_path, depth + 1) {
                return false;
            }
        } else if metadata.is_file() {
            if fs::hard_link(&source_path, &target_path).is_err()
                && (fs::copy(&source_path, &target_path).is_err() || !target_path.is_file())
            {
                return false;
            }
        }
    }
    true
}

pub fn prepare_mirror(root: &Path, source: &Path) -> i32 {
    let target = layout::git_dir(root);
    if target.join("HEAD").is_file() {
        return 0;
    }
    let Some(resolved) = resolve_source(source) else {
        return 2;
    };
    if !copy_tree(&resolved, &target, 0) {
        return 3;
    }
    0
}

pub fn write_loose(git_dir: &Path, kind: u8, oid: Oid, body: &[u8]) -> bool {
    let hex = oid.hex();
    let final_path = git_dir.join("objects").join(&hex[..2]).join(&hex[2..]);
    if final_path.is_file() {
        return true;
    }
    let name = kind_name(kind);
    if name == "unknown" {
        return false;
    }
    let mut raw = Vec::with_capacity(name.len() + 24 + body.len());
    raw.extend_from_slice(name.as_bytes());
    raw.push(b' ');
    raw.extend_from_slice(body.len().to_string().as_bytes());
    raw.push(0);
    raw.extend_from_slice(body);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
    if encoder.write_all(&raw).is_err() {
        return false;
    }
    let Ok(compressed) = encoder.finish() else {
        return false;
    };
    crate::core::write_atomic_name(&final_path, &compressed)
}

pub fn write_ref(git_dir: &Path, name: &str, oid: Oid) -> bool {
    let line = format!("{}\n", oid.hex());
    crate::core::write_atomic_name(&git_dir.join(name), line.as_bytes())
}

pub fn repo_for_lazy(root: &Path) -> Option<Arc<Repo>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (u128, Arc<Repo>)>>> = OnceLock::new();
    let git_dir = layout::git_dir(root);
    let stamp = fs::metadata(git_dir.join("objects").join("pack"))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().ok()?;
    if let Some((cached_stamp, repo)) = guard.get(&git_dir)
        && *cached_stamp == stamp
    {
        return Some(Arc::clone(repo));
    }
    let repo = Arc::new(Repo::open(&git_dir).ok()?);
    guard.insert(git_dir, (stamp, Arc::clone(&repo)));
    Some(repo)
}
