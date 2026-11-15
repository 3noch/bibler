//! Known texts and their valid ordinal ranges, read from text-build output (`<dir>/<text_id>/manifest.json` + the
//! index it names), and for texts a license limits, their book files: those are served only a page at a time
//! (`page`; `api::pages`), never as files (`guard`, which serves only the files listed at startup).

pub use api::check::Texts;
use api::pages::{slice_book, Limits};
use axum::extract::{Path as UrlPath, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Every text under the text directory, each limited text's book files (in manifest order), and the files `/text`
/// may serve.
pub struct Loaded {
    pub texts: Texts,
    pub limited: HashMap<String, Vec<PathBuf>>,
    /// Paths below `/text/` (`texts.json`, `<text_id>/<file>`), exactly as a request names them: every file under
    /// the text directory except a limited text's book files.
    pub served: HashSet<String>,
}

/// Load every `<text_id>/manifest.json` under `dir`.
///
/// # Errors
/// If `dir` is unreadable or an index is malformed.
pub fn load(dir: &Path) -> Result<Loaded, String> {
    let mut texts = Texts::default();
    let mut limited = HashMap::new();
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries.filter_map(Result::ok) {
        let manifest_path = entry.path().join("manifest.json");
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else { continue };
        let manifest: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", manifest_path.display()))?;
        let (Some(text_id), Some(index)) = (manifest["text_id"].as_str(), manifest["index"].as_str()) else {
            return Err(format!("{}: missing text_id/index", manifest_path.display()));
        };
        let bytes = std::fs::read(entry.path().join(index)).map_err(|e| format!("{index}: {e}"))?;
        texts.add_index(text_id, &bytes)?;
        if let Ok(limits) = serde_json::from_value::<Limits>(manifest["limits"].clone()) {
            texts.set_limits(text_id, limits);
            let files = manifest["books"].as_array().into_iter().flatten();
            limited.insert(
                text_id.to_string(),
                files.filter_map(|b| Some(entry.path().join(b["file"].as_str()?))).collect(),
            );
        }
    }
    let served = servable(dir, &limited)?;
    Ok(Loaded { texts, limited, served })
}

/// The files under `dir` (top level and one directory down) that `/text` may serve: all but limited texts' book files.
/// An allowlist rather than a rule about which paths to refuse, so no spelling of a path (percent-encoded, `.`
/// segments) can reach a file left off it: requests are compared with these names as they arrive, undecoded.
fn servable(dir: &Path, limited: &HashMap<String, Vec<PathBuf>>) -> Result<HashSet<String>, String> {
    let hidden: HashSet<&PathBuf> = limited.values().flatten().collect();
    let names = |d: &Path| -> Result<Vec<(String, PathBuf, bool)>, String> {
        let mut out = vec![];
        for e in std::fs::read_dir(d).map_err(|e| format!("{}: {e}", d.display()))?.filter_map(Result::ok) {
            let (Ok(t), Some(name)) = (e.file_type(), e.file_name().to_str().map(str::to_string)) else { continue };
            out.push((name, e.path(), t.is_dir()));
        }
        Ok(out)
    };
    let mut served = HashSet::new();
    for (name, path, is_dir) in names(dir)? {
        if !is_dir {
            served.insert(name);
            continue;
        }
        for (file, p, sub_dir) in names(&path)? {
            if !sub_dir && !hidden.contains(&p) {
                served.insert(format!("{name}/{file}"));
            }
        }
    }
    Ok(served)
}

#[derive(Deserialize)]
pub struct PageQuery {
    from: usize,
    to: usize,
}

/// `GET /api/text/<id>/page?from=<slot>&to=<slot>`: slots `from..=to` of a limited text as `{books: [book file
/// parts]}`, if they fit its limits. Not to be stored (`no-store`): a device may keep only what it shows.
pub async fn page(
    State(st): State<Arc<crate::sync::AppState>>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<PageQuery>,
) -> Response {
    let parts = match st.texts.page(&id, q.from, q.to) {
        Ok(parts) => parts,
        Err(e) => {
            let (status, message) = e.status();
            return (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), message).into_response();
        }
    };
    let Some(files) = st.limited.get(&id).cloned() else { return StatusCode::NOT_FOUND.into_response() };
    let read = crate::sync::blocking(move || {
        parts
            .iter()
            .map(|p| {
                let path = files.get(p.book).ok_or(space::Error::from("no such book"))?;
                let book = parsed_book(path)?;
                Ok(slice_book(&book, p))
            })
            .collect::<Result<Vec<_>, space::Error>>()
    })
    .await;
    match read {
        Ok(Ok(books)) => {
            let mut res = Json(serde_json::json!({ "books": books })).into_response();
            res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Ok(Err(e)) | Err(e) => {
            tracing::error!("page of {id}: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Parsed book files kept for pages (Psalms, the largest, is about half a megabyte of JSON).
const KEEP_BOOKS: usize = 4;

/// A limited text's book file, parsed; the last few read are kept, so a page doesn't re-read and re-parse its book.
fn parsed_book(path: &Path) -> Result<Arc<serde_json::Value>, String> {
    static BOOKS: std::sync::Mutex<Vec<(PathBuf, Arc<serde_json::Value>)>> = std::sync::Mutex::new(Vec::new());
    let lock = || BOOKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    {
        let mut books = lock();
        if let Some(i) = books.iter().position(|(p, _)| p == path) {
            let entry = books.remove(i);
            let parsed = entry.1.clone();
            books.push(entry); // most recent last
            return Ok(parsed);
        }
    }
    let raw = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let parsed = Arc::new(serde_json::from_slice::<serde_json::Value>(&raw).map_err(|e| e.to_string())?);
    let mut books = lock();
    books.retain(|(p, _)| p != path);
    if books.len() >= KEEP_BOOKS {
        books.remove(0);
    }
    books.push((path.to_path_buf(), parsed.clone()));
    Ok(parsed)
}

/// In front of `/text`: only the files listed at startup (`Loaded::served`), so a limited text's directory serves only
/// its manifest and index (which hold no words).
pub async fn guard<S: std::hash::BuildHasher>(served: Arc<HashSet<String, S>>, req: Request, next: Next) -> Response {
    if !served.contains(req.uri().path().trim_start_matches('/')) {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(req).await
}
