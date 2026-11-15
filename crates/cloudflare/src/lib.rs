//! The Cloudflare deployment of bible-tags: the same HTTP API and sync protocol as the self-hosted server
//! (`crates/server`), with accounts in D1 and each space in its own Durable Object ([`object::Space`]).
//! Static assets (client + text) are served by Workers Static Assets; only `/api/*` runs this Worker.
//!
//! ```text
//! GET  /api/health
//! POST /api/session                  -> {owner, account, providers}   (creates an anonymous owner if needed)
//! GET  /api/sync?space=              -> WebSocket, forwarded to the space (default: the owner's own)
//! *    /api/groups..., POST /api/join   groups (api::groups)
//! POST /api/logout
//! GET  /api/auth/google[/callback]   Sign in with Google (api::google)
//! GET  /api/text/<id>/page?from=&to= a page of a text its license limits (api::pages)
//! GET  /text/<limited id>/*           only its manifest and index (wrangler.toml routes these here); never its
//!                                    book files, which the page route reads from the assets itself
//! ```

mod object;
mod texts;

use ::space::Value;
use api::accounts::{self as sql, Identity};
use api::google::{self, Google, TokenResponse};
use api::groups;
use api::session;
use object::now_ms;
use wasm_bindgen::JsValue;
use worker::{event, Context, D1Database, Env, Fetch, Headers, Method, Request, RequestInit, Response, Result, Stub};

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let res = route(req, &env).await.or_else(|e| {
        worker::console_error!("{e}");
        Response::error("internal error", 500)
    })?;
    if res.status_code() == 101 {
        return Ok(res); // a WebSocket: its headers are the runtime's
    }
    let mut res = res;
    let h = res.headers_mut();
    // (A response passed through from the assets or a Durable Object may have immutable headers: then it keeps
    // its own, `_headers`' for assets.)
    let csp = ("content-security-policy", api::content_security_policy(false));
    for (name, value) in api::SECURITY_HEADERS.iter().copied().chain([csp]) {
        if !h.has(name).unwrap_or(true) {
            let _ = h.set(name, value);
        }
    }
    Ok(res)
}

async fn route(req: Request, env: &Env) -> Result<Response> {
    let path = req.path();
    match (req.method(), path.as_str()) {
        (Method::Get, "/api/health") => Response::from_json(&api::health("cloudflare")),
        (Method::Post, "/api/session") => session_route(&req, env).await,
        (Method::Get, "/api/sync") => sync(req, env).await,
        (Method::Post, "/api/logout") => logout(&req, env).await,
        (Method::Get, "/api/auth/google") => google_start(&req, env),
        (Method::Get, "/api/auth/google/callback") => google_callback(&req, env).await,
        (_, "/api/join") => groups(req, env).await,
        (_, p) if p == "/api/groups" || p.starts_with("/api/groups/") => groups(req, env).await,
        (Method::Get, p) if p.starts_with("/api/text/") && p.ends_with("/page") => page(&req, env).await,
        (Method::Get, p) if p.starts_with("/text/") => limited_text_file(req, env).await,
        _ => Response::error("no such API route", 404),
    }
}

/// This request's origin (`https://host[:port]`).
fn origin(req: &Request) -> Result<String> {
    Ok(req.url()?.origin().ascii_serialization())
}

/// Cookies are `Secure` except on plain-HTTP local development.
fn secure(req: &Request) -> bool {
    req.url().is_ok_and(|u| u.scheme() == "https")
}

fn same_origin(req: &Request) -> Result<bool> {
    Ok(session::exact_origin(req.headers().get("Origin")?.as_deref(), &origin(req)?))
}

fn cookie(req: &Request, name: &str) -> Option<String> {
    let header = req.headers().get("Cookie").ok().flatten()?;
    session::cookie([header.as_str()], name)
}

fn forbidden() -> Result<Response> {
    Response::error("cross-origin", 403)
}

// ---- accounts (D1) ----

