//! Sign in with Google (flow and rules: `api::google`, `api::accounts`).

use crate::sync::{blocking, internal, new_session_cookie, now_ms, same_origin, session_token, AppState};
pub use api::google::Google;
use api::google::{callback_url as callback_for, flow_cookie as flow_value, parse_flow, TokenResponse};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::sync::Arc;

fn redirect(to: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, to.to_string())]).into_response()
}

/// Where Google sends the user back: `--public-url`, else this request's own origin.
fn callback_url(st: &AppState, headers: &HeaderMap) -> String {
    let origin = st.public_url.clone().unwrap_or_else(|| {
        let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost");
        format!("{}://{host}", if st.secure_cookies { "https" } else { "http" })
    });
    callback_for(&origin)
}

fn flow_cookie(st: &AppState, value: &str, max_age: u32) -> HeaderValue {
    HeaderValue::from_str(&flow_value(value, max_age, st.secure_cookies))
        .unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    api::session::cookie(headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()), name)
}

#[derive(Deserialize)]
pub struct StartQuery {
    #[serde(rename = "return", default)]
    ret: String,
}

/// `GET /api/auth/google`: off to Google's consent screen.
pub async fn google_start(State(st): State<Arc<AppState>>, headers: HeaderMap, q: Query<StartQuery>) -> Response {
    let Some(g) = &st.google else { return (StatusCode::NOT_FOUND, "sign-in is not configured").into_response() };
    let (url, flow) = match api::google::start(g, &callback_url(&st, &headers), &q.ret) {
        Ok(x) => x,
        Err(e) => return internal(&e),
    };
    let mut res = redirect(&url);
    res.headers_mut().insert(header::SET_COOKIE, flow_cookie(&st, &flow, 600));
    res
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// `GET /api/auth/google/callback`: finish signing in, then back to the app.
pub async fn google_callback(State(st): State<Arc<AppState>>, headers: HeaderMap, q: Query<CallbackQuery>) -> Response {
    let Some(g) = st.google.clone() else {
        return (StatusCode::NOT_FOUND, "sign-in is not configured").into_response();
    };
    let flow = cookie(&headers, api::google::FLOW_COOKIE).unwrap_or_default();
    let (state, verifier, ret) = parse_flow(&flow);
    let fail = |code: &str| {
        let mut res = redirect(&format!("/?auth_error={code}{ret}"));
        res.headers_mut().insert(header::SET_COOKIE, flow_cookie(&st, "", 0));
        res
    };
    if q.error.is_some() {
        return fail("cancelled");
    }
    let (Some(code), Some(state), Some(verifier)) = (q.code.clone(), state, verifier) else { return fail("expired") };
    if q.state.as_deref() != Some(state) {
        return fail("expired");
    }
    let form = api::google::token_form(&g, &code, &callback_url(&st, &headers), verifier);
    let token_url = g.token_url.clone();
    let token = blocking(move || -> Result<TokenResponse, space::Error> {
        let form: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
        // Bounded, so a stalled provider can't hold a blocking thread.
        let agent: ureq::Agent =
            ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(15))).build().into();
        let mut res = agent.post(&token_url).send_form(form).map_err(|e| e.to_string())?;
        Ok(res.body_mut().read_json::<TokenResponse>().map_err(|e| e.to_string())?)
    })
    .await;
    let token = match token {
        Ok(Ok(t)) => t,
        Ok(Err(e)) | Err(e) => {
            tracing::warn!("google token exchange: {e}");
            return fail("provider");
        }
    };
    let identity = match api::google::identity_from(&token.id_token, &g.client_id, now_ms() / 1000) {
        Ok(i) => i,
        Err(code) => return fail(code),
    };
    let db = crate::groups::Accounts(st.store.clone());
    let spaces = Spaces(st.clone());
    let old = session_token(&headers);
    let token = match api::accounts::sign_in_with(&db, &spaces, old.as_deref(), &identity, now_ms()).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("sign-in: {e}");
            return fail("internal");
        }
    };
    let mut res = redirect(&format!("/{ret}"));
    res.headers_mut().append(header::SET_COOKIE, flow_cookie(&st, "", 0));
    if let Ok(v) = HeaderValue::from_str(&new_session_cookie(&st, &token)) {
        res.headers_mut().append(header::SET_COOKIE, v);
    }
    res
}

/// Signing in's work in the spaces (`api::accounts::Spaces`): the store's merge and reassign, which publish their
/// changes to the hub, and kicks through the hub.
struct Spaces(Arc<AppState>);

impl api::accounts::Spaces for Spaces {
    async fn merge(&self, from: &str, into: &str, now: i64) -> Result<usize, space::Error> {
        let (store, f, i) = (self.0.store.clone(), from.to_string(), into.to_string());
        // Personal spaces: the space id is the owner id.
        let n = blocking(move || store.merge(&f, &f, &i, &i, now)).await??;
        tracing::info!("merged {n} changes from anonymous owner {from} into {into}");
        Ok(n)
    }

    async fn reassign(&self, space: &str, from: &str, to: &str, now: i64) -> Result<(), space::Error> {
        let (store, s, f, t) = (self.0.store.clone(), space.to_string(), from.to_string(), to.to_string());
        blocking(move || store.reassign_author(&s, &f, &t, now)).await??;
        self.0.hub.kick(space, from);
        Ok(())
    }

    #[allow(clippy::unused_async_trait_impl)] // the hub is synchronous
    async fn kick(&self, space: &str, owner: &str) -> Result<(), space::Error> {
        self.0.hub.kick(space, owner);
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct LogoutQuery {
    /// End every session of this owner, not just this one.
    #[serde(default)]
    everywhere: Option<String>,
}

/// `POST /api/logout[?everywhere=1]`.
pub async fn logout(State(st): State<Arc<AppState>>, headers: HeaderMap, q: Query<LogoutQuery>) -> Response {
    if !same_origin(&st, &headers) {
        return (StatusCode::FORBIDDEN, "cross-origin").into_response();
    }
    let db = crate::groups::Accounts(st.store.clone());
    let token = session_token(&headers);
    let ended = if q.everywhere.is_some() {
        api::accounts::logout_everywhere(&db, &Spaces(st.clone()), token.as_deref(), now_ms()).await.map(drop)
    } else {
        api::accounts::logout(&db, token.as_deref()).await
    };
    if let Err(e) = ended {
        return internal(&e);
    }
    let clear = api::session::clear_session_cookie(st.secure_cookies);
    ([(header::SET_COOKIE, clear)], StatusCode::NO_CONTENT).into_response()
}
