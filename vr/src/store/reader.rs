use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::encoding::Reader;
use crate::error::{Error, Result};
use crate::object::id::{Id, object_id};
use crate::object::view::{self, Operation, View};
use crate::object::{MAX_STORE_PACK_BYTES, TYPE_CHUNK, type_valid};
use crate::platform::{self, Mapping};
use crate::store::index::{self, Index};
use crate::store::layout;
use crate::store::pack::{self, Pack, record_limit};

type PromisorFetcher = Box<dyn Fn(&Path, Id) -> bool + Send + Sync>;

fn fetcher() -> &'static Mutex<Option<PromisorFetcher>> {
    static FETCHER: OnceLock<Mutex<Option<PromisorFetcher>>> = OnceLock::new();
    FETCHER.get_or_init(|| Mutex::new(None))
}

pub fn set_promisor_fetcher(value: Option<PromisorFetcher>) {
    if let Ok(mut slot) = fetcher().lock() {
        *slot = value;
    }
}

fn fetch_promised(root: &Path, id: Id) -> bool {
    let Ok(slot) = fetcher().lock() else {
        return false;
    };
    slot.as_ref().is_some_and(|fetch| fetch(root, id))
}

#[derive(Clone, Copy)]
pub struct Location {
    pub pack: usize,
    pub kind: u8,
    pub record_offset: u64,
    pub data_offset: u64,
    pub raw_len: u64,
    pub stored_len: u64,
    pub compression: u8,
}