/// The accounts database. Its schema comes from D1 migrations (`migrations/`, applied before each deploy).
fn accounts(env: &Env) -> Result<D1Database> {
    env.d1("ACCOUNTS")
}

fn js(s: &str) -> JsValue {
    JsValue::from_str(s)
}

#[allow(clippy::cast_precision_loss)] // milliseconds since 1970 are far below 2^53
fn js_int(n: i64) -> JsValue {
    JsValue::from_f64(n as f64)
}

/// The session cookie's owner, if the session hasn't expired.
async fn session_owner(db: &D1Accounts, req: &Request) -> Result<Option<String>> {
    let token = cookie(req, session::COOKIE);
    sql::session_owner(db, token.as_deref(), now_ms()).await.map_err(object::rust)
}

fn providers(env: &Env) -> &'static [&'static str] {
    if google_config(env).ok().flatten().is_some() {
        &["google"]
    } else {
        &[]
    }
}

/// `POST /api/session` (`api::accounts::open_session`).
async fn session_route(req: &Request, env: &Env) -> Result<Response> {
    if !same_origin(req)? {
        return forbidden();
    }
    let db = D1Accounts(accounts(env)?);
    let token = cookie(req, session::COOKIE);
    let s = sql::open_session(&db, token.as_deref(), now_ms()).await.map_err(object::rust)?;
    let mut res = Response::from_json(&session::session_json(&s.owner, s.account.as_ref(), providers(env)))?;
    res.headers_mut().append("Set-Cookie", &session::session_cookie(&s.token, secure(req)))?;
    Ok(res)
}

/// `POST /api/logout[?everywhere=1]`.
async fn logout(req: &Request, env: &Env) -> Result<Response> {
    if !same_origin(req)? {
        return forbidden();
    }
    let db = D1Accounts(accounts(env)?);
    let token = cookie(req, session::COOKIE);
    if req.url()?.query_pairs().any(|(k, _)| k == "everywhere") {
        sql::logout_everywhere(&db, &Spaces(env), token.as_deref(), now_ms()).await.map_err(object::rust)?;
    } else {
        sql::logout(&db, token.as_deref()).await.map_err(object::rust)?;
    }
    let mut res = Response::empty()?.with_status(204);
    res.headers_mut().append("Set-Cookie", &session::clear_session_cookie(secure(req)))?;
    Ok(res)
}

// ---- spaces ----

fn space_stub(env: &Env, space: &str) -> Result<Stub> {
    env.durable_object("SPACES")?.id_from_name(space)?.get_stub()
}

/// `GET /api/sync?space=`: authenticate, check the role, then hand the WebSocket upgrade to the space.
async fn sync(req: Request, env: &Env) -> Result<Response> {
    if !same_origin(&req)? {
        return forbidden();
    }
    let db = D1Accounts(accounts(env)?);
    let Some(owner) = session_owner(&db, &req).await? else {
        return Response::error("no session", 401);
    };
    let space = req.url()?.query_pairs().find(|(k, _)| k == "space").map(|(_, v)| v.into_owned());
    let space = space.unwrap_or_else(|| owner.clone());
    if !api::check::valid_id(&space) {
        return Response::error("bad space", 400);
    }
    let account = sql::owner_identity(&db, &owner).await.map_err(object::rust)?.is_some();
    // An early refusal; the Durable Object checks again when it accepts the socket.
    if groups::role_of(&db, &space, &owner).await.map_err(object::rust)?.is_none() {
        return Response::error("not a member", 403);
    }
    let headers = Headers::new();
    for name in ["Upgrade", "Connection", "Sec-WebSocket-Key", "Sec-WebSocket-Version"] {
        if let Some(v) = req.headers().get(name)? {
            headers.set(name, &v)?;
        }
    }
    headers.set("x-owner", &owner)?;
    headers.set("x-space", &space)?;
    if account {
        headers.set("x-account", "1")?;
    }
    let mut init = RequestInit::new();
    init.with_headers(headers);
    space_stub(env, &space)?.fetch_with_request(Request::new_with_init("https://space/sync", &init)?).await
}

