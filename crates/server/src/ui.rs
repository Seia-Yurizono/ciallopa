//! Built-in management UI: one static single-page document served at `/ui`, `/ui/requests`,
//! `/ui/accounts`, `/ui/keys`, `/ui/users`, `/ui/settings` and `/ui/system` (client-side
//! routing; the page rewrites the old `/ui/accounts?tab=keys` address to `/ui/keys`). It is
//! assembled from `ui/index.html` plus the stylesheets and scripts under `ui/` (see
//! `ui/README.md`), all inline, no external resources. A management user signs in with a
//! username and password (or creates the root user on first run) and gets an HttpOnly session
//! cookie used by the `/usage/v1/*` and `/admin/v1/*` APIs; API keys never sign in here.
//!
//! CSP allows exactly the page's inline `<script>` / `<style>` by SHA-256 hash; everything
//! else is `'none'` except `connect-src 'self'` and `img-src 'self' data:`.
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

// The page manifest: one document, its stylesheets and scripts concatenated in this order.
// scripts/ui-dev.cjs parses these include_str! lines, so this list is the single source of the
// load order. The vendored Preact + HTM build comes first; main.js renders the app last.
const SHELL: &str = include_str!("ui/index.html");
const CSS: &str = concat!(
    include_str!("ui/css/tokens.css"),
    include_str!("ui/css/base.css"),
    include_str!("ui/css/kit.css"),
    include_str!("ui/css/app.css"),
    include_str!("ui/css/usage.css"),
    include_str!("ui/css/manage.css"),
);
const JS: &str = concat!(
    include_str!("ui/js/vendor/preact-htm.js"),
    include_str!("ui/js/core.js"),
    include_str!("ui/js/charts.js"),
    include_str!("ui/js/ui.js"),
    include_str!("ui/js/views/overview.js"),
    include_str!("ui/js/views/requests.js"),
    include_str!("ui/js/views/accounts.js"),
    include_str!("ui/js/views/keys.js"),
    include_str!("ui/js/views/users.js"),
    include_str!("ui/js/views/settings.js"),
    include_str!("ui/js/views/system.js"),
    include_str!("ui/js/main.js"),
);

/// Client-side routes: every path serves the same document; the page routes with the History API.
pub const PATHS: [&str; 7] = [
    "/ui",
    "/ui/requests",
    "/ui/accounts",
    "/ui/keys",
    "/ui/users",
    "/ui/settings",
    "/ui/system",
];

static PAGE: LazyLock<String> =
    LazyLock::new(|| SHELL.replace("/*@css*/", CSS).replace("/*@js*/", JS));

fn inline_blocks<'a>(html: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = vec![];
    let mut rest = html;
    while let Some(i) = rest.find(&open) {
        let body = &rest[i + open.len()..];
        let Some(j) = body.find(&close) else { break };
        out.push(&body[..j]);
        rest = &body[j + close.len()..];
    }
    out
}

fn hashes(page: &str, tag: &str) -> String {
    inline_blocks(page, tag)
        .iter()
        .map(|b| {
            let h = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(b.as_bytes()));
            format!("'sha256-{h}'")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// CSP of a page: exactly its own inline script and style, by SHA-256.
pub fn csp_for(page: &str) -> String {
    format!(
        "default-src 'none'; script-src {}; style-src {}; connect-src 'self'; img-src 'self' data:; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        hashes(page, "script"),
        hashes(page, "style")
    )
}

static CSP: LazyLock<String> = LazyLock::new(|| csp_for(&PAGE));

/// The document, gzip-compressed once (about a quarter of its size; phones load it over the network).
static PAGE_GZ: LazyLock<Vec<u8>> = LazyLock::new(|| {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(PAGE.as_bytes())
        .and_then(|()| enc.finish())
        .unwrap_or_default()
});

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|coding| {
            let mut parts = coding.split(';').map(str::trim);
            parts.next().is_some_and(|c| c.eq_ignore_ascii_case("gzip"))
                && !parts.any(|q| matches!(q, "q=0" | "q=0.0" | "q=0.00" | "q=0.000"))
        })
}