fn read_at_into(file: &File, offset: u64, buffer: &mut [u8]) -> Option<usize> {
    let mut done = 0;
    while done < buffer.len() {
        match platform::read_at(file, &mut buffer[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(count) => done += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(done)
}

struct PackFile {
    path: PathBuf,
    mtime_ns: u64,
    index: Option<Index>,
    file: Option<File>,
    map: Option<Mapping>,
}

#[derive(Clone, Copy)]
struct MasterEntry {
    id: Id,
    pack: u32,
    offset: u64,
}

struct MasterIndex {
    entries: Vec<MasterEntry>,
    // False when some pack had no loadable index during `preload`. Misses then
    // fall back to the per-pack scan, which can retry a late index write.
    complete: bool,
}

pub struct Store {
    root: PathBuf,
    packs: Vec<PackFile>,
    last_pack: usize,
    // Merged index over every loaded pack, sorted by object id. Built by
    // `preload`; it turns an object lookup from one binary search per pack into
    // a single binary search over the whole store.
    master: Option<MasterIndex>,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        let mut store = Self {
            root: root.to_path_buf(),
            packs: Vec::new(),
            last_pack: 0,
            master: None,
        };
        store.refresh()?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn refresh(&mut self) -> Result<()> {
        let directory = layout::packs_dir(&self.root);
        let mut known = std::collections::HashSet::new();
        for pack in &self.packs {
            known.insert(pack.path.clone());
        }
        let mut added = false;
        if let Ok(entries) = fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) != Some("vpack") {
                    continue;
                }
                if known.contains(&path) {
                    continue;
                }
                let mtime_ns = entry
                    .metadata()
                    .ok()
                    .map(|metadata| platform::mtime_ns(&metadata))
                    .unwrap_or(0);
                self.packs.push(PackFile {
                    path,
                    mtime_ns,
                    index: None,
                    file: None,
                    map: None,
                });
                added = true;
            }
        }
        if added {
            self.packs.sort_by(|left, right| {
                right
                    .mtime_ns
                    .cmp(&left.mtime_ns)
                    .then_with(|| left.path.cmp(&right.path))
            });
            self.master = None;
            self.last_pack = 0;
        }
        Ok(())
    }

    fn ensure_index(&mut self, index: usize) -> bool {
        let pack = &mut self.packs[index];
        if pack.index.is_some() {
            return true;
        }
        let Some(name) = pack.path.file_name().and_then(|value| value.to_str()) else {
            return false;
        };
        if name.len() <= 6 {
            return false;
        }
        let stem = &name[..name.len() - 6];
        let index_path = pack.path.with_file_name(format!("{stem}.vidx"));
        let Some(data) = crate::core::read_file_opt(&index_path, MAX_STORE_PACK_BYTES) else {
            return false;
        };
        let Ok(decoded) = index::decode(&data, None) else {
            return false;
        };
        if stem != Id(decoded.pack_trailer).to_hex() {
            return false;
        }
        pack.index = Some(decoded);
        true
    }

    fn open_file(&mut self, index: usize) -> bool {
        let pack = &mut self.packs[index];
        if pack.file.is_some() {
            return true;
        }
        match File::open(&pack.path) {
            Ok(file) => {
                pack.file = Some(file);
                true
            }
            Err(_) => false,
        }
    }

    fn ensure_mapping(&mut self, index: usize) {
        let pack = &mut self.packs[index];
        if pack.map.is_none() {
            pack.map = Mapping::open(&pack.path);
        }
    }

    fn read_at_shared(
        &self,
        index: usize,
        offset: u64,
        length: usize,
    ) -> Option<std::borrow::Cow<'_, [u8]>> {
        if length as u64 > MAX_STORE_PACK_BYTES {
            return None;
        }
        let pack = self.packs.get(index)?;
        if let Some(map) = &pack.map {
            let data = map.as_slice();
            let start = usize::try_from(offset).ok()?;
            if start >= data.len() {
                return None;
            }
            let end = start.saturating_add(length).min(data.len());
            return Some(std::borrow::Cow::Borrowed(&data[start..end]));
        }
        let file = pack.file.as_ref()?;
        let mut data = vec![0u8; length];
        let done = read_at_into(file, offset, &mut data)?;
        data.truncate(done);
        Some(std::borrow::Cow::Owned(data))
    }

    fn record_at(&self, pack_index: usize, offset: u64, expected: Option<Id>) -> Option<Location> {
        let mut header_buffer = [0u8; 96];
        let header: &[u8] = {
            let pack = self.packs.get(pack_index)?;
            if let Some(map) = &pack.map {
                let data = map.as_slice();
                let start = usize::try_from(offset).ok()?;
                if start >= data.len() {
                    return None;
                }
                let end = start.saturating_add(header_buffer.len()).min(data.len());
                &data[start..end]
            } else {
                let file = pack.file.as_ref()?;
                let length = read_at_into(file, offset, &mut header_buffer)?;
                &header_buffer[..length]
            }
        };
        if header.len() < 34 {
            return None;
        }
        let mut reader = Reader::new(header);
        let id = reader.id().ok()?;
        let kind = reader.u8().ok()?;
        let compression = reader.u8().ok()?;
        let raw_len = reader.varint().ok()?;
        let stored_len = reader.varint().ok()?;
        if expected.is_some_and(|value| value != id) {
            return None;
        }
        if !type_valid(kind) || compression > 2 || raw_len == 0 {
            return None;
        }
        if raw_len > record_limit(kind) as u64 {
            return None;
        }
        if stored_len > record_limit(kind) as u64 + crate::object::MAX_CHUNK_LEN as u64 {
            return None;
        }
        if compression == 0 && raw_len != stored_len {
            return None;
        }
        Some(Location {
            pack: pack_index,
            kind,
            record_offset: offset,
            data_offset: offset + reader.offset() as u64,
            raw_len,
            stored_len,
            compression,
        })
    }

    fn master_entry(&self, id: Id) -> Option<MasterEntry> {
        let master = self.master.as_ref()?;
        let position = master
            .entries
            .binary_search_by(|entry| entry.id.0.cmp(&id.0))
            .ok()?;
        master.entries.get(position).copied()
    }

    fn find_loaded(&self, id: Id) -> Option<Location> {
        match self.master_entry(id) {
            Some(entry) => {
                if let Some(location) = self.record_at(entry.pack as usize, entry.offset, Some(id))
                {
                    return Some(location);
                }
            }
            None if self.master.as_ref().is_some_and(|master| master.complete) => {
                // The merged index covers every loadable pack; a miss means
                // the object is not present.
                return None;
            }
            None => {}
        }
        for index in 0..self.packs.len() {
            let Some(entry) = self.packs[index].index.as_ref() else {
                continue;
            };
            let Some(position) = entry.find(id) else {
                continue;
            };
            let offset = entry.entries[position].offset;
            if let Some(location) = self.record_at(index, offset, Some(id)) {
                return Some(location);
            }
        }
        None
    }

    pub fn find(&mut self, id: Id) -> Option<Location> {
        match self.master_entry(id) {
            Some(entry) => {
                let pack = entry.pack as usize;
                self.ensure_mapping(pack);
                if self.packs.get(pack)?.map.is_none() && !self.open_file(pack) {
                    return None;
                }
                if self.packs.get(pack)?.map.is_some() {
                    self.packs[pack].file = None;
                }
                if let Some(location) = self.record_at(pack, entry.offset, Some(id)) {
                    self.last_pack = pack;
                    return Some(location);
                }
            }
            None if self.master.as_ref().is_some_and(|master| master.complete) => return None,
            None => {}
        }
        let hint = self.last_pack;
        if hint < self.packs.len() {
            if let Some(location) = self.find_in_pack(hint, id) {
                return Some(location);
            }
        }
        for index in 0..self.packs.len() {
            if index == hint {
                continue;
            }
            if let Some(location) = self.find_in_pack(index, id) {
                self.last_pack = index;
                return Some(location);
            }
        }
        None
    }

    fn find_in_pack(&mut self, index: usize, id: Id) -> Option<Location> {
        if !self.ensure_index(index) {
            return None;
        }
        let offset = {
            let entry = self.packs.get(index)?.index.as_ref()?;
            let position = entry.find(id)?;
            entry.entries[position].offset
        };
        self.ensure_mapping(index);
        if self.packs.get(index)?.map.is_none() && !self.open_file(index) {
            return None;
        }
        if self.packs.get(index)?.map.is_some() {
            self.packs[index].file = None;
        }
        self.record_at(index, offset, Some(id))
    }

    pub fn contains(&mut self, id: Id) -> bool {
        self.find(id).is_some()
    }

    fn get_at(&self, location: Location, depth: usize) -> Result<Vec<u8>> {
        if depth > 32 {
            return Err(Error::new("pack delta chain is too deep"));
        }
        let stored_len = usize::try_from(location.stored_len)
            .map_err(|_| Error::new("stored length overflow"))?;
        let stored = self
            .read_at_shared(location.pack, location.data_offset, stored_len)
            .ok_or_else(|| Error::new("cannot read pack record"))?;
        if stored.len() != stored_len {
            return Err(Error::new("pack record is truncated"));
        }
        let raw_len =
            usize::try_from(location.raw_len).map_err(|_| Error::new("raw length overflow"))?;
        match location.compression {
            0 => Ok(stored.into_owned()),
            1 => crate::store::pack::decompress(stored.as_ref(), raw_len),
            2 => {
                let mut reader = Reader::new(stored.as_ref());
                let base_offset = reader.varint()?;
                if base_offset >= location.record_offset {
                    return Err(Error::new("invalid pack delta base"));
                }
                let frame = reader.raw(reader.remaining())?;
                let base = self
                    .record_at(location.pack, base_offset, None)
                    .ok_or_else(|| Error::new("missing pack delta base"))?;
                let body = self.get_at(base, depth + 1)?;
                crate::store::pack::decompress_dict(frame, raw_len, &body)
            }
            _ => Err(Error::new("invalid pack compression")),
        }
    }

    pub fn get(&mut self, location: Location) -> Result<Vec<u8>> {
        if location.pack >= self.packs.len() {
            return Err(Error::new("pack location out of range"));
        }
        self.ensure_mapping(location.pack);
        if self.packs[location.pack].map.is_none() {
            self.open_file(location.pack);
        } else {
            self.packs[location.pack].file = None;
        }
        self.get_at(location, 0)
    }

    pub fn body(&mut self, id: Id, expected: u8) -> Result<Option<Vec<u8>>> {
        let mut location = self.find(id);
        if location.is_none() && expected == TYPE_CHUNK && fetch_promised(&self.root, id) {
            self.refresh()?;
            location = self.find(id);
        }
        let Some(location) = location else {
            return Ok(None);
        };
        if location.kind != expected {
            return Ok(None);
        }
        let body = self.get(location)?;
        if object_id(expected, &body) != id {
            return Ok(None);
        }
        Ok(Some(body))
    }

    /// Read a body without verifying its object id. Used by transfers that
    /// hand the object to a peer which validates it again.
    pub fn body_unchecked(&mut self, id: Id, expected: u8) -> Result<Option<Vec<u8>>> {
        let Some(location) = self.find(id) else {
            return Ok(None);
        };
        if location.kind != expected {
            return Ok(None);
        }
        Ok(Some(self.get(location)?))
    }

    pub fn body_loaded(&self, id: Id, expected: u8) -> Result<Option<Vec<u8>>> {
        let Some(location) = self.find_loaded(id) else {
            return Ok(None);
        };
        if location.kind != expected {
            return Ok(None);
        }
        let body = self.get_at(location, 0)?;
        if object_id(expected, &body) != id {
            return Ok(None);
        }
        Ok(Some(body))
    }

    /// Read a body without re-hashing it, for callers that only inspect contents.
    pub fn body_raw_loaded(&self, id: Id, expected: u8) -> Result<Option<Vec<u8>>> {
        let Some(location) = self.find_loaded(id) else {
            return Ok(None);
        };
        if location.kind != expected {
            return Ok(None);
        }
        Ok(Some(self.get_at(location, 0)?))
    }

    pub fn preload(&mut self) -> Result<()> {
        self.preload_with(None)
    }

    pub fn preload_with(&mut self, progress: Option<&crate::core::Progress>) -> Result<()> {
        if self.master.as_ref().is_some_and(|master| master.complete) {
            return Ok(());
        }
        for index in 0..self.packs.len() {
            self.ensure_index(index);
            self.ensure_mapping(index);
            if self.packs[index].map.is_some() {
                self.packs[index].file = None;
            } else {
                self.open_file(index);
            }
            if let Some(progress) = progress {
                progress.advance(1);
            }
        }

        let total: usize = self
            .packs
            .iter()
            .filter_map(|pack| pack.index.as_ref())
            .map(|index| index.entries.len())
            .sum();
        if total == 0 {
            self.master = None;
            return Ok(());
        }
        if let Some(progress) = progress {
            progress.set_total(self.packs.len() + total);
        }
        let complete = self.packs.iter().all(|pack| pack.index.is_some());
        let mut entries = Vec::with_capacity(total);
        for (pack, file) in self.packs.iter().enumerate() {
            let Some(index) = file.index.as_ref() else {
                continue;
            };
            for entry in &index.entries {
                entries.push(MasterEntry {
                    id: entry.id,
                    pack: pack as u32,
                    offset: entry.offset,
                });
            }
            if let Some(progress) = progress {
                progress.advance(index.entries.len());
            }
        }
        // Packs are ordered newest first, so sorting by pack keeps the newest
        // copy of a duplicated object when duplicates are removed.
        entries.sort_unstable_by(|left, right| {
            left.id
                .0
                .cmp(&right.id.0)
                .then_with(|| left.pack.cmp(&right.pack))
        });
        entries.dedup_by(|left, right| left.id == right.id);
        self.master = Some(MasterIndex { entries, complete });
        Ok(())
    }

    pub fn view(&mut self, id: Id) -> Result<Option<View>> {
        let Some(body) = self.body(id, crate::object::TYPE_VIEW)? else {
            return Ok(None);
        };
        Ok(Some(view::decode_view(&body)?))
    }

    pub fn operation(&mut self, id: Id) -> Result<Option<Operation>> {
        let Some(body) = self.body(id, crate::object::TYPE_OPERATION)? else {
            return Ok(None);
        };
        Ok(Some(view::decode_operation(&body)?))
    }

    pub fn has_promisor(&self) -> bool {
        crate::core::read_file_opt(&layout::config_path(&self.root), 0)
            .is_some_and(|data| data.windows(8).any(|window| window == b"promisor"))
    }

    pub fn pack_count(&self) -> usize {
        self.packs.len()
    }

    pub fn pack_paths(&self) -> Vec<PathBuf> {
        self.packs.iter().map(|pack| pack.path.clone()).collect()
    }

    pub fn decode_pack(&self, index: usize) -> Result<Pack> {
        let path = self
            .packs
            .get(index)
            .map(|pack| pack.path.clone())
            .ok_or_else(|| Error::new("pack out of range"))?;
        let data = crate::core::read_file_opt(&path, MAX_STORE_PACK_BYTES)
            .ok_or_else(|| Error::new("cannot read pack"))?;
        pack::decode(data)
    }
}