/// `space::Value` rows over D1.
struct D1Accounts(D1Database);

fn d1_error(e: &worker::Error) -> space::Error {
    space::Error::from_message(e.to_string())
}

fn js_value(v: &Value) -> JsValue {
    match v {
        Value::Null => JsValue::NULL,
        Value::Int(n) => js_int(*n),
        Value::Text(s) => js(s),
    }
}

impl groups::AccountsDb for D1Accounts {
    async fn exec(&self, sql: &str, params: Vec<Value>) -> std::result::Result<(), space::Error> {
        let params: Vec<JsValue> = params.iter().map(js_value).collect();
        let stmt = self.0.prepare(sql).bind(&params).map_err(|e| d1_error(&e))?;
        stmt.run().await.map(drop).map_err(|e| d1_error(&e))
    }

    async fn query(&self, sql: &str, params: Vec<Value>) -> std::result::Result<Vec<Vec<Value>>, space::Error> {
        let params: Vec<JsValue> = params.iter().map(js_value).collect();
        let stmt = self.0.prepare(sql).bind(&params).map_err(|e| d1_error(&e))?;
        let rows = stmt.raw::<serde_json::Value>().await.map_err(|e| d1_error(&e))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .map(|v| match v {
                        serde_json::Value::String(s) => Value::Text(s),
                        serde_json::Value::Number(n) => Value::Int(n.as_i64().unwrap_or_default()),
                        _ => Value::Null,
                    })
                    .collect()
            })
            .collect())
    }
}

/// `/api/groups...` and `/api/join` (`api::groups`).
async fn groups(mut req: Request, env: &Env) -> Result<Response> {
    if req.method() != Method::Get && !same_origin(&req)? {
        return forbidden();
    }
    let db = D1Accounts(accounts(env)?);
    let Some(owner) = session_owner(&db, &req).await? else { return Response::error("no session", 401) };
    let body = req.text().await.unwrap_or_default();
    let (method, path) = (req.method().to_string(), req.path());
    let path = path.trim_start_matches("/api");
    let reply = groups::handle(&db, &owner, &method, path, &body, now_ms()).await.map_err(object::rust)?;
    for (space, who) in &reply.kicks {
        let url = format!("https://space/kick?owner={}&space={}", google::enc(who), google::enc(space));
        let mut init = RequestInit::new();
        init.with_method(Method::Post);
        space_stub(env, space)?.fetch_with_request(Request::new_with_init(&url, &init)?).await?;
    }
    Ok(Response::from_json(&reply.body)?.with_status(reply.status))
}

/// Signing in's work in the Durable Objects (`api::accounts::Spaces`).
struct Spaces<'a>(&'a Env);

impl sql::Spaces for Spaces<'_> {
    async fn merge(&self, from: &str, into: &str, _now: i64) -> std::result::Result<usize, space::Error> {
        merge(self.0, from, into).await.map_err(|e| space::Error::Storage(e.to_string()))
    }

    async fn reassign(&self, space: &str, from: &str, to: &str, _now: i64) -> std::result::Result<(), space::Error> {
        reassign(self.0, space, from, to).await.map_err(|e| space::Error::Storage(e.to_string()))
    }

    async fn kick(&self, space: &str, owner: &str) -> std::result::Result<(), space::Error> {
        kick(self.0, space, owner).await.map_err(|e| space::Error::Storage(e.to_string()))
    }
}

/// Close `owner`'s sockets in `space` (its Durable Object's `/kick`).
async fn kick(env: &Env, space: &str, owner: &str) -> Result<()> {
    let mut init = RequestInit::new();
    init.with_method(Method::Post);
    let url = format!("https://space/kick?owner={}", google::enc(owner));
    space_stub(env, space)?.fetch_with_request(Request::new_with_init(&url, &init)?).await.map(drop)
}

