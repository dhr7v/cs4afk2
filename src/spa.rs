//! Embedded phone SPA. Served at `/` by the HTTPS server; the pairing key is
//! carried in the URL fragment (`/#key`) so it never lands in a query string
//! or referrer, and the SPA sends it as the `X-CS2AFK-Key` header.
//!
//! The page polls `/status` and opens an SSE `/events` stream for live state,
//! renders a big Accept button, and posts `{event_id}` to `/accept`. On a
//! 409 (stale target) it re-syncs; on 503 (capture error) it shows the error.

pub const INDEX_HTML: &str = include_str!("../phone.html");

/// Build the URL the phone scans: scheme + host:port + `#key`.
pub fn phone_url(host: &str, port: u16, key: &str) -> String {
    format!("https://{host}:{port}/#{key}")
}