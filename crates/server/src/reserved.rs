//! Reserved per-site route families. `/__kv` is served by
//! [`crate::kv_route`], `/__me` by [`crate::identity`], `/__events` by
//! [`crate::events`], `/__fn` by [`crate::functions`], `/__files` by
//! [`crate::files_route`].

/// `/__fn` (`FN_PREFIX`).
pub const FN_PREFIX: &str = "/__fn";

/// Which reserved route family a path belongs to: the prefix followed by the
/// end of the path or a `/` (`/__kvx` is not `/__kv`; `/__me/...` is `/__me`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reserved {
    Me,
    Kv,
    Fn,
    Files,
}

pub fn classify(pathname: &str) -> Option<Reserved> {
    let under = |prefix: &str| {
        pathname == prefix
            || pathname
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    if under("/__me") {
        Some(Reserved::Me)
    } else if under("/__kv") {
        Some(Reserved::Kv)
    } else if under(FN_PREFIX) {
        Some(Reserved::Fn)
    } else if under(crate::files_route::FILES_PREFIX) {
        Some(Reserved::Files)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes() {
        assert_eq!(classify("/__me"), Some(Reserved::Me));
        assert_eq!(classify("/__me/kv/x"), Some(Reserved::Me));
        assert_eq!(classify("/__kv"), Some(Reserved::Kv));
        assert_eq!(classify("/__kv/"), Some(Reserved::Kv));
        assert_eq!(classify("/__fn/a/b"), Some(Reserved::Fn));
        assert_eq!(classify("/__kvx"), None);
        assert_eq!(classify("/__fnx"), None);
        assert_eq!(classify("/__mex"), None);
        assert_eq!(classify("/__inject.js"), None);
        assert_eq!(classify("/__files"), Some(Reserved::Files));
        assert_eq!(classify("/__files/a/b.png"), Some(Reserved::Files));
        assert_eq!(classify("/__filesx"), None);
    }
}
