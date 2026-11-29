use crate::error::{Error, Result};
use crate::object::id::Id;

pub struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    pub fn offset(&self) -> usize {
        self.position
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.position)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        if length > self.remaining() {
            return Err(Error::new("unexpected end of input"));
        }
        let start = self.position;
        self.position += length;
        Ok(&self.data[start..start + length])
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u16le(&mut self) -> Result<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    pub fn u32le(&mut self) -> Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ]))
    }

    pub fn u64le(&mut self) -> Result<u64> {
        let bytes = self.take(8)?;
        let mut value = [0u8; 8];
        value.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(value))
    }

    pub fn i16le(&mut self) -> Result<i16> {
        Ok(self.u16le()? as i16)
    }

    pub fn i64le(&mut self) -> Result<i64> {
        Ok(self.u64le()? as i64)
    }

    pub fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for index in 0..10 {
            let byte = self.u8()?;
            if index == 9 && byte > 1 {
                return Err(Error::new("varint overflow"));
            }
            value |= u64::from(byte & 0x7f) << (index * 7);
            if byte & 0x80 == 0 {
                if index > 0 && byte == 0 {
                    return Err(Error::new("non-minimal varint"));
                }
                return Ok(value);
            }
        }
        Err(Error::new("varint too long"))
    }

    pub fn bytes(&mut self, maximum: usize) -> Result<&'a [u8]> {
        let length = self.varint()?;
        let length = usize::try_from(length).map_err(|_| Error::new("length overflow"))?;
        if length > maximum {
            return Err(Error::new("length limit exceeded"));
        }
        self.take(length)
    }

    pub fn raw(&mut self, length: usize) -> Result<&'a [u8]> {
        self.take(length)
    }

    pub fn id(&mut self) -> Result<Id> {
        let mut value = [0u8; 32];
        value.copy_from_slice(self.take(32)?);
        Ok(Id(value))
    }

    pub fn opt_id(&mut self) -> Result<Option<Id>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.id()?)),
            _ => Err(Error::new("invalid optional value")),
        }
    }

    pub fn finish(&self) -> Result<()> {
        if self.position == self.data.len() {
            Ok(())
        } else {
            Err(Error::new("trailing bytes"))
        }
    }
}
