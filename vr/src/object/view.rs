use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::object::id::Id;
use crate::object::{MAX_MESSAGE_LEN, MAX_NAME_LEN};

#[derive(Clone, Default)]
pub struct TargetSet {
    pub adds: Vec<Option<Id>>,
    pub removes: Vec<Option<Id>>,
}

#[derive(Clone, Default)]
pub struct Bookmark {
    pub name: Vec<u8>,
    pub targets: TargetSet,
}

#[derive(Clone, Default)]
pub struct TagRef {
    pub name: Vec<u8>,
    pub target: Id,
}

#[derive(Clone, Default)]
pub struct RemoteRef {
    pub remote: Vec<u8>,
    pub name: Vec<u8>,
    pub target: Id,
}

#[derive(Clone, Default)]
pub struct WorkspaceRef {
    pub workspace: Vec<u8>,
    pub target: Id,
}

#[derive(Clone, Default)]
pub struct View {
    pub heads: Vec<Id>,
    pub bookmarks: Vec<Bookmark>,
    pub tags: Vec<TagRef>,
    pub remote_refs: Vec<RemoteRef>,
    pub working_copies: Vec<WorkspaceRef>,
}

#[derive(Clone, Default)]
pub struct TimeMs {
    pub millis: i64,
    pub tz_min: i16,
}

#[derive(Clone, Default)]
pub struct Operation {
    pub parents: Vec<Id>,
    pub view: Id,
    pub start: TimeMs,
    pub end: TimeMs,
    pub hostname: Vec<u8>,
    pub username: Vec<u8>,
    pub description: Vec<u8>,
    pub tags: Vec<(Vec<u8>, Vec<u8>)>,
}

fn read_opt_ids(reader: &mut Reader<'_>, maximum: usize) -> Result<Vec<Option<Id>>> {
    let count = reader.varint()?;
    let count = usize::try_from(count).map_err(|_| Error::new("list too large"))?;
    if count > maximum {
        return Err(Error::new("list limit exceeded"));
    }
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        ids.push(reader.opt_id()?);
    }
    Ok(ids)
}

fn write_opt_ids(writer: &mut Writer, ids: &[Option<Id>]) {
    writer.varint(ids.len() as u64);
    for id in ids {
        writer.opt_id(*id);
    }
}

fn read_target_set(reader: &mut Reader<'_>) -> Result<TargetSet> {
    let adds = read_opt_ids(reader, 64)?;
    let removes = read_opt_ids(reader, 64)?;
    if adds.is_empty() {
        return Err(Error::new("bookmark target set has no adds"));
    }
    if adds.len() != removes.len() + 1 {
        return Err(Error::new("bookmark target set is unbalanced"));
    }
    if adds.len() + removes.len() > 64 {
        return Err(Error::new("bookmark target set limit exceeded"));
    }
    for add in &adds {
        if opt_id_contains(&removes, *add) {
            return Err(Error::new("bookmark target set is not simplified"));
        }
    }
    if adds.len() > 1 && adds.iter().all(|id| id == &adds[0]) {
        return Err(Error::new("bookmark target set has duplicate adds"));
    }
    Ok(TargetSet { adds, removes })
}

fn write_target_set(writer: &mut Writer, targets: &TargetSet) {
    write_opt_ids(writer, &targets.adds);
    write_opt_ids(writer, &targets.removes);
}

fn read_name(reader: &mut Reader<'_>) -> Result<Vec<u8>> {
    let name = reader.bytes(MAX_NAME_LEN)?.to_vec();
    if name.is_empty() || name.contains(&0) {
        return Err(Error::new("invalid view name"));
    }
    Ok(name)
}

fn opt_id_contains(ids: &[Option<Id>], value: Option<Id>) -> bool {
    ids.contains(&value)
}

pub fn encode_view(view: &View) -> Vec<u8> {
    let mut writer = Writer::with_capacity(256);
    writer.varint(view.heads.len() as u64);
    for head in &view.heads {
        writer.id(*head);
    }
    writer.varint(view.bookmarks.len() as u64);
    for bookmark in &view.bookmarks {
        writer.bytes(&bookmark.name);
        write_target_set(&mut writer, &bookmark.targets);
    }
    writer.varint(view.tags.len() as u64);
    for tag in &view.tags {
        writer.bytes(&tag.name);
        writer.id(tag.target);
    }
    writer.varint(view.remote_refs.len() as u64);
    for reference in &view.remote_refs {
        writer.bytes(&reference.remote);
        writer.bytes(&reference.name);
        writer.id(reference.target);
    }
    writer.varint(view.working_copies.len() as u64);
    for workspace in &view.working_copies {
        writer.bytes(&workspace.workspace);
        writer.id(workspace.target);
    }
    writer.into_vec()
}

