use std::cell::Cell;
use std::path::Path;

use crate::error::{Error, Result};
use crate::object::id::Id;
use crate::store;

use super::client::Client;
use super::messages;

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

struct Guard<'a>(&'a Cell<bool>);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn remote_field(remote: &str, field: &str) -> String {
    format!("remote.{remote}.{field}")
}

fn remote_config(root: &Path) -> Option<(String, String, String)> {
    let promisor = crate::core::repo_config_value(root, "promisor")?;
    if promisor.is_empty() {
        return None;
    }
    let url = crate::core::repo_config_value(root, &remote_field(&promisor, "url"))?;
    if url.is_empty() {
        return None;
    }
    let key =
        crate::core::repo_config_value(root, &remote_field(&promisor, "key")).unwrap_or_default();
    let pin = crate::core::repo_config_value(root, &remote_field(&promisor, "tls-pin"))
        .unwrap_or_default();
    Some((url, key, pin))
}

pub fn fetch_chunks(root: &Path, ids: &[Id]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let (url, key, pin) =
        remote_config(root).ok_or_else(|| Error::new("no promisor remote configured"))?;
    let repo_name = messages::url_repo_name(&url);
    let mut client = Client::connect(&url, &key, &repo_name, &pin, false)?;
    const BATCH: usize = 4096;
    for batch in ids.chunks(BATCH) {
        client.get_chunks(root, batch)?;
    }
    Ok(())
}

fn fetch_missing_chunk(root: &Path, id: Id) -> bool {
    ACTIVE.with(|active| {
        if active.get() {
            return false;
        }
        active.set(true);
        let _guard = Guard(active);
        fetch_chunks(root, &[id]).is_ok()
    })
}

/// Register the lazy-chunk fetch hook used by the store. Safe to call more than
/// once; the last registration wins.
pub fn install() {
    store::set_promisor_fetcher(Some(Box::new(fetch_missing_chunk)));
}
