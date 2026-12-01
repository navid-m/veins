use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use rayon::prelude::*;

use crate::core;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::object::blob::{self, BlobEntry, BlobForm};
use crate::object::id::{Id, hash_bytes};
use crate::object::{
    MAX_CHUNK_LEN, MAX_OBJECT_BODY, MAX_STORE_PACK_BYTES, RawObject, TYPE_BLOB, TYPE_CHUNK,
    type_valid,
};
use crate::store::index::{self, IndexEntry};

/// FNV-1a over the raw bytes of an object id. `Id`'s derived `Hash` writes 32
/// individual bytes through SipHash, which dominates map-heavy pack encoding.
pub struct IdHasher(u64);

impl Default for IdHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x100_0000_01b3);
        }
    }
}

pub type IdBuildHasher = BuildHasherDefault<IdHasher>;
pub type IdMap<V> = HashMap<Id, V, IdBuildHasher>;
pub type IdSet = HashSet<Id, IdBuildHasher>;

#[derive(Clone)]
pub struct PackRecord {
    pub id: Id,
    pub kind: u8,
    pub compression: u8,
    pub raw_len: u64,
    pub stored_len: u64,
    pub data_offset: usize,
    pub record_offset: usize,
}

pub struct Pack {
    pub data: Vec<u8>,
    pub records: Vec<PackRecord>,
    pub trailer: [u8; 32],
}

pub fn record_limit(kind: u8) -> usize {
    if kind == TYPE_CHUNK {
        MAX_CHUNK_LEN
    } else {
        MAX_OBJECT_BODY
    }
}

thread_local! {
    static DECOMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { std::cell::RefCell::new(None) };
    static DICT_DECOMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn decompress(data: &[u8], raw_len: usize) -> Result<Vec<u8>> {
    DECOMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = zstd::bulk::Decompressor::new().ok();
        }
        let decoder = slot
            .as_mut()
            .ok_or_else(|| Error::new("cannot create zstd decoder"))?;
        decoder
            .decompress(data, raw_len)
            .map_err(|error| Error::new(error.to_string()))
    })
}

pub(crate) fn decompress_dict(data: &[u8], raw_len: usize, dictionary: &[u8]) -> Result<Vec<u8>> {
    DICT_DECOMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = zstd::bulk::Decompressor::new().ok();
        }
        let decoder = slot
            .as_mut()
            .ok_or_else(|| Error::new("cannot create zstd decoder"))?;
        decoder
            .set_dictionary(dictionary)
            .map_err(|error| Error::new(error.to_string()))?;
        decoder
            .decompress(data, raw_len)
            .map_err(|error| Error::new(error.to_string()))
    })
}

fn get_body(pack: &Pack, index: usize, depth: usize) -> Result<Vec<u8>> {
    if depth > 32 {
        return Err(Error::new("pack delta chain is too deep"));
    }
    let record = pack
        .records
        .get(index)
        .ok_or_else(|| Error::new("pack record out of range"))?;
    if record.raw_len == 0 {
        return Ok(Vec::new());
    }
    let raw_len = usize::try_from(record.raw_len).map_err(|_| Error::new("raw length overflow"))?;
    let stored_len =
        usize::try_from(record.stored_len).map_err(|_| Error::new("stored length overflow"))?;
    let end = record
        .data_offset
        .checked_add(stored_len)
        .ok_or_else(|| Error::new("pack offset overflow"))?;
    if end > pack.data.len() {
        return Err(Error::new("pack record exceeds file"));
    }
    let stored = &pack.data[record.data_offset..end];
    match record.compression {
        0 => Ok(stored.to_vec()),
        1 => decompress(stored, raw_len),
        2 => {
            let mut reader = Reader::new(stored);
            let base_offset = reader.varint()?;
            if base_offset >= record.record_offset as u64 {
                return Err(Error::new("invalid pack delta base"));
            }
            let frame = reader.raw(reader.remaining())?;
            if frame.is_empty() {
                return Err(Error::new("pack delta frame is empty"));
            }
            let base_index = pack
                .find_by_offset(base_offset)
                .ok_or_else(|| Error::new("missing pack delta base"))?;
            let base = get_body(pack, base_index, depth + 1)?;
            decompress_dict(frame, raw_len, &base)
        }
        _ => Err(Error::new("invalid pack compression")),
    }
}