async fn page(headers: HeaderMap) -> Response {
    let gzip = accepts_gzip(&headers) && !PAGE_GZ.is_empty();
    let mut r = if gzip {
        PAGE_GZ.as_slice().into_response()
    } else {
        PAGE.as_str().into_response()
    };
    let h = r.headers_mut();
    if gzip {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    let hv = |s: &str| HeaderValue::from_str(s).unwrap_or(HeaderValue::from_static(""));
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(header::CONTENT_SECURITY_POLICY, hv(&CSP));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // `no-transform`: a CDN in front (Cloudflare Rocket Loader, Email Obfuscation, Web Analytics
    // beacon, ...) must not rewrite or inject scripts; the CSP would block them anyway, and a
    // rewritten inline script no longer matches its hash, leaving the page dead.
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    r
}

fn image(content_type: &'static str, bytes: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=86400"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}

pub fn routes() -> Router {
    LazyLock::force(&CSP);
    LazyLock::force(&PAGE_GZ);
    PATHS
        .iter()
        .fold(Router::new(), |r, path| r.route(path, get(page)))
        .route(
            "/favicon.ico",
            get(|| async { image("image/x-icon", include_bytes!("ui/favicon.ico")) }),
        )
        .route(
            "/ui/logo.png",
            get(|| async { image("image/png", include_bytes!("ui/logo.png")) }),
        )
        .route("/", get(|| async { Redirect::temporary("/ui") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_page_is_one_hashed_document() {
        assert_eq!(inline_blocks(&PAGE, "script").len(), 1);
        assert_eq!(inline_blocks(&PAGE, "style").len(), 1);
        assert!(!PAGE.contains("/*@css*/") && !PAGE.contains("/*@js*/"));
        // An inline "</script>" inside the bundle would end the block early.
        assert!(!JS.contains("</script") && !CSS.contains("</style"));
        // The hash-only CSP has no 'unsafe-eval' and no 'unsafe-inline' for style attributes;
        // page code renders text through Preact, never markup strings.
        let vendor = include_str!("ui/js/vendor/preact-htm.js");
        let own = JS.replacen(vendor, "", 1);
        assert!(JS.starts_with(vendor) && own.len() < JS.len());
        for banned in ["eval(", "new Function", "Function("] {
            assert!(!JS.contains(banned), "{banned}");
        }
        for banned in [
            "innerHTML",
            "dangerouslySetInnerHTML",
            "style=\"",
            "cssText",
            "setAttribute(\"style",
        ] {
            assert!(!own.contains(banned) && !SHELL.contains(banned), "{banned}");
        }
        for tag in ["script", "style"] {
            let h = hashes(&PAGE, tag);
            assert!(h.starts_with("'sha256-") && CSP.contains(&h), "{tag}");
        }
        assert!(!CSP.contains("unsafe"));
    }

    /// UI-02: the views load between `ui.js` and `main.js`, keys and users after subscriptions.
    #[test]
    fn script_order_follows_the_manifest() {
        let at = |file: &str| {
            let body = match file {
                "core" => include_str!("ui/js/core.js"),
                "ui" => include_str!("ui/js/ui.js"),
                "accounts" => include_str!("ui/js/views/accounts.js"),
                "keys" => include_str!("ui/js/views/keys.js"),
                "users" => include_str!("ui/js/views/users.js"),
                "settings" => include_str!("ui/js/views/settings.js"),
                _ => include_str!("ui/js/main.js"),
            };
            JS.find(body)
                .unwrap_or_else(|| panic!("{file} missing from the bundle"))
        };
        let order = [
            "core", "ui", "accounts", "keys", "users", "settings", "main",
        ]
        .map(at);
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    }

    /// UI-04: the page holds no field of the retired API-key login and write switches.
    #[test]
    fn retired_fields_are_gone_from_the_bundle() {
        for dead in [
            "write_enabled",
            "is_admin",
            "can_consume",
            "consume_enabled",
            "current_key_label",
            "allow_config_write",
            "allow_reset_consume",
            "ciallopa_key",
            "admin_required",
        ] {
            assert!(!JS.contains(dead), "{dead}");
        }
    }

    #[tokio::test]
    async fn ui_paths_serve_the_same_embedded_html() {
        use axum::body::{to_bytes, Body};
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let app = routes();
        assert!(["/ui/keys", "/ui/users", "/ui/system"]
            .iter()
            .all(|p| PATHS.contains(p)));
        for path in PATHS {
            let req = Request::get(path).body(Body::empty()).unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/html; charset=utf-8",
                "{path}"
            );
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert!(body.as_ref() == PAGE.as_bytes(), "{path} HTML differs");
        }
    }

    async fn check_image(path: &str, mime: &str, signature: &[u8]) {
        use axum::body::{to_bytes, Body};
        use axum::http::Request;
        use tower::ServiceExt;

        let req = Request::get(path).body(Body::empty()).unwrap();
        let response = routes().oneshot(req).await.unwrap();
        assert_eq!(response.status(), 200);
        let headers = response.headers();
        assert_eq!(headers[header::CONTENT_TYPE], mime);
        assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=86400");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.starts_with(signature));
    }

    #[tokio::test]
    async fn ui_favicon_is_ico() {
        check_image("/favicon.ico", "image/x-icon", &[0, 0, 1, 0, 3, 0]).await;
    }

    #[tokio::test]
    async fn ui_logo_is_png() {
        check_image("/ui/logo.png", "image/png", b"\x89PNG\r\n\x1a\n").await;
    }

    #[test]
    fn gzip_is_negotiated_and_round_trips() {
        use std::io::Read;
        let with = |v: &'static str| {
            let mut h = HeaderMap::new();
            h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(v));
            accepts_gzip(&h)
        };
        assert!(with("gzip, deflate, br") && with("br;q=1.0, GZIP;q=0.8"));
        assert!(!with("br, deflate") && !with("gzip;q=0, br") && !accepts_gzip(&HeaderMap::new()));
        let mut out = String::new();
        flate2::read::GzDecoder::new(PAGE_GZ.as_slice())
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, *PAGE);
        assert!(PAGE_GZ.len() * 2 < PAGE.len());
    }
}
