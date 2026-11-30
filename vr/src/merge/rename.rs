use crate::error::Result;
use crate::object::commit::Rename;
use crate::object::id::Id;
use crate::store::reader::Store;
use crate::store::writer::Writer;

pub fn detect(
    store: &mut Store,
    writer: &Writer,
    old_tree: Id,
    new_tree: Id,
) -> Result<Option<Vec<Rename>>> {
    Ok(Some(super::engine::detect(
        store,
        Some(writer),
        Some(old_tree),
        Some(new_tree),
        60,
        0,
    )?))
}