impl Pack {
    pub fn find_by_offset(&self, offset: u64) -> Option<usize> {
        let value = usize::try_from(offset).ok()?;
        self.records
            .binary_search_by(|record| record.record_offset.cmp(&value))
            .ok()
    }

    pub fn get(&self, index: usize) -> Result<Vec<u8>> {
        get_body(self, index, 0)
    }
}

pub fn decode(data: Vec<u8>) -> Result<Pack> {
    const HEADER: usize = 16;
    const RECORD_MINIMUM: usize = 36;
    if data.len() < HEADER + 32 {
        return Err(Error::new("pack is truncated"));
    }
    if &data[..4] != b"VPK1" {
        return Err(Error::new("invalid pack magic"));
    }
    let mut header = Reader::new(&data[..HEADER]);
    header.raw(4)?;
    let version = header.u32le()?;
    if version != 1 {
        return Err(Error::new("unsupported pack version"));
    }
    let count = header.u64le()?;
    let body_end = data.len() - 32;
    if hash_bytes(&data[..body_end])[..] != data[body_end..] {
        return Err(Error::new("pack checksum mismatch"));
    }
    if count > (body_end / RECORD_MINIMUM) as u64 {
        return Err(Error::new("pack record count is impossible"));
    }
    let count = usize::try_from(count).map_err(|_| Error::new("pack record count overflow"))?;
    let mut records = Vec::with_capacity(count);
    {
        let mut reader = Reader::new(&data[..body_end]);
        reader.raw(HEADER)?;
        for _ in 0..count {
            let record_offset = reader.offset();
            let id = reader.id()?;
            let kind = reader.u8()?;
            if !type_valid(kind) {
                return Err(Error::new("invalid pack object type"));
            }
            let compression = reader.u8()?;
            if compression > 2 {
                return Err(Error::new("invalid pack compression"));
            }
            let raw_len = reader.varint()?;
            let stored_len = reader.varint()?;
            if raw_len == 0 || raw_len > record_limit(kind) as u64 {
                return Err(Error::new("invalid pack record length"));
            }
            if compression == 0 && raw_len != stored_len {
                return Err(Error::new("uncompressed pack record length mismatch"));
            }
            if stored_len > reader.remaining() as u64 {
                return Err(Error::new("pack record exceeds body"));
            }
            let data_offset = reader.offset();
            if compression == 2 {
                let stored = reader.raw(stored_len as usize)?;
                let mut delta = Reader::new(stored);
                let base_offset = delta.varint()?;
                if base_offset >= record_offset as u64 || delta.remaining() == 0 {
                    return Err(Error::new("invalid pack delta record"));
                }
            } else {
                reader.raw(stored_len as usize)?;
            }
            records.push(PackRecord {
                id,
                kind,
                compression,
                raw_len,
                stored_len,
                data_offset,
                record_offset,
            });
        }
        if reader.offset() != body_end {
            return Err(Error::new("pack has trailing bytes"));
        }
    }
    let mut trailer = [0u8; 32];
    trailer.copy_from_slice(&data[body_end..]);
    Ok(Pack {
        data,
        records,
        trailer,
    })
}

pub struct PackOutput {
    pub pack: Vec<u8>,
    pub index: Vec<u8>,
    pub name: String,
    pub count: usize,
}

thread_local! {
    static COMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { std::cell::RefCell::new(None) };
    static DICT_COMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { std::cell::RefCell::new(None) };
}

