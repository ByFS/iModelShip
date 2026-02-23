//! Frontend: serves the embedded single-page HTML.

use axum::response::Html;

/// The embedded `static/index.html`.
pub const INDEX: &str = include_str!("../static/index.html");

/// Serve the SPA entry point.
pub async fn serve() -> Html<&'static str> {
    Html(INDEX)
}