/// Copy anonymous owner `from`'s live data (its personal space) into `into`'s personal space.
async fn merge(env: &Env, from: &str, into: &str) -> Result<usize> {
    let url = format!("https://space/export?owner={}", google::enc(from));
    let mut res = space_stub(env, from)?.fetch_with_str(&url).await?;
    let rows: Vec<ops::Row> = res.json().await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let body = serde_json::json!({ "owner": into, "from": from, "rows": rows });
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_body(Some(js(&body.to_string())));
    let mut res =
        space_stub(env, into)?.fetch_with_request(Request::new_with_init("https://space/merge", &init)?).await?;
    if res.status_code() != 200 {
        return Err(worker::Error::RustError(format!("merge: HTTP {}: {}", res.status_code(), res.text().await?)));
    }
    let n: usize = res.json().await?;
    worker::console_log!("merged {n} changes from anonymous owner {from} into {into}");
    Ok(n)
}

/// `from`'s comments in group `space` become `to`'s, then `from`'s sockets there are closed.
async fn reassign(env: &Env, space: &str, from: &str, to: &str) -> Result<()> {
    let body = serde_json::json!({ "space": space, "from": from, "to": to });
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_body(Some(js(&body.to_string())));
    let stub = space_stub(env, space)?;
    let res = stub.fetch_with_request(Request::new_with_init("https://space/reassign", &init)?).await?;
    if res.status_code() != 200 {
        return Err(worker::Error::RustError(format!("reassign in {space}: HTTP {}", res.status_code())));
    }
    kick(env, space, from).await
}

// ---- Sign in with Google ----

/// From the `GOOGLE_CLIENT_ID` / `GOOGLE_CLIENT_SECRET` secrets (both or neither). `GOOGLE_AUTH_URL` /
/// `GOOGLE_TOKEN_URL` override the endpoints (for local tests).
fn google_config(env: &Env) -> Result<Option<Google>> {
    let get = |name: &str| env.secret(name).or_else(|_| env.var(name)).ok().map(|v| v.to_string());
    let mut g = match (get("GOOGLE_CLIENT_ID"), get("GOOGLE_CLIENT_SECRET")) {
        (Some(id), Some(secret)) => Google::new(id, secret),
        (None, None) => return Ok(None),
        _ => return Err(worker::Error::RustError("set both GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET".into())),
    };
    if let Some(u) = get("GOOGLE_AUTH_URL") {
        g.auth_url = u;
    }
    if let Some(u) = get("GOOGLE_TOKEN_URL") {
        g.token_url = u;
    }
    Ok(Some(g))
}

fn callback_url(req: &Request, env: &Env) -> Result<String> {
    let public = env.var("PUBLIC_URL").ok().map(|v| v.to_string()).filter(|v| !v.is_empty());
    Ok(google::callback_url(&public.map_or_else(|| origin(req), Ok)?))
}

fn redirect(to: &str, cookies: &[String]) -> Result<Response> {
    let headers = Headers::new();
    headers.set("Location", to)?;
    for c in cookies {
        headers.append("Set-Cookie", c)?;
    }
    Ok(Response::empty()?.with_status(302).with_headers(headers))
}

/// `GET /api/auth/google?return=#hash`: off to Google's consent screen.
fn google_start(req: &Request, env: &Env) -> Result<Response> {
    let Some(g) = google_config(env)? else { return Response::error("sign-in is not configured", 404) };
    let ret = req.url()?.query_pairs().find(|(k, _)| k == "return").map(|(_, v)| v.into_owned()).unwrap_or_default();
    let (url, flow) = google::start(&g, &callback_url(req, env)?, &ret).map_err(object::rust)?;
    redirect(&url, &[google::flow_cookie(&flow, 600, secure(req))])
}