fn compress(data: &[u8], level: i32) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    COMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = zstd::bulk::Compressor::new(level).ok();
        }
        let encoder = slot.as_mut()?;
        encoder.set_compression_level(level).ok()?;
        let mut compressed = encoder.compress(data).ok()?;
        compressed.shrink_to_fit();
        (compressed.len() < data.len()).then_some(compressed)
    })
}

// Candidate selection only needs relative sizes, so probe a prefix at a cheap
// level and re-compress the winner at the requested level. Frames written to
// the pack are always produced at `level`.
fn probe_level(level: i32) -> i32 {
    if level > 1 { 1 } else { level }
}

fn probe_delta_size(target: &[u8], base: &[u8], level: i32) -> Option<usize> {
    let frame = compress_dict(target, base, probe_level(level))?;
    Some(frame.len() + 10)
}

fn compress_dict(data: &[u8], dictionary: &[u8], level: i32) -> Option<Vec<u8>> {
    if data.is_empty() || dictionary.is_empty() {
        return None;
    }
    DICT_COMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = zstd::bulk::Compressor::new(level).ok();
        }
        let encoder = slot.as_mut()?;
        encoder.set_dictionary(level, dictionary).ok()?;
        let mut compressed = encoder.compress(data).ok()?;
        compressed.shrink_to_fit();
        (compressed.len() < data.len()).then_some(compressed)
    })
}

struct BlobRoot {
    entries: Vec<BlobEntry>,
    offsets: Vec<u64>,
    length: u64,
}

