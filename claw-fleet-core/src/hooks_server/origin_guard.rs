//! Refuse cross-origin, state-changing requests from browsers.
//!
//! `fleet webui` runs with auth off and expects a gateway in front, and its
//! `/share/` links serve user HTML under a sandbox that allows scripts but not
//! `allow-same-origin` (`routes_artifacts::SHARE_SANDBOX_CSP`). Such a page has
//! an opaque origin — it cannot read anything of the webui's — but a browser
//! still lets it *send* "simple" cross-origin requests: a `text/plain` POST
//! goes out without a preflight, carrying `Origin: null`. On a no-auth port
//! that request would run with admin rights. Any other website open in the same
//! browser can do the same against a webui it can reach. So every non-GET
//! request to a non-capability route that a browser marks as cross-origin is
//! refused here, before dispatch.
//!
//! What still gets through, by construction:
//!
//! - **Non-browser callers** (the CLI, MCP server, hook scripts, `curl`, the
//!   cloud's server-side `/v1/*` clients): they send neither `Origin` nor
//!   `Sec-Fetch-Site`.
//! - **The webui itself**: same-origin, `Sec-Fetch-Site: same-origin`.
//! - **The desktop's dev live proxy** (`vite` `/__live`, `changeOrigin: true`):
//!   the browser talks to the dev server same-origin, so `Sec-Fetch-Site` says
//!   `same-origin` even though the forwarded `Origin` (`localhost:5173`) no
//!   longer matches the rewritten `Host`; it also sends `Authorization`.
//! - **The phone's direct-HTTP mode**: its only routes are `/mobile_rpc` and
//!   `/events`, the CORS paths ([`super::cors::is_cors_path`]), which are
//!   exempt while CORS is on (token mode), and it sends `Authorization`.
//! - **Any request carrying `Authorization`**: a cross-origin page can only
//!   attach that header after a CORS preflight, which every non-CORS route
//!   fails — so its presence proves the request was not a forged simple one.
//! - **Capability routes** ([`crate::routes::is_tokenless`]): read-only, and
//!   the share route answers 404 to anything but GET/HEAD anyway.
//!
//! GET/HEAD/OPTIONS are not checked: top-level navigations and sandboxed wiki
//! and artifact previews legitimately issue cross-site GETs for assets.

/// The request facts [`verdict`] needs, pulled out so the decision is a pure
/// function.
#[derive(Debug, Default, Clone)]
pub struct RequestFacts<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub origin: Option<&'a str>,
    pub sec_fetch_site: Option<&'a str>,
    pub host: Option<&'a str>,
    pub forwarded_host: Option<&'a str>,
    pub has_authorization: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// Refuse with 403; the string names why, for the server log.
    Reject(&'static str),
}

