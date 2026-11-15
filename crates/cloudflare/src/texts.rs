//! The texts, shared by the Worker and every Durable Object in this isolate (one wasm instance, so one copy however
//! many spaces are awake), each loaded from the static assets the first time something needs it: an op that paints
//! or erases in it ([`ensure`]), or a page of it. A Durable Object that only replays to a reader loads nothing.
//! The last few book files a page was cut from are kept parsed ([`book`]), so pages don't re-parse their book.

use api::check::Texts;
use api::pages::Limits;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use worker::{Env, Result};

/// Parsed book files kept (Psalms, the largest, is about half a megabyte of JSON).
const KEEP_BOOKS: usize = 4;

/// One entry of `/text/texts.json` (text-build's list of texts; the client reads the rest).
#[derive(serde::Deserialize)]
struct Entry {
    id: String,
    /// Set for a text its license limits (`api::pages`).
    #[serde(default)]
    limits: Option<Limits>,
}

thread_local! {
    static CATALOG: RefCell<Option<Rc<Vec<Entry>>>> = const { RefCell::new(None) };
    static TEXTS: RefCell<Texts> = RefCell::new(Texts::default());
    /// Each loaded text's book files, in manifest order.
    static BOOK_FILES: RefCell<HashMap<String, Rc<Vec<String>>>> = RefCell::new(HashMap::new());
    /// Recently read book files, most recent last: `(path, parsed)`.
    static BOOKS: RefCell<Vec<(String, Rc<Value>)>> = const { RefCell::new(Vec::new()) };
}

/// A static asset's bytes.
pub(crate) async fn asset(env: &Env, path: &str) -> Result<Vec<u8>> {
    let mut res = env.assets("ASSETS")?.fetch(format!("https://assets.local/{path}"), None).await?;
    if res.status_code() != 200 {
        return Err(worker::Error::RustError(format!("{path}: HTTP {}", res.status_code())));
    }
    res.bytes().await
}

async fn catalog(env: &Env) -> Result<Rc<Vec<Entry>>> {
    if let Some(c) = CATALOG.with(|c| c.borrow().clone()) {
        return Ok(c);
    }
    let entries: Vec<Entry> = serde_json::from_slice(&asset(env, "text/texts.json").await?)?;
    let c = Rc::new(entries);
    CATALOG.with(|slot| *slot.borrow_mut() = Some(c.clone()));
    Ok(c)
}

/// Whether text `id` is loaded.
pub(crate) fn loaded(id: &str) -> bool {
    TEXTS.with(|t| t.borrow().contains(id))
}

/// Load text `id` (its index, limits and book list) if it isn't yet. `false`: there is no such text. Never holds a
/// borrow across an await, so concurrent requests just load it twice.
pub(crate) async fn ensure(env: &Env, id: &str) -> Result<bool> {
    if loaded(id) {
        return Ok(true);
    }
    let Some(limits) = catalog(env).await?.iter().find(|e| e.id == id).map(|e| e.limits) else { return Ok(false) };
    if !api::check::valid_id(id) {
        return Ok(false);
    }
    let manifest: Value = serde_json::from_slice(&asset(env, &format!("text/{id}/manifest.json")).await?)?;
    let index = manifest["index"].as_str().unwrap_or_default();
    let bytes = asset(env, &format!("text/{id}/{index}")).await?;
    let files: Vec<String> = manifest["books"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| Some(b["file"].as_str()?.to_string()))
        .collect();
    TEXTS.with(|t| -> Result<()> {
        let mut t = t.borrow_mut();
        t.add_index(id, &bytes).map_err(worker::Error::RustError)?;
        if let Some(limits) = limits {
            t.set_limits(id, limits);
        }
        Ok(())
    })?;
    BOOK_FILES.with(|b| b.borrow_mut().insert(id.to_string(), Rc::new(files)));
    Ok(true)
}

/// `f` over the loaded texts.
pub(crate) fn with<T>(f: impl FnOnce(&Texts) -> T) -> T {
    TEXTS.with(|t| f(&t.borrow()))
}

/// Book `n` (manifest order) of a loaded text, parsed.
pub(crate) async fn book(env: &Env, id: &str, n: usize) -> Result<Rc<Value>> {
    let file = BOOK_FILES.with(|b| b.borrow().get(id).and_then(|f| f.get(n).cloned()));
    let Some(file) = file else { return Err(worker::Error::RustError(format!("{id}: no book {n}"))) };
    let path = format!("text/{id}/{file}");
    let hit = BOOKS.with(|b| {
        let mut b = b.borrow_mut();
        let i = b.iter().position(|(p, _)| *p == path)?;
        let entry = b.remove(i);
        let parsed = entry.1.clone();
        b.push(entry);
        Some(parsed)
    });
    if let Some(parsed) = hit {
        return Ok(parsed);
    }
    let parsed = Rc::new(serde_json::from_slice::<Value>(&asset(env, &path).await?)?);
    BOOKS.with(|b| {
        let mut b = b.borrow_mut();
        b.retain(|(p, _)| *p != path);
        if b.len() >= KEEP_BOOKS {
            b.remove(0);
        }
        b.push((path, parsed.clone()));
    });
    Ok(parsed)
}