fn select_pack_deltas(
    ids: &[Id],
    kinds: &[u8],
    bodies: &[&[u8]],
    compression: &mut [u8],
    compressed: &mut [Vec<u8>],
    base: &mut [Option<usize>],
    level: i32,
) {
    let mut blob_index: IdMap<usize> = IdMap::default();
    let mut chunk_index: IdMap<usize> = IdMap::default();
    for index in 0..ids.len() {
        if kinds[index] == TYPE_BLOB {
            blob_index.insert(ids[index], index);
        } else if kinds[index] == TYPE_CHUNK {
            chunk_index.insert(ids[index], index);
        }
    }
    if blob_index.is_empty() || chunk_index.is_empty() {
        return;
    }

    let mut children: IdSet = IdSet::default();
    for index in 0..ids.len() {
        if kinds[index] != TYPE_BLOB {
            continue;
        }
        if let Ok(decoded) = blob::decode(&bodies[index])
            && decoded.form == BlobForm::Interior
        {
            for entry in decoded.entries {
                children.insert(entry.id);
            }
        }
    }

    let mut roots = Vec::new();
    for index in 0..ids.len() {
        if kinds[index] != TYPE_BLOB {
            continue;
        }
        let Ok(decoded) = blob::decode(&bodies[index]) else {
            continue;
        };
        if decoded.form == BlobForm::Inline || children.contains(&ids[index]) {
            continue;
        }
        let mut entries = Vec::new();
        let mut valid = true;
        if decoded.form == BlobForm::Leaf {
            entries.extend(decoded.entries);
        } else {
            fn flatten(
                id: Id,
                depth: usize,
                blob_index: &IdMap<usize>,
                bodies: &[&[u8]],
                output: &mut Vec<BlobEntry>,
            ) -> bool {
                if depth > 64 {
                    return false;
                }
                let Some(index) = blob_index.get(&id).copied() else {
                    return false;
                };
                let Ok(decoded) = blob::decode(&bodies[index]) else {
                    return false;
                };
                match decoded.form {
                    BlobForm::Leaf => {
                        output.extend(decoded.entries);
                        true
                    }
                    BlobForm::Interior => decoded
                        .entries
                        .into_iter()
                        .all(|entry| flatten(entry.id, depth + 1, blob_index, bodies, output)),
                    BlobForm::Inline => false,
                }
            }
            valid = flatten(ids[index], 0, &blob_index, bodies, &mut entries);
        }
        if !valid || entries.is_empty() {
            continue;
        }
        let mut offsets = Vec::with_capacity(entries.len());
        let mut offset = 0u64;
        for entry in &entries {
            offsets.push(offset);
            offset = offset.saturating_add(entry.length);
        }
        roots.push(BlobRoot {
            entries,
            offsets,
            length: offset,
        });
    }
    if roots.len() < 2 {
        return;
    }

    let mut parent = vec![usize::MAX; roots.len()];
    {
        let mut last_root: IdMap<usize> = IdMap::default();
        let mut last_bucket: HashMap<u64, Vec<usize>> = HashMap::new();

        let score = |target: usize, base_root: usize| -> Option<(usize, usize)> {
            let target_root = &roots[target];
            let base = &roots[base_root];
            let count = target_root.entries.len();
            let mut sampled = 0usize;
            let mut delta_sum = 0usize;
            let mut solo_sum = 0usize;
            for sample in 0..3 {
                let selected = (count * (2 * sample + 1)) / 6;
                if selected >= count || count == 0 {
                    continue;
                }
                let Some(chunk) = chunk_index.get(&target_root.entries[selected].id).copied()
                else {
                    continue;
                };
                let solo = if compression[chunk] == 1 {
                    compressed[chunk].len()
                } else {
                    bodies[chunk].len()
                };
                if solo == 0 {
                    continue;
                }
                sampled += 1;
                solo_sum += solo;
                let mut best = solo;
                let position = target_root.offsets[selected];
                let near = base.offsets.partition_point(|value| *value < position);
                for delta in -1i64..=1 {
                    let candidate = near as i64 + delta;
                    if candidate < 0 || candidate as usize >= base.entries.len() {
                        continue;
                    }
                    let candidate = candidate as usize;
                    let Some(base_index) = chunk_index.get(&base.entries[candidate].id).copied()
                    else {
                        continue;
                    };
                    if base_index >= chunk {
                        continue;
                    }
                    if let Some(frame) =
                        compress_dict(bodies[chunk], bodies[base_index], probe_level(level))
                    {
                        best = best.min(frame.len() + 10);
                    }
                }
                delta_sum += best;
            }
            if sampled == 0 {
                None
            } else {
                Some((delta_sum, solo_sum))
            }
        };

        const MAX_CANDIDATES: usize = 16;
        for root_index in 0..roots.len() {
            let mut candidates: Vec<usize> = Vec::new();
            let mut votes: HashMap<usize, usize> = HashMap::new();
            for entry in &roots[root_index].entries {
                let Some(candidate) = last_root.get(&entry.id).copied() else {
                    continue;
                };
                if roots[candidate].length == 0 || roots[root_index].length == 0 {
                    continue;
                }
                let ratio = roots[candidate].length as f64 / roots[root_index].length as f64;
                if ratio < 0.4 || ratio > 2.5 {
                    continue;
                }
                *votes.entry(candidate).or_insert(0) += 1;
            }
            let mut voted = usize::MAX;
            let mut voted_count = 0;
            for (candidate, count) in votes {
                if count > voted_count || (count == voted_count && candidate < voted) {
                    voted_count = count;
                    voted = candidate;
                }
            }
            if voted != usize::MAX {
                candidates.push(voted);
            }

            let low = (roots[root_index].length * 9) / 10;
            let high = (roots[root_index].length * 11) / 10;
            let mut nearby: HashMap<usize, u64> = HashMap::new();
            let mut bucket = low >> 13;
            while bucket <= (high >> 13) {
                if let Some(items) = last_bucket.get(&bucket) {
                    for candidate in items {
                        let other = &roots[*candidate];
                        if other.length == 0 || roots[root_index].length == 0 {
                            continue;
                        }
                        let ratio = other.length as f64 / roots[root_index].length as f64;
                        if ratio < 0.9 || ratio > 1.1 {
                            continue;
                        }
                        let difference = other.length.abs_diff(roots[root_index].length);
                        nearby
                            .entry(*candidate)
                            .and_modify(|value| *value = (*value).min(difference))
                            .or_insert(difference);
                    }
                }
                bucket += 1;
            }
            let mut ranked: Vec<(u64, usize)> = nearby
                .into_iter()
                .map(|(candidate, difference)| (difference, candidate))
                .collect();
            ranked.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.cmp(&left.1)));
            for (_, candidate) in ranked {
                candidates.push(candidate);
            }
            let mut unique = Vec::new();
            for candidate in candidates {
                if !unique.contains(&candidate) {
                    unique.push(candidate);
                }
            }
            if unique.len() > MAX_CANDIDATES {
                unique.truncate(MAX_CANDIDATES);
            }

            let mut best = usize::MAX;
            let mut best_sum = usize::MAX;
            let mut best_solo = 0usize;
            for candidate in unique {
                if candidate == root_index {
                    continue;
                }
                let Some((sum, solo)) = score(root_index, candidate) else {
                    continue;
                };
                if solo == 0 || sum >= solo {
                    continue;
                }
                if sum < best_sum {
                    best_sum = sum;
                    best_solo = solo;
                    best = candidate;
                }
            }
            if best != usize::MAX && best_solo > 0 {
                parent[root_index] = best;
            }

            for entry in &roots[root_index].entries {
                last_root.insert(entry.id, root_index);
            }
            let bucket = roots[root_index].length >> 13;
            let items = last_bucket.entry(bucket).or_default();
            items.push(root_index);
            if items.len() > 4 {
                items.remove(0);
            }
        }
    }

    for root_index in 0..roots.len() {
        if parent[root_index] == usize::MAX {
            continue;
        }
        let base_root = &roots[parent[root_index]];
        for position in 0..roots[root_index].entries.len() {
            let Some(target_index) = chunk_index
                .get(&roots[root_index].entries[position].id)
                .copied()
            else {
                continue;
            };
            if base[target_index].is_some() || kinds[target_index] != TYPE_CHUNK {
                continue;
            }
            let solo = if compression[target_index] == 1 {
                compressed[target_index].len()
            } else {
                bodies[target_index].len()
            };
            if solo == 0 {
                continue;
            }
            let target_offset = roots[root_index].offsets[position];
            let nearest = base_root
                .offsets
                .partition_point(|value| *value < target_offset);
            let mut best_size = solo;
            let mut best_base = usize::MAX;
            for delta in [0i64, -1, 1] {
                let candidate = nearest as i64 + delta;
                if candidate < 0 || candidate as usize >= base_root.entries.len() {
                    continue;
                }
                let candidate = candidate as usize;
                let Some(base_index) = chunk_index.get(&base_root.entries[candidate].id).copied()
                else {
                    continue;
                };
                if base_index >= target_index
                    || kinds[base_index] != TYPE_CHUNK
                    || bodies[base_index].is_empty()
                    || bodies[target_index].is_empty()
                {
                    continue;
                }
                let ratio = bodies[base_index].len() as f64 / bodies[target_index].len() as f64;
                if ratio < 0.3 || ratio > 3.0 {
                    continue;
                }
                if let Some(estimate) =
                    probe_delta_size(bodies[target_index], bodies[base_index], level)
                {
                    if estimate < best_size {
                        best_size = estimate;
                        best_base = base_index;
                    }
                }
            }
            if best_base != usize::MAX
                && let Some(frame) = compress_dict(&bodies[target_index], &bodies[best_base], level)
                && frame.len() + 10 < solo
            {
                base[target_index] = Some(best_base);
                compression[target_index] = 2;
                compressed[target_index] = frame;
            }
        }
    }

    const MAX_DELTA_DEPTH: usize = 4;
    let mut depth = vec![0usize; ids.len()];
    for index in 0..ids.len() {
        let Some(base_index) = base[index] else {
            continue;
        };
        depth[index] = depth[base_index] + 1;
        if depth[index] <= MAX_DELTA_DEPTH {
            continue;
        }
        base[index] = None;
        compression[index] = 0;
        compressed[index].clear();
        depth[index] = 0;
        if bodies[index].len() >= 64
            && let Some(value) = compress(&bodies[index], level)
        {
            compression[index] = 1;
            compressed[index] = value;
        }
    }
}

