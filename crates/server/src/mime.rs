//! Content-Type for static files, by extension.

use std::path::Path;

use axum::http::HeaderValue;

/// Where `mime_guess` lags the current registrations for types a website
/// serves: JavaScript (RFC 9239), the `font/*` types (RFC 8081), source maps
/// (JSON) and MPEG transport stream segments (HLS video).
const OVERRIDES: &[(&str, &str)] = &[
    ("cjs", "text/javascript"),
    ("js", "text/javascript"),
    ("map", "application/json"),
    ("mjs", "text/javascript"),
    ("otf", "font/otf"),
    ("ts", "video/mp2t"),
    ("woff", "font/woff"),
];

/// Content-Type for `path`, from its extension (case-insensitive). Text types
/// are labelled UTF-8; unknown extensions are `application/octet-stream`.
pub fn content_type(path: &Path) -> HeaderValue {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let essence = OVERRIDES
        .iter()
        .find(|(e, _)| e.eq_ignore_ascii_case(ext))
        .map_or_else(
            || {
                mime_guess::from_ext(ext)
                    .first_or_octet_stream()
                    .essence_str()
                    .to_owned()
            },
            |(_, t)| (*t).to_owned(),
        );
    let value = if essence.starts_with("text/") {
        format!("{essence}; charset=utf-8")
    } else {
        essence
    };
    HeaderValue::try_from(value)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

/// Whether `path` is an HTML page (`.html` / `.htm`, any case): those get the
/// client injected.
pub fn is_html(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types() {
        let cases = [
            ("a.html", "text/html; charset=utf-8"),
            ("a.css", "text/css; charset=utf-8"),
            ("a.js", "text/javascript; charset=utf-8"),
            ("a.mjs", "text/javascript; charset=utf-8"),
            ("a.txt", "text/plain; charset=utf-8"),
            ("a.csv", "text/csv; charset=utf-8"),
            ("a.json", "application/json"),
            ("a.map", "application/json"),
            ("a.woff", "font/woff"),
            ("a.otf", "font/otf"),
            ("a.ts", "video/mp2t"),
            ("A.JS", "text/javascript; charset=utf-8"),
            ("a.svg", "image/svg+xml"),
            ("a.png", "image/png"),
            ("a.wasm", "application/wasm"),
            ("a.pdf", "application/pdf"),
            ("a.mp4", "video/mp4"),
            ("a.woff2", "font/woff2"),
            ("UPPER.CSS", "text/css; charset=utf-8"),
            ("dir.css/noext", "application/octet-stream"),
            (".css", "application/octet-stream"),
            ("a.unknownext", "application/octet-stream"),
            ("Makefile", "application/octet-stream"),
        ];
        for (p, t) in cases {
            assert_eq!(content_type(Path::new(p)), t, "{p}");
        }
    }

    #[test]
    fn html_detection() {
        for p in ["a.html", "a.htm", "A.HTML", "b.HtM"] {
            assert!(is_html(Path::new(p)), "{p}");
        }
        for p in ["a.xhtml", "html", ".html", "a.html.txt"] {
            assert!(!is_html(Path::new(p)), "{p}");
        }
    }
}
