//! The WHATWG URL parser behind the runtime's `URL` and `URLSearchParams`
//! (`crates/sandbox/runtime/url.js`), on the `url` crate's `quirks` module,
//! which implements the URL Standard's API getters and setters.
//!
//! The host keeps no URL state: a URL lives in JS as the strings of its
//! components, and a setter sends the current `href` back with the change.

use url::{Url, quirks};

/// A parsed URL as the runtime gets it: `[href, origin, protocol, username,
/// password, host, hostname, port, pathname, search, hash]`.
pub(crate) type Parts = [String; 11];

fn parts(u: &Url) -> Parts {
    [
        quirks::href(u).to_owned(),
        quirks::origin(u),
        quirks::protocol(u).to_owned(),
        quirks::username(u).to_owned(),
        quirks::password(u).to_owned(),
        quirks::host(u).to_owned(),
        quirks::hostname(u).to_owned(),
        quirks::port(u).to_owned(),
        quirks::pathname(u).to_owned(),
        quirks::search(u).to_owned(),
        quirks::hash(u).to_owned(),
    ]
}

/// `new URL(input, base)`: `None` when `input` (or `base`) is not a valid URL.
pub(crate) fn parse(input: &str, base: Option<&str>) -> Option<Parts> {
    let base = match base {
        Some(b) => Some(Url::parse(b).ok()?),
        None => None,
    };
    let u = Url::options().base_url(base.as_ref()).parse(input).ok()?;
    Some(parts(&u))
}

/// A URL setter applied to `href` (a URL this module serialised). Setters
/// other than `href` ignore values they can't use, as the standard says;
/// `None` for an invalid `href` value, an unknown setter or an `href` that
/// doesn't parse.
pub(crate) fn set(href: &str, setter: &str, value: &str) -> Option<Parts> {
    let mut u = Url::parse(href).ok()?;
    // The ignored `Err(())`s are the standard's "return" steps.
    match setter {
        "href" => quirks::set_href(&mut u, value).ok()?,
        "protocol" => drop(quirks::set_protocol(&mut u, value)),
        "username" => drop(quirks::set_username(&mut u, value)),
        "password" => drop(quirks::set_password(&mut u, value)),
        "host" => drop(quirks::set_host(&mut u, value)),
        "hostname" => drop(quirks::set_hostname(&mut u, value)),
        "port" => drop(quirks::set_port(&mut u, value)),
        "pathname" => quirks::set_pathname(&mut u, value),
        "search" => quirks::set_search(&mut u, value),
        "hash" => quirks::set_hash(&mut u, value),
        _ => return None,
    }
    Some(parts(&u))
}

/// `application/x-www-form-urlencoded` parsing: `+` is a space, percent
/// escapes are decoded, invalid UTF-8 becomes U+FFFD.
pub(crate) fn form_parse(query: &str) -> Vec<(String, String)> {
    form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_relative_to_a_base_and_rejects_bad_bases() {
        let p = parse("../c?x#y", Some("https://u:p@h.test:81/a/b/")).unwrap();
        assert_eq!(p[0], "https://u:p@h.test:81/a/c?x#y");
        assert_eq!(p[1], "https://h.test:81");
        assert_eq!(&p[5..], ["h.test:81", "h.test", "81", "/a/c", "?x", "#y"]);
        assert!(parse("/a", None).is_none());
        assert!(parse("/a", Some("not a url")).is_none());
    }

    #[test]
    fn setters_ignore_what_they_cant_use() {
        let h = "https://h.test/p";
        assert_eq!(set(h, "port", "x").unwrap()[0], h);
        assert_eq!(set(h, "protocol", "1x").unwrap()[0], h);
        assert_eq!(set(h, "port", "8080").unwrap()[0], "https://h.test:8080/p");
        assert!(set(h, "href", "nope").is_none());
        assert!(set(h, "nothing", "x").is_none());
        assert!(set("bad", "hash", "x").is_none());
    }

    #[test]
    fn form_parse_decodes() {
        assert_eq!(
            form_parse("a=b+c&%zz=%e2%82%ac&x&=&a=%ff"),
            [
                ("a", "b c"),
                ("%zz", "€"),
                ("x", ""),
                ("", ""),
                ("a", "\u{fffd}")
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
        );
    }
}