pub fn encode(objects: &[RawObject], level: i32) -> PackOutput {
    let mut seen: IdSet = IdSet::default();
    let mut unique = Vec::new();
    for object in objects {
        if type_valid(object.kind) && seen.insert(object.id) {
            unique.push(object);
        }
    }

    let mut ids: Vec<Id> = unique.iter().map(|object| object.id).collect();
    let mut kinds: Vec<u8> = unique.iter().map(|object| object.kind).collect();
    let mut bodies: Vec<&[u8]> = unique.iter().map(|object| object.body.as_slice()).collect();
    let mut compression = vec![0u8; unique.len()];
    let mut compressed: Vec<Vec<u8>> = vec![Vec::new(); unique.len()];
    let mut base: Vec<Option<usize>> = vec![None; unique.len()];

    fn initial_compression(body: &[u8], level: i32) -> (u8, Vec<u8>) {
        if body.len() < 64 {
            (0, Vec::new())
        } else if let Some(value) = compress(body, level) {
            (1, value)
        } else {
            (0, Vec::new())
        }
    }

    let initial: Vec<(u8, Vec<u8>)> =
        if std::thread::available_parallelism().map_or(false, |n| n.get() > 1) {
            bodies
                .par_iter()
                .map(|body| initial_compression(body, level))
                .collect()
        } else {
            bodies
                .iter()
                .map(|body| initial_compression(body, level))
                .collect()
        };
    for (index, (kind, value)) in initial.into_iter().enumerate() {
        compression[index] = kind;
        compressed[index] = value;
    }

    select_pack_deltas(
        &ids,
        &kinds,
        &bodies,
        &mut compression,
        &mut compressed,
        &mut base,
        level,
    );

    let estimate = (0..unique.len())
        .map(|index| {
            let stored = if base[index].is_some() || compression[index] != 0 {
                compressed[index].len() + 10
            } else {
                bodies[index].len()
            };
            stored + 64
        })
        .sum::<usize>()
        + 16;
    let mut writer = Writer::with_capacity(estimate);
    writer.raw(b"VPK1");
    writer.u32le(1);
    writer.u64le(0);
    let mut metas = Vec::with_capacity(unique.len());
    let mut record_offsets = vec![0u64; unique.len()];
    for index in 0..unique.len() {
        let offset = writer.len() as u64;
        record_offsets[index] = offset;
        writer.id(ids[index]);
        writer.u8(kinds[index]);
        if let Some(base_index) = base[index] {
            writer.u8(2);
            let mut stored = Writer::with_capacity(compressed[index].len() + 10);
            stored.varint(record_offsets[base_index]);
            stored.raw(&compressed[index]);
            let stored = stored.into_vec();
            writer.varint(bodies[index].len() as u64);
            writer.varint(stored.len() as u64);
            writer.raw(&stored);
        } else {
            writer.u8(compression[index]);
            let stored: &[u8] = if compression[index] == 1 {
                &compressed[index]
            } else {
                &bodies[index]
            };
            writer.varint(bodies[index].len() as u64);
            writer.varint(stored.len() as u64);
            writer.raw(stored);
        }
        metas.push(IndexEntry {
            id: ids[index],
            offset,
        });
    }
    let mut pack = writer.into_vec();
    pack[8..16].copy_from_slice(&(metas.len() as u64).to_le_bytes());
    let digest = hash_bytes(&pack);
    pack.extend_from_slice(&digest);
    metas.sort_by(|left, right| left.id.0.cmp(&right.id.0));
    let index = index::encode(&metas, digest);
    let name = Id(digest).to_hex();
    ids.clear();
    kinds.clear();
    bodies.clear();
    compressed.clear();
    PackOutput {
        pack,
        index,
        name,
        count: metas.len(),
    }
}

