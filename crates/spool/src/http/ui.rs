//! Read-only web UI served at `/ui`.
//!
//! The page is static and embedded in the binary; it carries no data and is
//! served without authentication. The browser asks the user for a bearer token
//! (kept in `sessionStorage`) and calls the regular REST API with it, so every
//! request goes through the same authentication and prefix permissions.

use axum::Router;
use axum::http::HeaderValue;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

const INDEX_HTML: &str = include_str!("ui/index.html");
const PREVIEW_JS: &str = include_str!("ui/preview.js");
const APP_JS: &str = include_str!("ui/app.js");
const THEME_JS: &str = include_str!("ui/theme.js");
const APP_CSS: &str = include_str!("ui/app.css");
const ICON_SVG: &str = include_str!("ui/icon.svg");
/// Instrument Sans (SIL OFL 1.1, see `ui/OFL-instrument-sans.txt`).
const FONT_WOFF2: &[u8] = include_bytes!("ui/instrument-sans.woff2");

/// Scripts, styles and fetches only from this origin; images may also use
/// `blob:` URLs for client-side image previews; fonts from this origin; no
/// inline code, no framing, no forms, no plugins.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                   connect-src 'self'; img-src 'self' blob:; font-src 'self'; base-uri 'none'; \
                   form-action 'none'; frame-ancestors 'none'";

/// Routes for the UI. Generic over state so it can merge into the app router.
pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(
            "/ui",
            get(|| async { asset("text/html; charset=utf-8", INDEX_HTML) }),
        )
        .route(
            "/ui/",
            get(|| async { asset("text/html; charset=utf-8", INDEX_HTML) }),
        )
        .route(
            "/ui/preview.js",
            get(|| async { asset("text/javascript; charset=utf-8", PREVIEW_JS) }),
        )
        .route(
            "/ui/app.js",
            get(|| async { asset("text/javascript; charset=utf-8", APP_JS) }),
        )
        .route(
            "/ui/theme.js",
            get(|| async { asset("text/javascript; charset=utf-8", THEME_JS) }),
        )
        .route(
            "/ui/app.css",
            get(|| async { asset("text/css; charset=utf-8", APP_CSS) }),
        )
        .route(
            "/ui/icon.svg",
            get(|| async { asset("image/svg+xml", ICON_SVG) }),
        )
        .route(
            "/ui/instrument-sans.woff2",
            get(|| async { asset("font/woff2", FONT_WOFF2) }),
        )
}

fn asset(content_type: &'static str, body: impl Into<axum::body::Body>) -> Response {
    (
        [
            (CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP)),
            (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (X_FRAME_OPTIONS, HeaderValue::from_static("DENY")),
            (REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
            (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        body.into(),
    )
        .into_response()
}
