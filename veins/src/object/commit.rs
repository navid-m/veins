use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::object::id::Id;
use crate::object::{MAX_MESSAGE_LEN, MAX_NAME_LEN};

pub const RENAMES_UNKNOWN: u8 = 0;
pub const RENAMES_RECORDED: u8 = 1;

#[derive(Clone, Default)]
pub struct Sig {
    pub name: Vec<u8>,
    pub email: Vec<u8>,
    pub seconds: i64,
    pub tz_min: i16,
}

#[derive(Clone)]
pub struct Rename {
    pub parent_index: u64,
    pub kind: u8,
    pub from_path: Vec<u8>,
    pub to_path: Vec<u8>,
}

#[derive(Clone)]
pub struct Commit {
    pub version: u8,
    pub parents: Vec<Id>,
    pub root_tree: Id,
    pub change_id: [u8; 16],
    pub author: Sig,
    pub committer: Sig,
    pub message: Vec<u8>,
    pub renames_state: u8,
    pub renames: Vec<Rename>,
    pub extra: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Commit {
    pub fn message_is_blank(&self) -> bool {
        self.message
            .iter()
            .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
    }

    pub fn empty(change_id: [u8; 16], root_tree: Id, sig: Sig) -> Self {
        Self {
            version: 1,
            parents: Vec::new(),
            root_tree,
            change_id,
            author: sig.clone(),
            committer: sig,
            message: Vec::new(),
            renames_state: RENAMES_RECORDED,
            renames: Vec::new(),
            extra: Vec::new(),
        }
    }
}

fn write_sig(writer: &mut Writer, sig: &Sig) {
    writer.bytes(&sig.name);
    writer.bytes(&sig.email);
    writer.i64le(sig.seconds);
    writer.i16le(sig.tz_min);
}

fn read_sig(reader: &mut Reader<'_>) -> Result<Sig> {
    Ok(Sig {
        name: reader.bytes(MAX_NAME_LEN)?.to_vec(),
        email: reader.bytes(MAX_NAME_LEN)?.to_vec(),
        seconds: reader.i64le()?,
        tz_min: reader.i16le()?,
    })
}

pub fn encode(commit: &Commit) -> Vec<u8> {
    let mut writer = Writer::with_capacity(256);
    writer.u8(commit.version);
    writer.varint(commit.parents.len() as u64);
    for parent in &commit.parents {
        writer.id(*parent);
    }
    writer.id(commit.root_tree);
    writer.raw(&commit.change_id);
    write_sig(&mut writer, &commit.author);
    write_sig(&mut writer, &commit.committer);
    writer.bytes(&commit.message);
    writer.u8(commit.renames_state);
    writer.varint(commit.renames.len() as u64);
    for rename in &commit.renames {
        writer.varint(rename.parent_index);
        writer.u8(rename.kind);
        writer.bytes(&rename.from_path);
        writer.bytes(&rename.to_path);
    }
    writer.varint(commit.extra.len() as u64);
    for (key, value) in &commit.extra {
        writer.bytes(key);
        writer.bytes(value);
    }
    writer.into_vec()
}

pub fn decode(body: &[u8]) -> Result<Commit> {
    let mut reader = Reader::new(body);
    let version = reader.u8()?;
    if version != 1 {
        return Err(Error::new("unsupported commit version"));
    }
    let parent_count = reader.varint()?;
    let parent_count = usize::try_from(parent_count).map_err(|_| Error::new("too many parents"))?;
    if parent_count > 1024 {
        return Err(Error::new("too many parents"));
    }
    let mut parents = Vec::with_capacity(parent_count);
    for _ in 0..parent_count {
        parents.push(reader.id()?);
    }
    let root_tree = reader.id()?;
    let mut change_id = [0u8; 16];
    change_id.copy_from_slice(reader.raw(16)?);
    let author = read_sig(&mut reader)?;
    let committer = read_sig(&mut reader)?;
    let message = reader.bytes(MAX_MESSAGE_LEN)?.to_vec();
    let renames_state = reader.u8()?;
    if renames_state > 1 {
        return Err(Error::new("invalid rename state"));
    }
    let rename_count = reader.varint()?;
    let rename_count = usize::try_from(rename_count).map_err(|_| Error::new("too many renames"))?;
    if rename_count > 1_000_000 {
        return Err(Error::new("rename limit exceeded"));
    }
    if renames_state == RENAMES_UNKNOWN && rename_count != 0 {
        return Err(Error::new("unknown rename state carries renames"));
    }
    let mut renames = Vec::with_capacity(rename_count);
    let mut previous_parent = 0u64;
    let mut previous_path: Option<Vec<u8>> = None;
    for _ in 0..rename_count {
        let parent_index = reader.varint()?;
        if parent_index >= parent_count as u64 {
            return Err(Error::new("rename parent index out of range"));
        }
        let kind = reader.u8()?;
        if kind > 1 {
            return Err(Error::new("invalid rename kind"));
        }
        let from_path = reader.bytes(crate::object::MAX_PATH_LEN)?.to_vec();
        let to_path = reader.bytes(crate::object::MAX_PATH_LEN)?.to_vec();
        if !crate::object::path::valid_path(&from_path)
            || !crate::object::path::valid_path(&to_path)
        {
            return Err(Error::new("invalid rename path"));
        }
        if let Some(previous) = &previous_path {
            if parent_index < previous_parent {
                return Err(Error::new("renames are not sorted"));
            }
            if parent_index == previous_parent && previous.as_slice() >= to_path.as_slice() {
                return Err(Error::new("renames are not sorted"));
            }
        }
        previous_parent = parent_index;
        previous_path = Some(to_path.clone());
        renames.push(Rename {
            parent_index,
            kind,
            from_path,
            to_path,
        });
    }
    let extra_count = reader.varint()?;
    let extra_count =
        usize::try_from(extra_count).map_err(|_| Error::new("too many extra headers"))?;
    if extra_count > 1024 {
        return Err(Error::new("too many extra headers"));
    }
    let mut extra = Vec::with_capacity(extra_count);
    for _ in 0..extra_count {
        let key = reader.bytes(MAX_NAME_LEN)?.to_vec();
        let value = reader.bytes(MAX_MESSAGE_LEN)?.to_vec();
        if key.is_empty() {
            return Err(Error::new("empty extra header key"));
        }
        extra.push((key, value));
    }
    reader.finish()?;
    Ok(Commit {
        version,
        parents,
        root_tree,
        change_id,
        author,
        committer,
        message,
        renames_state,
        renames,
        extra,
    })
}
