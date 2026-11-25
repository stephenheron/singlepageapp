//! Content-Type for static files, exactly as Bun's `new Response(Bun.file(p))`
//! sends it, plus the `Content-Disposition` Bun adds for non-inline types.
//!
//! The table (`mime_table.rs`) is generated from Bun itself by
//! `tools/gen-mime-table.ts`; note Bun's quirks are kept on purpose (`.ts` is
//! `text/javascript`, `.rs` is `application/rls-services+xml`, only some text
//! types carry `;charset=utf-8`, no space before `charset`).

use std::path::Path;

use crate::mime_table::EXTENSIONS;

pub const OCTET_STREAM: &str = "application/octet-stream";

/// Content-Type for a file, by its basename's extension (case-insensitive;
/// a dotfile like `.css` has no extension).
pub fn content_type(path: &Path) -> &'static str {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return OCTET_STREAM;
    };
    let ext = ext.to_ascii_lowercase();
    EXTENSIONS
        .binary_search_by(|(e, _)| (*e).cmp(ext.as_str()))
        .map_or(OCTET_STREAM, |i| EXTENSIONS[i].1)
}

/// Bun sends `Content-Disposition: filename="<basename>"` on file responses
/// unless the type renders inline. Determined empirically against Bun 1.4 for
/// every type in the table: text, image, audio, video and font types (and
/// JSON, geo+JSON and wasm) get none; every other type, `application/octet-stream`
/// included, does. Bun omits the header when the name contains a `"`.
pub fn content_disposition(content_type: &str, path: &Path) -> Option<Vec<u8>> {
    let top = content_type.split('/').next().unwrap_or("");
    let inline = matches!(top, "text" | "image" | "audio" | "video" | "font")
        || matches!(
            content_type,
            "application/json;charset=utf-8" | "application/geo+json" | "application/wasm"
        );
    if inline {
        return None;
    }
    let name = path.file_name()?.as_encoded_bytes();
    if name.contains(&b'"') {
        return None;
    }
    let mut value = b"filename=\"".to_vec();
    value.extend_from_slice(name);
    value.push(b'"');
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_for_binary_search() {
        assert!(EXTENSIONS.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn types_match_bun() {
        let cases = [
            ("a.html", "text/html;charset=utf-8"),
            ("a.css", "text/css;charset=utf-8"),
            ("a.js", "text/javascript;charset=utf-8"),
            ("a.mjs", "text/javascript;charset=utf-8"),
            ("a.ts", "text/javascript;charset=utf-8"),
            ("a.json", "application/json;charset=utf-8"),
            ("a.map", "application/json;charset=utf-8"),
            ("a.svg", "image/svg+xml"),
            ("a.png", "image/png"),
            ("a.jpg", "image/jpeg"),
            ("a.gif", "image/gif"),
            ("a.webp", "image/webp"),
            ("a.ico", "image/x-icon"),
            ("a.woff", "font/woff"),
            ("a.woff2", "font/woff2"),
            ("a.ttf", "font/ttf"),
            ("a.txt", "text/plain;charset=utf-8"),
            ("a.xml", "application/xml"),
            ("a.pdf", "application/pdf"),
            ("a.wasm", "application/wasm"),
            ("a.mp4", "video/mp4"),
            ("a.webmanifest", "application/manifest+json"),
            ("a.bmp", "image/x-ms-bmp"),
            ("a.rs", "application/rls-services+xml"),
            ("a.tar.gz", "application/gzip"),
            ("UPPER.CSS", "text/css;charset=utf-8"),
            ("dir.css/noext", OCTET_STREAM),
            (".css", OCTET_STREAM),
            ("trailing.", OCTET_STREAM),
            ("a.unknownext", OCTET_STREAM),
            ("Makefile", OCTET_STREAM),
        ];
        for (p, t) in cases {
            assert_eq!(content_type(Path::new(p)), t, "{p}");
        }
    }

    #[test]
    fn disposition() {
        let d = |t, p| {
            content_disposition(t, Path::new(p)).map(|v| String::from_utf8_lossy(&v).into_owned())
        };
        assert_eq!(
            d(OCTET_STREAM, "/x/big.bin").as_deref(),
            Some("filename=\"big.bin\"")
        );
        assert_eq!(
            d("application/pdf", "/x/a b;c.pdf").as_deref(),
            Some("filename=\"a b;c.pdf\"")
        );
        assert_eq!(d("application/pdf", "/x/q\"t.pdf"), None);
        assert_eq!(
            d("model/obj", "/x/m.obj").as_deref(),
            Some("filename=\"m.obj\"")
        );
        for inline in [
            "text/css;charset=utf-8",
            "image/png",
            "video/mp4",
            "font/woff2",
            "audio/ogg",
            "application/json;charset=utf-8",
            "application/wasm",
            "application/geo+json",
        ] {
            assert_eq!(d(inline, "/x/f"), None, "{inline}");
        }
    }
}