thread_local! {
    static COMPACTING: Cell<bool> = const { Cell::new(false) };
}

fn maybe_compact(root: &Path) {
    if COMPACTING.with(Cell::get) {
        return;
    }
    let packs_dir = crate::store::layout::packs_dir(root);
    let mut pack_paths = Vec::new();
    let mut total = 0u64;
    for name in core::list_directory(&packs_dir) {
        if !name.ends_with(b".vpack") {
            continue;
        }
        let path = packs_dir.join(core::path_from_bytes(&name));
        let Ok(metadata) = fs::metadata(&path) else {
            return;
        };
        total = total.saturating_add(metadata.len());
        if total > 64 * 1024 * 1024 {
            return;
        }
        pack_paths.push(path);
    }
    if pack_paths.len() != 65 {
        return;
    }
    let mut objects = Vec::new();
    let mut seen = IdSet::default();
    for path in pack_paths {
        let Some(data) = core::read_file_opt(&path, MAX_STORE_PACK_BYTES) else {
            return;
        };
        let Ok(pack) = decode(data) else {
            return;
        };
        for (index, record) in pack.records.iter().enumerate() {
            if !seen.insert(record.id) {
                continue;
            }
            let Ok(body) = pack.get(index) else {
                return;
            };
            objects.push(RawObject::known(record.kind, record.id, body));
        }
    }
    if objects.is_empty() {
        return;
    }
    let output = encode(&objects, 2);
    if output.count == 0 {
        return;
    }
    COMPACTING.with(|flag| flag.set(true));
    let status = write_output(root, &output, 0);
    COMPACTING.with(|flag| flag.set(false));
    if status != 0 {
        return;
    }
    for name in core::list_directory(&packs_dir) {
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
        if stem == output.name {
            continue;
        }
        let _ = core::remove_file(&packs_dir.join(core::path_from_bytes(&name)));
    }
}