/// Decide whether a request may proceed. `cors_on` is
/// [`super::cors::cors_enabled`] for this deployment.
pub fn verdict(f: &RequestFacts<'_>, cors_on: bool) -> Verdict {
    let m = f.method.to_ascii_uppercase();
    if m == "GET" || m == "HEAD" || m == "OPTIONS" {
        return Verdict::Allow;
    }
    if crate::routes::is_tokenless(f.path) {
        return Verdict::Allow;
    }
    if cors_on && super::cors::is_cors_path(f.path) {
        return Verdict::Allow;
    }
    if f.has_authorization {
        return Verdict::Allow;
    }
    let origin = f.origin.map(str::trim).filter(|o| !o.is_empty());
    if origin.is_some_and(|o| o.eq_ignore_ascii_case("null")) {
        return Verdict::Reject("Origin: null (sandboxed or opaque-origin document)");
    }
    match f.sec_fetch_site.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("same-origin") | Some("none") => return Verdict::Allow,
        Some("cross-site") => return Verdict::Reject("Sec-Fetch-Site: cross-site"),
        // `same-site` (a sibling subdomain or another port) and browsers that
        // predate Fetch Metadata fall through to the Origin/Host comparison.
        _ => {}
    }
    let Some(origin) = origin else {
        // No browser origin at all: a non-browser client.
        return Verdict::Allow;
    };
    let origin_host = origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin)
        .trim_end_matches('/');
    let matches = |h: Option<&str>| {
        h.map(|h| h.split(',').next().unwrap_or(h).trim())
            .is_some_and(|h| !h.is_empty() && h.eq_ignore_ascii_case(origin_host))
    };
    if matches(f.host) || matches(f.forwarded_host) {
        Verdict::Allow
    } else {
        Verdict::Reject("Origin does not match Host")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(path: &str) -> RequestFacts<'_> {
        RequestFacts {
            method: "POST",
            path,
            host: Some("fleet.example"),
            ..Default::default()
        }
    }

    #[test]
    fn opaque_origin_post_to_admin_route_is_rejected() {
        let f = RequestFacts {
            origin: Some("null"),
            sec_fetch_site: Some("cross-site"),
            ..post("/artifact_share_create")
        };
        assert!(matches!(verdict(&f, false), Verdict::Reject(_)));
        assert!(matches!(verdict(&f, true), Verdict::Reject(_)));
        // `Origin: null` alone (no fetch metadata) is enough.
        let f = RequestFacts { origin: Some("null"), ..post("/spawn") };
        assert!(matches!(verdict(&f, false), Verdict::Reject(_)));
    }

    #[test]
    fn cross_site_post_is_rejected_even_with_a_plausible_origin() {
        let f = RequestFacts {
            origin: Some("https://evil.example"),
            sec_fetch_site: Some("cross-site"),
            ..post("/settings")
        };
        assert!(matches!(verdict(&f, false), Verdict::Reject(_)));
        // Without fetch metadata, the Origin/Host mismatch catches it.
        let f = RequestFacts { origin: Some("https://evil.example"), ..post("/settings") };
        assert!(matches!(verdict(&f, false), Verdict::Reject(_)));
    }

    #[test]
    fn non_browser_callers_pass() {
        // CLI / MCP / hooks / curl: no Origin, no fetch metadata.
        assert_eq!(verdict(&post("/artifact_share_create"), false), Verdict::Allow);
        assert_eq!(verdict(&post("/hooks"), true), Verdict::Allow);
    }

    #[test]
    fn the_webui_itself_passes() {
        let f = RequestFacts {
            origin: Some("https://fleet.example"),
            sec_fetch_site: Some("same-origin"),
            ..post("/artifact_share_create")
        };
        assert_eq!(verdict(&f, false), Verdict::Allow);
        // An older browser: no fetch metadata, Origin matches Host.
        let f = RequestFacts { origin: Some("https://fleet.example"), ..post("/x") };
        assert_eq!(verdict(&f, false), Verdict::Allow);
        // Behind a proxy that rewrote Host but forwarded the original.
        let f = RequestFacts {
            origin: Some("https://fleet.example"),
            host: Some("127.0.0.1:7777"),
            forwarded_host: Some("fleet.example"),
            ..post("/x")
        };
        assert_eq!(verdict(&f, false), Verdict::Allow);
    }

    /// vite's `/__live` proxy rewrites Host (`changeOrigin`) but forwards the
    /// browser's Origin and fetch metadata, and injects the bearer token.
    #[test]
    fn the_desktop_live_proxy_passes() {
        let f = RequestFacts {
            origin: Some("http://localhost:5173"),
            sec_fetch_site: Some("same-origin"),
            host: Some("127.0.0.1:7777"),
            has_authorization: true,
            ..post("/artifact_share_create")
        };
        assert_eq!(verdict(&f, false), Verdict::Allow);
        // Even judged on Origin alone, the bearer header admits it.
        let f = RequestFacts { sec_fetch_site: None, ..f };
        assert_eq!(verdict(&f, false), Verdict::Allow);
    }

    /// The phone's direct-HTTP mode posts cross-origin to `/mobile_rpc` with
    /// a bearer token; those two CORS paths stay open while CORS is on.
    #[test]
    fn the_phone_direct_mode_passes() {
        let f = RequestFacts {
            origin: Some("https://relay.example"),
            sec_fetch_site: Some("cross-site"),
            has_authorization: true,
            ..post("/mobile_rpc")
        };
        assert_eq!(verdict(&f, false), Verdict::Allow);
        let f = RequestFacts { has_authorization: false, ..f };
        // `cors_on` is true in token mode: the CORS paths are exempt there.
        assert_eq!(verdict(&f, true), Verdict::Allow, "cors path exempt in token mode");
        // With auth off there is no CORS, so a tokenless cross-site POST is
        // just another forged request.
        assert!(matches!(verdict(&f, false), Verdict::Reject(_)));
    }

    #[test]
    fn reads_and_capability_routes_are_not_checked() {
        for m in ["GET", "HEAD", "OPTIONS", "get"] {
            let f = RequestFacts {
                method: m,
                origin: Some("null"),
                sec_fetch_site: Some("cross-site"),
                ..post("/sessions")
            };
            assert_eq!(verdict(&f, false), Verdict::Allow, "{m}");
        }
        let f = RequestFacts {
            origin: Some("null"),
            sec_fetch_site: Some("cross-site"),
            ..post("/share/AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde")
        };
        assert_eq!(verdict(&f, false), Verdict::Allow);
    }

    #[test]
    fn same_site_falls_back_to_the_origin_check() {
        let f = RequestFacts {
            origin: Some("https://other.fleet.example"),
            sec_fetch_site: Some("same-site"),
            ..post("/settings")
        };
        assert!(matches!(verdict(&f, false), Verdict::Reject(_)));
        let f = RequestFacts { origin: Some("https://fleet.example"), ..f };
        assert_eq!(verdict(&f, false), Verdict::Allow);
    }
}
