use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::error::{Error, Result};
use crate::object::id::object_id;
use crate::object::id::Id;
use crate::object::view::{self, Operation, View};
use crate::store::index::{self, Index};
use crate::store::layout;
use crate::store::pack::{self, Pack};

#[derive(Clone, Copy)]
pub struct Location {
    pub pack: usize,
    pub record: usize,
    pub kind: u8,
}

struct PackFile {
    path: PathBuf,
    mtime: u128,
    index: Option<Index>,
    pack: Option<Pack>,
}

pub struct Store {
    root: PathBuf,
    packs: Vec<PackFile>,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        let mut store = Self {
            root: root.to_path_buf(),
            packs: Vec::new(),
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
        if let Ok(entries) = fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) != Some("vpack") {
                    continue;
                }
                if known.contains(&path) {
                    continue;
                }
                let mtime = fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0);
                self.packs.push(PackFile {
                    path,
                    mtime,
                    index: None,
                    pack: None,
                });
            }
        }
        self.packs.sort_by(|left, right| right.mtime.cmp(&left.mtime));
        Ok(())
    }

    fn ensure_index(&mut self, pack_index: usize) -> Result<()> {
        if self.packs[pack_index].index.is_some() {
            return Ok(());
        }
        let path = self.packs[pack_index].path.clone();
        let stem = path
            .file_stem()
            .ok_or_else(|| Error::new("pack path has no stem"))?
            .to_string_lossy()
            .to_string();
        let index_path = path.with_file_name(format!("{stem}.vidx"));
        let data = fs::read(&index_path)?;
        let decoded = index::decode(&data, None)?;
        if stem != Id(decoded.pack_trailer).to_hex() {
            return Err(Error::new("index name does not match pack trailer"));
        }
        self.packs[pack_index].index = Some(decoded);
        Ok(())
    }

    fn ensure_pack(&mut self, pack_index: usize) -> Result<()> {
        if self.packs[pack_index].pack.is_some() {
            return Ok(());
        }
        self.ensure_index(pack_index)?;
        let path = self.packs[pack_index].path.clone();
        let data = fs::read(&path)?;
        let decoded = pack::decode(data)?;
        let expected = self.packs[pack_index]
            .index
            .as_ref()
            .ok_or_else(|| Error::new("missing index"))?
            .pack_trailer;
        if decoded.trailer != expected {
            return Err(Error::new("pack trailer does not match index"));
        }
        self.packs[pack_index].pack = Some(decoded);
        Ok(())
    }

    pub fn find(&mut self, id: Id) -> Result<Option<Location>> {
        for pack_index in 0..self.packs.len() {
            self.ensure_index(pack_index)?;
            let found = {
                let index = self.packs[pack_index]
                    .index
                    .as_ref()
                    .ok_or_else(|| Error::new("missing index"))?;
                index.find(id).map(|position| index.entries[position].offset)
            };
            let Some(offset) = found else {
                continue;
            };
            self.ensure_pack(pack_index)?;
            let pack = self.packs[pack_index]
                .pack
                .as_ref()
                .ok_or_else(|| Error::new("missing pack"))?;
            let Some(record) = pack.find_by_offset(offset) else {
                continue;
            };
            return Ok(Some(Location {
                pack: pack_index,
                record,
                kind: pack.records[record].kind,
            }));
        }
        Ok(None)
    }

    pub fn body(&mut self, id: Id, expected: u8) -> Result<Option<Vec<u8>>> {
        let Some(location) = self.find(id)? else {
            return Ok(None);
        };
        if location.kind != expected {
            return Ok(None);
        }
        let pack = self.packs[location.pack]
            .pack
            .as_ref()
            .ok_or_else(|| Error::new("missing pack"))?;
        let data = pack.get(location.record)?;
        if object_id(expected, &data) != id {
            return Err(Error::new(format!("object checksum mismatch: {}", id.to_hex())));
        }
        Ok(Some(data))
    }

    pub fn preload(&mut self) -> Result<()> {
        for pack_index in 0..self.packs.len() {
            self.ensure_index(pack_index)?;
            self.ensure_pack(pack_index)?;
        }
        Ok(())
    }

    pub fn body_loaded(&self, id: Id, expected: u8) -> Result<Option<Vec<u8>>> {
        for file in &self.packs {
            let Some(index) = file.index.as_ref() else {
                continue;
            };
            let Some(position) = index.find(id) else {
                continue;
            };
            let offset = index.entries[position].offset;
            let Some(pack) = file.pack.as_ref() else {
                continue;
            };
            let Some(record) = pack.find_by_offset(offset) else {
                continue;
            };
            if pack.records[record].kind != expected {
                continue;
            }
            let data = pack.get(record)?;
            if object_id(expected, &data) != id {
                return Err(Error::new(format!("object checksum mismatch: {}", id.to_hex())));
            }
            return Ok(Some(data));
        }
        Ok(None)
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
}
