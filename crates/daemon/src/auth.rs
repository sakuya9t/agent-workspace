use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use uuid::Uuid;

use crate::api::AppState;
use crate::util::now_millis;

/// A 256-bit opaque bearer token (two v4 UUIDs of CSPRNG entropy).
pub fn gen_device_token() -> String {
    format!(
        "{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

/// A shorter, human-typeable enrollment secret (128-bit).
pub fn gen_enrollment_token() -> String {
    Uuid::new_v4().simple().to_string()
}

pub fn gen_server_id() -> String {
    Uuid::new_v4().to_string()
}

/// Which listener a request arrived on. Traffic relayed in through the tunnel
/// listener must NEVER inherit loopback trust even though it lands on loopback,
/// so the listener stamps this and the trust decision consults it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerKind {
    /// The daemon's own bind address (loopback here is a genuine local client
    /// or an SSH port-forward — trusted).
    Primary,
    /// The relay tunnel listener: connections are spliced in from remote
    /// clients over the relay and only *appear* local. Never loopback-trusted.
    Tunnel,
}

/// Where a session process with no agent token in its environment asks for
/// its own (see `SessionManager::claim_agent_access`). The one agent route
/// that takes no token.
pub const AGENT_CLAIM_ROUTE: &str = "/api/agent/claim";

/// The single loopback-trust decision, computed once by [`require_auth`] and
/// stamped on the request so loopback-only handlers (e.g. the enrollment-token
/// endpoint) read it instead of re-deriving trust from the raw peer address.
#[derive(Debug, Clone, Copy)]
pub struct LoopbackTrust(pub bool);

/// Auth policy:
/// - `/health`, static assets, and the auth bootstrap endpoints are public. So
///   are previewed pages, whose address holds a ticket.
/// - A page without an origin (`Origin: null`) gets nothing else under `/api`.
/// - Loopback connections (localhost, and SSH local port-forwards, which
///   terminate on loopback of the remote host) are trusted without a token —
///   but ONLY on the primary listener. Relayed traffic (tunnel listener) is
///   never loopback-trusted even though it arrives on loopback.
/// - Every other connection must present a valid device bearer token
///   (Authorization: Bearer <token>, or `?access_token=` for WebSocket).
pub async fn require_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    // CORS preflight must pass through untouched.
    if req.method() == Method::OPTIONS {
        return next.run(req).await;
    }

    // The one trust decision: loopback peer AND not the relay tunnel listener.
    let kind = req
        .extensions()
        .get::<ListenerKind>()
        .copied()
        .unwrap_or(ListenerKind::Primary);
    let trusted = peer_is_loopback(&req) && kind != ListenerKind::Tunnel;
    req.extensions_mut().insert(LoopbackTrust(trusted));

    let path = req.uri().path().to_string();
    // A page without an origin is a sandboxed one: an HTML preview, whose
    // scripts must not get this API, least of all through loopback trust. CORS
    // doesn't stop them, being open to any origin. No client of ours sends
    // `null`. The page's own files are under the preview route.
    if path.starts_with("/api") && !is_preview(&path) && has_null_origin(&req) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "a sandboxed page can't use this API" })),
        )
            .into_response();
    }
    if is_public(&path) {
        return next.run(req).await;
    }

    // A session process whose environment has no agent token asks for its
    // own. It names its pid, so it must be on this host; the daemon then finds
    // the session by the process's parents, never by anything the caller
    // claims. Loopback callers already hold the whole client API, so this
    // gives them nothing new.
    if path == AGENT_CLAIM_ROUTE {
        if trusted {
            return next.run(req).await;
        }
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "unauthorized",
                "hint": "a session's agent token can be claimed only from the daemon's own host"
            })),
        )
            .into_response();
    }

    // The agent routes answer one session's own processes, and only to the
    // token the daemon put in that session's environment: it is what names the
    // caller. Neither loopback trust nor a device token stands in for it, and
    // the token opens nothing else.
    if is_agent_route(&path) {
        if let Some(token) = extract_token(&req) {
            if let Ok(Some(session)) = state.manager.db().session_for_agent_token(&token) {
                req.extensions_mut().insert(crate::api::AgentSession(session));
                return next.run(req).await;
            }
        }
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "unauthorized",
                "hint": "agent routes take the ASM_AGENT_TOKEN of a session's environment"
            })),
        )
            .into_response();
    }

    if trusted {
        return next.run(req).await;
    }

    if let Some(token) = extract_token(&req) {
        if let Ok(Some(dev)) = state.manager.db().device_by_token(&token) {
            let _ = state.manager.db().touch_device(&dev.id, now_millis());
            return next.run(req).await;
        }
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized", "hint": "enroll this device to obtain a token" })),
    )
        .into_response()
}

fn is_agent_route(path: &str) -> bool {
    path == "/api/agent" || path.starts_with("/api/agent/")
}

fn is_public(path: &str) -> bool {
    !path.starts_with("/api")
        || path == "/api/auth/status"
        || path == "/api/auth/enroll"
        // The ticket in the path is the credential.
        || is_preview(path)
}

fn is_preview(path: &str) -> bool {
    path.starts_with(crate::api::page_preview::ROUTE_PREFIX)
}

fn has_null_origin(req: &Request) -> bool {
    req.headers().get("origin").is_some_and(|o| o == "null")
}

fn peer_is_loopback(req: &Request) -> bool {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().is_loopback())
        .unwrap_or(false)
}

fn extract_token(req: &Request) -> Option<String> {
    if let Some(h) = req.headers().get("authorization") {
        if let Ok(s) = h.to_str() {
            if let Some(rest) = s.strip_prefix("Bearer ") {
                return Some(rest.trim().to_string());
            }
        }
    }
    // WebSocket clients (browsers) cannot set headers; accept a query param.
    if let Some(q) = req.uri().query() {
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("access_token=") {
                return Some(v.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_paths() {
        assert!(is_public("/health"));
        assert!(is_public("/"));
        assert!(is_public("/assets/index.js"));
        assert!(is_public("/api/auth/status"));
        assert!(is_public("/api/auth/enroll"));
        assert!(is_public("/api/preview/ticket/a.html"));
        assert!(!is_public("/api/previews"));
        assert!(!is_public("/api/sessions"));
        assert!(!is_public("/api/auth/devices"));
        assert!(!is_public("/api/sessions/abc/stream"));
    }

    #[test]
    fn tokens_are_unique_and_sized() {
        let a = gen_device_token();
        let b = gen_device_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 64); // two 32-char simple UUIDs
        assert_eq!(gen_enrollment_token().len(), 32);
    }
}
