pub mod blob;
pub mod chunker;
pub mod commit;
pub mod conflict;
pub mod id;
pub mod path;
pub mod tree;
pub mod view;

use id::Id;

pub const TYPE_CHUNK: u8 = 1;
pub const TYPE_BLOB: u8 = 2;
pub const TYPE_TREE: u8 = 3;
pub const TYPE_COMMIT: u8 = 4;
pub const TYPE_CONFLICT: u8 = 5;
pub const TYPE_OPERATION: u8 = 6;
pub const TYPE_VIEW: u8 = 7;

pub const INLINE_THRESHOLD: usize = 16 * 1024;
pub const MAX_CHUNK_LEN: usize = 256 * 1024;
pub const MAX_MANIFEST_ENTRIES: usize = 1024;
pub const MAX_TREE_ENTRIES: usize = 1_000_000;
pub const MAX_TREE_DEPTH: usize = 512;
pub const MAX_NAME_LEN: usize = 4096;
pub const MAX_PATH_LEN: usize = 65_536;
pub const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;
pub const MAX_OBJECT_BODY: usize = 64 * 1024 * 1024;
pub const MAX_STORE_PACK_BYTES: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Clone)]
pub struct RawObject {
    pub kind: u8,
    pub body: Vec<u8>,
    pub id: Id,
}

impl RawObject {
    pub fn new(kind: u8, body: Vec<u8>) -> Self {
        let id = id::object_id(kind, &body);
        Self { kind, body, id }
    }

    pub fn known(kind: u8, id: Id, body: Vec<u8>) -> Self {
        Self { kind, body, id }
    }
}

pub fn type_valid(kind: u8) -> bool {
    (TYPE_CHUNK..=TYPE_VIEW).contains(&kind)
}
