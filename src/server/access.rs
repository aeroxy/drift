//! Access control for the web page, the REST API and browser clients on `/ws`.
//! Drift peers are authenticated by their own handshake in `ws_handler`.

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Request, State},
    http::{
        HeaderMap, StatusCode,
        header::{COOKIE, HOST, ORIGIN, RETRY_AFTER, SET_COOKIE},
        uri::Authority,
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use subtle::ConstantTimeEq;

use crate::config::AppConfig;
use crate::crypto::handshake::generate_nonce;
use crate::server::{
    AppState,
    password_guard::{Attempt, client_address, cooldown_message},
};

pub struct WebAccess {
    password: Option<String>,
    hostname: String,
    /// Handed out at sign-in. New on every start, so a restart signs everyone out.
    token: String,
    /// Browsers share cookies between all ports of a host, so the name carries the
    /// port to keep two drifts on one machine from signing each other out.
    cookie_name: String,
}

impl WebAccess {
    pub fn new(config: &AppConfig, port: u16) -> Self {
        Self {
            password: config.password.clone(),
            hostname: config.hostname.clone(),
            token: generate_nonce()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            cookie_name: format!("drift_session_{port}"),
        }
    }

    /// True when the request may use the API: no password is set, or it carries the
    /// session cookie.
    pub fn is_signed_in(&self, headers: &HeaderMap) -> bool {
        self.password.is_none()
            || headers
                .get_all(COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(';'))
                .filter_map(|pair| pair.trim().split_once('='))
                .any(|(name, value)| name == self.cookie_name && secret_eq(value, &self.token))
    }
}

fn secret_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

#[derive(Deserialize)]
pub struct LoginParams {
    password: String,
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(access): Extension<Arc<WebAccess>>,
    headers: HeaderMap,
    Json(params): Json<LoginParams>,
) -> Response {
    if let Some(ref password) = access.password {
        let client = client_address(peer, &headers, state.config.trust_proxy);
        let attempt = state
            .password_guard
            .attempt(client, || secret_eq(&params.password, password));
        match attempt {
            Attempt::Accepted => {}
            Attempt::Wrong => return StatusCode::UNAUTHORIZED.into_response(),
            Attempt::CoolingDown(seconds) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(RETRY_AFTER, seconds.to_string())],
                    cooldown_message(seconds),
                )
                    .into_response();
            }
        }
    }
    // drift itself only speaks HTTP, so an HTTPS page means a TLS reverse proxy.
    let https = headers
        .get(ORIGIN)
        .is_some_and(|origin| origin.as_bytes().starts_with(b"https://"));
    let cookie = format!(
        "{}={}; Path=/; HttpOnly; SameSite=Strict{}",
        access.cookie_name,
        access.token,
        if https { "; Secure" } else { "" }
    );
    (StatusCode::NO_CONTENT, [(SET_COOKIE, cookie)]).into_response()
}

/// Middleware for the API routes: 401 until the browser has signed in.
pub async fn require_sign_in(
    State(access): State<Arc<WebAccess>>,
    req: Request,
    next: Next,
) -> Response {
    if !access.is_signed_in(req.headers()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

/// Middleware for all routes: only drift's own page may talk to it from a browser.
pub async fn same_origin_only(
    State(access): State<Arc<WebAccess>>,
    req: Request,
    next: Next,
) -> Response {
    let headers = req.headers();
    let origin = headers.get(ORIGIN);

    // Browsers always send Origin on a WebSocket upgrade. Without one the client is a
    // drift peer, which may arrive through a reverse proxy under any host name.
    if origin.is_none() && req.uri().path() == "/ws" {
        return next.run(req).await;
    }

    let host = headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    if let Some(origin) = origin {
        let authority = origin.to_str().ok().and_then(|o| o.split_once("://"));
        if !authority.is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host)) {
            return (
                StatusCode::FORBIDDEN,
                "Cross-origin request refused. Behind a reverse proxy, forward the original Host header.",
            )
                .into_response();
        }
    }

    // Catches what Origin misses: embedded API URLs, as in <img src>, send none, and it
    // is compared without the scheme. Links to the page are fine.
    let other_site = headers
        .get("sec-fetch-site")
        .is_some_and(|site| site == "cross-site" || site == "same-site");
    let path = req.uri().path();
    if other_site && (path == "/ws" || path.starts_with("/api/")) {
        return (StatusCode::FORBIDDEN, "Cross-origin request refused.").into_response();
    }

    // A site can point its own domain at a private address, which makes it same-origin
    // with drift. With a password that gains it nothing; without one, only answer to
    // names that public DNS cannot serve.
    if access.password.is_none() && !is_local_name(host, &access.hostname) {
        return (
            StatusCode::FORBIDDEN,
            "Without --password, drift only answers to an IP address, localhost or a local host name.",
        )
            .into_response();
    }

    next.run(req).await
}

fn is_local_name(host: &str, own_hostname: &str) -> bool {
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    let name = authority.host().trim_end_matches('.').to_ascii_lowercase();
    name.starts_with('[') // IPv6 literal
        || name.parse::<Ipv4Addr>().is_ok()
        || !name.contains('.')
        || name.ends_with(".localhost")
        || name.ends_with(".local")
        || name.eq_ignore_ascii_case(own_hostname)
}

#[cfg(test)]
mod tests {
    use super::is_local_name;

    #[test]
    fn local_names() {
        for host in [
            "localhost",
            "localhost:8000",
            "LOCALHOST.:8000",
            "app.localhost:8000",
            "127.0.0.1:8000",
            "192.168.0.2",
            "[::1]:8000",
            "[::ffff:192.168.0.2]:8000",
            "my-laptop:8000",
            "my-laptop.local:8000",
            "Box.Corp.Example:8000",
        ] {
            assert!(is_local_name(host, "box.corp.example"), "{host}");
        }
        for host in [
            "",
            "example.com",
            "example.com:8000",
            "localhost.example.com",
            "127.0.0.1.example.com:8000",
            "my-laptop.local.example.com",
            "notlocal.example",
            "box.corp.example.com",
        ] {
            assert!(!is_local_name(host, "box.corp.example"), "{host}");
        }
    }
}