pub fn decode_view(body: &[u8]) -> Result<View> {
    let mut reader = Reader::new(body);
    let head_count = reader.varint()?;
    let head_count = usize::try_from(head_count).map_err(|_| Error::new("too many heads"))?;
    if head_count > 1_000_000 {
        return Err(Error::new("head limit exceeded"));
    }
    let mut heads = Vec::with_capacity(head_count);
    let mut previous: Option<Id> = None;
    for _ in 0..head_count {
        let id = reader.id()?;
        if previous.is_some_and(|value| value >= id) {
            return Err(Error::new("heads are not sorted"));
        }
        heads.push(id);
        previous = Some(id);
    }

    let bookmark_count = reader.varint()?;
    let bookmark_count =
        usize::try_from(bookmark_count).map_err(|_| Error::new("too many bookmarks"))?;
    if bookmark_count > 1_000_000 {
        return Err(Error::new("bookmark limit exceeded"));
    }
    let mut bookmarks = Vec::with_capacity(bookmark_count);
    let mut previous_name: Option<Vec<u8>> = None;
    for _ in 0..bookmark_count {
        let name = read_name(&mut reader)?;
        if previous_name.as_ref().is_some_and(|value| value >= &name) {
            return Err(Error::new("bookmarks are not sorted"));
        }
        let targets = read_target_set(&mut reader)?;
        bookmarks.push(Bookmark {
            name: name.clone(),
            targets,
        });
        previous_name = Some(name);
    }

    let tag_count = reader.varint()?;
    let tag_count = usize::try_from(tag_count).map_err(|_| Error::new("too many tags"))?;
    if tag_count > 1_000_000 {
        return Err(Error::new("tag limit exceeded"));
    }
    let mut tags = Vec::with_capacity(tag_count);
    let mut previous_name: Option<Vec<u8>> = None;
    for _ in 0..tag_count {
        let name = read_name(&mut reader)?;
        if previous_name.as_ref().is_some_and(|value| value >= &name) {
            return Err(Error::new("tags are not sorted"));
        }
        let target = reader.id()?;
        tags.push(TagRef {
            name: name.clone(),
            target,
        });
        previous_name = Some(name);
    }

    let remote_count = reader.varint()?;
    let remote_count =
        usize::try_from(remote_count).map_err(|_| Error::new("too many remote refs"))?;
    if remote_count > 1_000_000 {
        return Err(Error::new("remote ref limit exceeded"));
    }
    let mut remote_refs = Vec::with_capacity(remote_count);
    let mut previous_pair: Option<(Vec<u8>, Vec<u8>)> = None;
    for _ in 0..remote_count {
        let remote = read_name(&mut reader)?;
        let name = read_name(&mut reader)?;
        let key = (remote.clone(), name.clone());
        if previous_pair.as_ref().is_some_and(|value| value >= &key) {
            return Err(Error::new("remote refs are not sorted"));
        }
        let target = reader.id()?;
        remote_refs.push(RemoteRef {
            remote,
            name,
            target,
        });
        previous_pair = Some(key);
    }

    let workspace_count = reader.varint()?;
    let workspace_count =
        usize::try_from(workspace_count).map_err(|_| Error::new("too many workspaces"))?;
    if workspace_count > 1_000_000 {
        return Err(Error::new("workspace limit exceeded"));
    }
    let mut working_copies = Vec::with_capacity(workspace_count);
    let mut previous_name: Option<Vec<u8>> = None;
    for _ in 0..workspace_count {
        let workspace = read_name(&mut reader)?;
        if previous_name
            .as_ref()
            .is_some_and(|value| value >= &workspace)
        {
            return Err(Error::new("workspaces are not sorted"));
        }
        let target = reader.id()?;
        working_copies.push(WorkspaceRef {
            workspace: workspace.clone(),
            target,
        });
        previous_name = Some(workspace);
    }

    reader.finish()?;
    Ok(View {
        heads,
        bookmarks,
        tags,
        remote_refs,
        working_copies,
    })
}

pub fn encode_operation(operation: &Operation) -> Vec<u8> {
    let mut writer = Writer::with_capacity(256);
    writer.varint(operation.parents.len() as u64);
    for parent in &operation.parents {
        writer.id(*parent);
    }
    writer.id(operation.view);
    writer.i64le(operation.start.millis);
    writer.i16le(operation.start.tz_min);
    writer.i64le(operation.end.millis);
    writer.i16le(operation.end.tz_min);
    writer.bytes(&operation.hostname);
    writer.bytes(&operation.username);
    writer.bytes(&operation.description);
    writer.varint(operation.tags.len() as u64);
    for (key, value) in &operation.tags {
        writer.bytes(key);
        writer.bytes(value);
    }
    writer.into_vec()
}

pub fn decode_operation(body: &[u8]) -> Result<Operation> {
    let mut reader = Reader::new(body);
    let parent_count = reader.varint()?;
    let parent_count = usize::try_from(parent_count).map_err(|_| Error::new("too many parents"))?;
    if parent_count > 1024 {
        return Err(Error::new("parent limit exceeded"));
    }
    let mut parents = Vec::with_capacity(parent_count);
    for _ in 0..parent_count {
        parents.push(reader.id()?);
    }
    let view = reader.id()?;
    let start = TimeMs {
        millis: reader.i64le()?,
        tz_min: reader.i16le()?,
    };
    let end = TimeMs {
        millis: reader.i64le()?,
        tz_min: reader.i16le()?,
    };
    let hostname = reader.bytes(MAX_NAME_LEN)?.to_vec();
    let username = reader.bytes(MAX_NAME_LEN)?.to_vec();
    let description = reader.bytes(MAX_MESSAGE_LEN)?.to_vec();
    let tag_count = reader.varint()?;
    let tag_count = usize::try_from(tag_count).map_err(|_| Error::new("too many tags"))?;
    if tag_count > 1024 {
        return Err(Error::new("tag limit exceeded"));
    }
    let mut tags = Vec::with_capacity(tag_count);
    for _ in 0..tag_count {
        let key = reader.bytes(MAX_NAME_LEN)?.to_vec();
        if key.is_empty() {
            return Err(Error::new("empty operation tag key"));
        }
        let value = reader.bytes(MAX_MESSAGE_LEN)?.to_vec();
        tags.push((key, value));
    }
    reader.finish()?;
    Ok(Operation {
        parents,
        view,
        start,
        end,
        hostname,
        username,
        description,
        tags,
    })
}