/// `GET /api/auth/google/callback`: finish signing in, then back to the app.
async fn google_callback(req: &Request, env: &Env) -> Result<Response> {
    let Some(g) = google_config(env)? else { return Response::error("sign-in is not configured", 404) };
    let flow = cookie(req, google::FLOW_COOKIE).unwrap_or_default();
    let (state, verifier, ret) = google::parse_flow(&flow);
    let clear_flow = google::flow_cookie("", 0, secure(req));
    let fail = |code: &str| redirect(&format!("/?auth_error={code}{ret}"), std::slice::from_ref(&clear_flow));
    let query = |name: &str| req.url().ok()?.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    if query("error").is_some() {
        return fail("cancelled");
    }
    let (Some(code), Some(state), Some(verifier)) = (query("code"), state, verifier) else { return fail("expired") };
    if query("state").as_deref() != Some(state) {
        return fail("expired");
    }
    let form = google::token_form(&g, &code, &callback_url(req, env)?, verifier);
    let token = match exchange(&g.token_url, &google::form_body(&form)).await {
        Ok(t) => t,
        Err(e) => {
            worker::console_warn!("google token exchange: {e}");
            return fail("provider");
        }
    };
    let identity = match google::identity_from(&token.id_token, &g.client_id, now_ms() / 1000) {
        Ok(i) => i,
        Err(code) => return fail(code),
    };
    match sign_in(req, env, &identity).await {
        Ok(token) => redirect(&format!("/{ret}"), &[clear_flow.clone(), session::session_cookie(&token, secure(req))]),
        Err(e) => {
            worker::console_error!("sign-in: {e}");
            fail("internal")
        }
    }
}

async fn exchange(token_url: &str, body: &str) -> Result<TokenResponse> {
    let headers = Headers::new();
    headers.set("Content-Type", "application/x-www-form-urlencoded")?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_headers(headers).with_body(Some(js(body)));
    let mut res = Fetch::Request(Request::new_with_init(token_url, &init)?).send().await?;
    if res.status_code() != 200 {
        return Err(worker::Error::RustError(format!("HTTP {}: {}", res.status_code(), res.text().await?)));
    }
    res.json().await
}

/// Sign in (`api::accounts::sign_in_with`); returns the new session's token.
async fn sign_in(req: &Request, env: &Env, identity: &Identity) -> Result<String> {
    let db = D1Accounts(accounts(env)?);
    let token = cookie(req, session::COOKIE);
    sql::sign_in_with(&db, &Spaces(env), token.as_deref(), identity, now_ms()).await.map_err(object::rust)
}

/// `GET /api/text/<id>/page?from=<slot>&to=<slot>`: slots `from..=to` of a limited text, as `{books: [book file
/// parts]}`, if they fit its limits (`api::pages`); `no-store`, since a device may keep only what it shows.
async fn page(req: &Request, env: &Env) -> Result<Response> {
    let path = req.path();
    let id = path.trim_start_matches("/api/text/").trim_end_matches("/page");
    let url = req.url()?;
    let arg = |k: &str| url.query_pairs().find(|(n, _)| n == k).and_then(|(_, v)| v.parse::<usize>().ok());
    let (Some(from), Some(to)) = (arg("from"), arg("to")) else { return Response::error("bad range", 400) };
    if !texts::ensure(env, id).await? {
        return Response::error("no such limited text", 404);
    }
    let parts = match texts::with(|t| t.page(id, from, to)) {
        Ok(parts) => parts,
        Err(e) => {
            let (status, message) = e.status();
            return Response::error(message, status);
        }
    };
    let mut books = vec![];
    for p in &parts {
        let book = texts::book(env, id, p.book).await?;
        books.push(api::pages::slice_book(&book, p));
    }
    let res = Response::from_json(&serde_json::json!({ "books": books }))?;
    res.headers().set("cache-control", "no-store")?;
    Ok(res)
}

/// A file of a limited text's directory (wrangler.toml's `run_worker_first` sends them here): its manifest and
/// index hold no words and are served; its book files are not.
async fn limited_text_file(req: Request, env: &Env) -> Result<Response> {
    let path = req.path();
    let file = path.rsplit('/').next().unwrap_or_default();
    if file == "manifest.json" || file.starts_with("index.") {
        return env.assets("ASSETS")?.fetch_request(req).await;
    }
    Response::error("not found", 404)
}