pub fn write_output(root: &Path, output: &PackOutput, limit: u64) -> i32 {
    if output.count == 0 {
        return 0;
    }
    if limit > 0 && (output.pack.len() as u64).saturating_add(output.index.len() as u64) > limit {
        return 2;
    }
    let packs = crate::store::layout::packs_dir(root);
    let temporary = crate::store::layout::tmp_dir(root);
    let pack_final = packs.join(format!("{}.vpack", output.name));
    let index_final = packs.join(format!("{}.vidx", output.name));
    let suffix = format!("{}.tmp", core::random_u64());
    let pack_tmp = temporary.join(format!("{}.vpack.{suffix}", output.name));
    let index_tmp = temporary.join(format!("{}.vidx.{suffix}", output.name));
    if !core::write_atomic(&pack_tmp, &pack_final, &output.pack) {
        return 1;
    }
    if !core::write_atomic(&index_tmp, &index_final, &output.index) {
        let _ = core::remove_file(&pack_final);
        return 1;
    }
    maybe_compact(root);
    0
}

pub fn write_pack(root: &Path, objects: &[RawObject], limit: u64, level: i32) -> i32 {
    let output = encode(objects, level);
    write_output(root, &output, limit)
}

pub struct RawPackReader {
    file: std::fs::File,
}

impl RawPackReader {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        Ok(Self {
            file: std::fs::File::open(path)?,
        })
    }

    pub fn range(&mut self, offset: u64, length: usize) -> Option<Vec<u8>> {
        if length as u64 > MAX_STORE_PACK_BYTES {
            return None;
        }
        self.file.seek(SeekFrom::Start(offset)).ok()?;
        let mut data = vec![0u8; length];
        let mut done = 0;
        while done < length {
            match self.file.read(&mut data[done..]) {
                Ok(0) => break,
                Ok(count) => done += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
        data.truncate(done);
        Some(data)
    }
}
