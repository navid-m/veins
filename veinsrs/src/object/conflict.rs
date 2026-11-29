use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::object::id::Id;
use crate::object::tree::KIND_CONFLICT;

pub const MAX_CONFLICT_TERMS: usize = 64;

#[derive(Clone, PartialEq, Eq)]
pub struct ConflictValue {
    pub kind: u8,
    pub target: Option<Id>,
}

#[derive(Clone, Default)]
pub struct Conflict {
    pub adds: Vec<ConflictValue>,
    pub removes: Vec<ConflictValue>,
}

fn value_kind_valid(kind: u8) -> bool {
    kind == 0 || (1..=KIND_CONFLICT).contains(&kind)
}

fn read_value(reader: &mut Reader<'_>) -> Result<ConflictValue> {
    let kind = reader.u8()?;
    if !value_kind_valid(kind) {
        return Err(Error::new("invalid conflict value kind"));
    }
    if kind == 0 {
        return Ok(ConflictValue {
            kind,
            target: None,
        });
    }
    Ok(ConflictValue {
        kind,
        target: Some(reader.id()?),
    })
}

fn read_values(reader: &mut Reader<'_>) -> Result<Vec<ConflictValue>> {
    let count = reader.varint()?;
    let count = usize::try_from(count).map_err(|_| Error::new("conflict term count overflow"))?;
    if count > MAX_CONFLICT_TERMS {
        return Err(Error::new("conflict term limit exceeded"));
    }
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        values.push(read_value(reader)?);
    }
    Ok(values)
}

pub fn decode(body: &[u8]) -> Result<Conflict> {
    let mut reader = Reader::new(body);
    let adds = read_values(&mut reader)?;
    let removes = read_values(&mut reader)?;
    reader.finish()?;
    if removes.is_empty() {
        return Err(Error::new("conflict has no removed terms"));
    }
    if adds.len() != removes.len() + 1 {
        return Err(Error::new("conflict terms are unbalanced"));
    }
    if adds.len() + removes.len() > MAX_CONFLICT_TERMS {
        return Err(Error::new("conflict term limit exceeded"));
    }
    for add in &adds {
        if removes.contains(add) {
            return Err(Error::new("conflict terms are not simplified"));
        }
    }
    if adds.len() > 1 && adds.iter().all(|value| value == &adds[0]) {
        return Err(Error::new("conflict terms are not simplified"));
    }
    Ok(Conflict { adds, removes })
}

fn write_values(writer: &mut Writer, values: &[ConflictValue]) {
    writer.varint(values.len() as u64);
    for value in values {
        writer.u8(value.kind);
        if value.kind != 0
            && let Some(target) = value.target
        {
            writer.id(target);
        }
    }
}

pub fn encode(conflict: &Conflict) -> Vec<u8> {
    let mut writer = Writer::with_capacity((conflict.adds.len() + conflict.removes.len()) * 40 + 16);
    write_values(&mut writer, &conflict.adds);
    write_values(&mut writer, &conflict.removes);
    writer.into_vec()
}
