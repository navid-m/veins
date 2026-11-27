use std::collections::HashSet;

use rayon::prelude::*;

use crate::encoding::Reader;
use crate::error::{Error, Result};
use crate::object::id::{hash_bytes, Id};
use crate::object::{
    type_valid, RawObject, MAX_CHUNK_LEN, MAX_OBJECT_BODY, TYPE_CHUNK,
};
use crate::store::index::{self, IndexEntry};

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

impl Pack {
    pub fn find_by_offset(&self, offset: u64) -> Option<usize> {
        self.records
            .binary_search_by(|record| record.record_offset.cmp(&(offset as usize)))
            .ok()
    }

    pub fn get(&self, index: usize) -> Result<Vec<u8>> {
        let record = self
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
        if end > self.data.len() {
            return Err(Error::new("pack record exceeds file"));
        }
        let stored = &self.data[record.data_offset..end];
        if record.compression == 0 {
            return Ok(stored.to_vec());
        }
        zstd::bulk::decompress(stored, raw_len).map_err(|error| Error::new(error.to_string()))
    }
}

fn record_limit(kind: u8) -> usize {
    if kind == TYPE_CHUNK {
        MAX_CHUNK_LEN
    } else {
        MAX_OBJECT_BODY
    }
}

pub fn decode(data: Vec<u8>) -> Result<Pack> {
    const HEADER: usize = 16;
    const RECORD_MIN: usize = 36;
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
    if count > (body_end / RECORD_MIN) as u64 {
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
            if compression > 1 {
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
            reader.raw(stored_len as usize)?;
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

fn compress_object(body: &[u8]) -> (u8, Vec<u8>) {
    if body.len() < 64 {
        return (0, body.to_vec());
    }
    match zstd::bulk::compress(body, 1) {
        Ok(compressed) if compressed.len() < body.len() => (1, compressed),
        _ => (0, body.to_vec()),
    }
}

pub fn encode(objects: &[RawObject]) -> PackOutput {
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for object in objects {
        if seen.insert(object.id) {
            unique.push(object);
        }
    }
    let stored: Vec<(u8, Vec<u8>)> = unique
        .par_iter()
        .map(|object| compress_object(&object.body))
        .collect();

    let estimate = unique
        .iter()
        .map(|object| object.body.len() + 64)
        .sum::<usize>()
        + 16;
    let mut writer = crate::encoding::Writer::with_capacity(estimate);
    writer.raw(b"VPK1");
    writer.u32le(1);
    writer.u64le(0);
    let mut metas = Vec::with_capacity(unique.len());
    for (object, (compression, data)) in unique.iter().zip(stored.iter()) {
        let offset = writer.len() as u64;
        writer.id(object.id);
        writer.u8(object.kind);
        writer.u8(*compression);
        writer.varint(object.body.len() as u64);
        writer.varint(data.len() as u64);
        writer.raw(data);
        metas.push(IndexEntry {
            id: object.id,
            offset,
        });
    }
    let mut pack = writer.into_vec();
    pack[8..16].copy_from_slice(&(metas.len() as u64).to_le_bytes());
    let digest = hash_bytes(&pack);
    pack.extend_from_slice(&digest);
    let mut by_id = metas;
    by_id.sort_by(|left, right| left.id.0.cmp(&right.id.0));
    let index = index::encode(&by_id, digest);
    let name = Id(digest).to_hex();
    PackOutput {
        pack,
        index,
        name,
        count: unique.len(),
    }
}
