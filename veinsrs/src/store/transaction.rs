use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::object::id::Id;
use crate::object::view::{
    encode_operation, encode_view, Operation, TimeMs, View,
};
use crate::object::{TYPE_OPERATION, TYPE_VIEW};
use crate::store::ops;
use crate::store::reader::Store;
use crate::store::writer::Writer;
use crate::time;

pub struct Txn {
    root: PathBuf,
    view: View,
    parents: Vec<Id>,
    start_ms: i64,
    writer: Writer,
}

impl Txn {
    pub fn begin(root: &Path, store: &mut Store) -> Result<Self> {
        let heads = ops::read_heads(root)?;
        let view = if heads.is_empty() {
            ops::empty_view()
        } else if heads.len() == 1 {
            load_view(store, heads[0])?
        } else {
            let mut merged = load_view(store, heads[0])?;
            for head in &heads[1..] {
                let extra = load_view(store, *head)?;
                merge_view_into(&mut merged, &extra);
            }
            ops::add_unique_head(&mut merged, heads[0]);
            merged
        };
        let mut view = view;
        ops::sort_view(&mut view);
        Ok(Self {
            root: root.to_path_buf(),
            view,
            parents: heads,
            start_ms: time::now_millis(),
            writer: Writer::default(),
        })
    }

    pub fn view(&self) -> &View {
        &self.view
    }

    pub fn view_mut(&mut self) -> &mut View {
        &mut self.view
    }

    pub fn writer(&mut self) -> &mut Writer {
        &mut self.writer
    }

    pub fn add_object(&mut self, kind: u8, body: Vec<u8>) -> Id {
        self.writer.add(kind, body)
    }

    pub fn add_known(&mut self, kind: u8, id: Id, body: Vec<u8>) -> Id {
        self.writer.add_known(kind, id, body)
    }

    pub fn finish(&mut self, description: &str) -> Result<Id> {
        let view = self.view.clone();
        self.finish_chain(vec![(view, description.to_string())])
    }

    pub fn finish_chain(&mut self, operations: Vec<(View, String)>) -> Result<Id> {
        if operations.is_empty() {
            return Err(Error::new("no operations to write"));
        }
        let mut parents = self.parents.clone();
        let mut last = Id::default();
        for (view, description) in operations {
            let mut view = view;
            ops::sort_view(&mut view);
            let view_body = encode_view(&view);
            let view_id = self.writer.add(TYPE_VIEW, view_body);
            let now = time::now_millis();
            let operation = Operation {
                parents,
                view: view_id,
                start: TimeMs {
                    millis: self.start_ms,
                    tz_min: 0,
                },
                end: TimeMs {
                    millis: now,
                    tz_min: 0,
                },
                hostname: host_name(),
                username: user_name(),
                description: description.as_bytes().to_vec(),
                tags: vec![(b"command".to_vec(), description.as_bytes().to_vec())],
            };
            let operation_body = encode_operation(&operation);
            last = self.writer.add(TYPE_OPERATION, operation_body);
            parents = vec![last];
        }
        if self.writer.finish(&self.root) != 0 {
            return Err(Error::new("failed to write object pack"));
        }
        ops::write_head(&self.root, last)?;
        for parent in &self.parents {
            ops::delete_head(&self.root, *parent)?;
        }
        Ok(last)
    }
}

fn load_view(store: &mut Store, head: Id) -> Result<View> {
    let operation = store
        .operation(head)?
        .ok_or_else(|| Error::new("cannot load operation state"))?;
    store
        .view(operation.view)?
        .ok_or_else(|| Error::new("cannot load view state"))
}

fn merge_view_into(target: &mut View, source: &View) {
    for head in &source.heads {
        ops::add_unique_head(target, *head);
    }
    for bookmark in &source.bookmarks {
        match ops::find_bookmark(target, &bookmark.name) {
            None => target.bookmarks.push(bookmark.clone()),
            Some(index) => {
                let existing = &mut target.bookmarks[index];
                let left = existing.targets.adds.first().copied().flatten();
                let right = bookmark.targets.adds.first().copied().flatten();
                if left != right || existing.targets.adds.len() != bookmark.targets.adds.len() {
                    existing.targets.adds = vec![left, right];
                    existing.targets.removes = vec![None];
                }
            }
        }
    }
    for tag in &source.tags {
        if !target.tags.iter().any(|value| value.name == tag.name) {
            target.tags.push(tag.clone());
        }
    }
    for workspace in &source.working_copies {
        if !target
            .working_copies
            .iter()
            .any(|value| value.workspace == workspace.workspace)
        {
            target.working_copies.push(workspace.clone());
        }
    }
}

fn host_name() -> Vec<u8> {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
        .into_bytes()
}

fn user_name() -> Vec<u8> {
    std::env::var("USER")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
        .into_bytes()
}
