//! Embedded Harksome brand assets (logos, icons, web manifest, variable fonts).

use axum::{
    Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

const CACHE_CONTROL: &str = "public, max-age=86400";
const ASSET_CSP: &str = "default-src 'none'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; sandbox";
// favicon.svg contains a minimal inline <style> block for prefers-color-scheme light/dark switching.
const STYLED_SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; sandbox";

struct Asset {
    content_type: &'static str,
    csp: &'static str,
    bytes: &'static [u8],
    etag: OnceLock<HeaderValue>,
}

impl Asset {
    const fn new(content_type: &'static str, csp: &'static str, bytes: &'static [u8]) -> Self {
        Self {
            content_type,
            csp,
            bytes,
            etag: OnceLock::new(),
        }
    }

    fn etag(&self) -> &HeaderValue {
        self.etag.get_or_init(|| {
            let digest = Sha256::digest(self.bytes);
            let value = format!("\"{}\"", hex::encode(&digest[..16]));
            HeaderValue::from_str(&value).expect("hex ETag is valid ASCII")
        })
    }
}

static LOCKUP_SVG: Asset = Asset::new(
    "image/svg+xml",
    ASSET_CSP,
    include_bytes!("../web/brand/lockup.svg"),
);
static LOCKUP_DARK_SVG: Asset = Asset::new(
    "image/svg+xml",
    ASSET_CSP,
    include_bytes!("../web/brand/lockup-dark.svg"),
);
static MARK_SVG: Asset = Asset::new(
    "image/svg+xml",
    ASSET_CSP,
    include_bytes!("../web/brand/mark.svg"),
);
static FAVICON_SVG: Asset = Asset::new(
    "image/svg+xml",
    STYLED_SVG_CSP,
    include_bytes!("../web/brand/favicon.svg"),
);
static FAVICON_ICO: Asset = Asset::new(
    "image/x-icon",
    ASSET_CSP,
    include_bytes!("../web/brand/favicon.ico"),
);
static APPLE_TOUCH_ICON_PNG: Asset = Asset::new(
    "image/png",
    ASSET_CSP,
    include_bytes!("../web/brand/apple-touch-icon.png"),
);
static ICON_192_PNG: Asset = Asset::new(
    "image/png",
    ASSET_CSP,
    include_bytes!("../web/brand/icon-192.png"),
);
static ICON_512_PNG: Asset = Asset::new(
    "image/png",
    ASSET_CSP,
    include_bytes!("../web/brand/icon-512.png"),
);
static MASKABLE_512_PNG: Asset = Asset::new(
    "image/png",
    ASSET_CSP,
    include_bytes!("../web/brand/maskable-512.png"),
);
static SITE_WEBMANIFEST: Asset = Asset::new(
    "application/manifest+json",
    ASSET_CSP,
    include_bytes!("../web/brand/site.webmanifest"),
);
static PUBLIC_SANS_WOFF2: Asset = Asset::new(
    "font/woff2",
    ASSET_CSP,
    include_bytes!("../web/brand/public-sans.woff2"),
);
static PUBLIC_SANS_ITALIC_WOFF2: Asset = Asset::new(
    "font/woff2",
    ASSET_CSP,
    include_bytes!("../web/brand/public-sans-italic.woff2"),
);
static PUBLIC_SANS_LICENSE: Asset = Asset::new(
    "text/plain; charset=utf-8",
    ASSET_CSP,
    include_bytes!("../web/brand/PUBLIC-SANS-LICENSE.txt"),
);

pub(super) fn routes() -> Router {
    Router::new()
        .route(
            "/favicon.ico",
            get(|headers: HeaderMap| async move { serve(&FAVICON_ICO, &headers) }),
        )
        .route(
            "/brand/favicon.ico",
            get(|headers: HeaderMap| async move { serve(&FAVICON_ICO, &headers) }),
        )
        .route(
            "/brand/lockup.svg",
            get(|headers: HeaderMap| async move { serve(&LOCKUP_SVG, &headers) }),
        )
        .route(
            "/brand/lockup-dark.svg",
            get(|headers: HeaderMap| async move { serve(&LOCKUP_DARK_SVG, &headers) }),
        )
        .route(
            "/brand/mark.svg",
            get(|headers: HeaderMap| async move { serve(&MARK_SVG, &headers) }),
        )
        .route(
            "/brand/favicon.svg",
            get(|headers: HeaderMap| async move { serve(&FAVICON_SVG, &headers) }),
        )
        .route(
            "/brand/apple-touch-icon.png",
            get(|headers: HeaderMap| async move { serve(&APPLE_TOUCH_ICON_PNG, &headers) }),
        )
        .route(
            "/brand/icon-192.png",
            get(|headers: HeaderMap| async move { serve(&ICON_192_PNG, &headers) }),
        )
        .route(
            "/brand/icon-512.png",
            get(|headers: HeaderMap| async move { serve(&ICON_512_PNG, &headers) }),
        )
        .route(
            "/brand/maskable-512.png",
            get(|headers: HeaderMap| async move { serve(&MASKABLE_512_PNG, &headers) }),
        )
        .route(
            "/brand/site.webmanifest",
            get(|headers: HeaderMap| async move { serve(&SITE_WEBMANIFEST, &headers) }),
        )
        .route(
            "/brand/public-sans.woff2",
            get(|headers: HeaderMap| async move { serve(&PUBLIC_SANS_WOFF2, &headers) }),
        )
        .route(
            "/brand/public-sans-italic.woff2",
            get(|headers: HeaderMap| async move { serve(&PUBLIC_SANS_ITALIC_WOFF2, &headers) }),
        )
        .route(
            "/brand/public-sans-license.txt",
            get(|headers: HeaderMap| async move { serve(&PUBLIC_SANS_LICENSE, &headers) }),
        )
}

fn etag_matches(req: &HeaderMap, etag: &str) -> bool {
    req.get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|list| list.split(','))
        .map(str::trim)
        .any(|candidate| {
            candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
        })
}

fn serve(asset: &Asset, req: &HeaderMap) -> Response {
    let etag = asset.etag();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL),
    );
    headers.insert(header::ETAG, etag.clone());
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(asset.csp),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );

    if etag.to_str().is_ok_and(|tag| etag_matches(req, tag)) {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }

    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    );
    (StatusCode::OK, headers, asset.bytes).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::middleware;
    use serde_json::Value;
    use url::Url;

    struct Case {
        path: &'static str,
        content_type: &'static str,
        csp: &'static str,
        bytes: &'static [u8],
    }

    async fn spawn_test_server() -> String {
        let app = Router::new()
            .merge(routes())
            .route("/health-stub", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn(crate::headers));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn png_dimensions(bytes: &[u8]) -> (u32, u32) {
        assert!(bytes.len() >= 24, "PNG too short");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "invalid PNG signature");
        assert_eq!(&bytes[12..16], b"IHDR", "missing PNG IHDR chunk");
        let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        (width, height)
    }

    fn assert_safe_svg(path: &str, svg: &str, expect_inline_style: bool) {
        let trimmed = svg.trim();
        assert!(
            trimmed.starts_with("<svg ") && trimmed.ends_with("</svg>"),
            "{path} is not a well-formed root <svg> document"
        );
        let lower = trimmed.to_ascii_lowercase();
        for forbidden in [
            "<script",
            "<foreignobject",
            "<iframe",
            "<object",
            "<embed",
            "javascript:",
            "data:text/html",
            "href=",
            "xlink:href",
            "@import",
            "url(",
            "onload=",
            "onerror=",
            "onclick=",
            "onmouseover=",
            "onfocus=",
        ] {
            assert!(
                !lower.contains(forbidden),
                "{path} must not contain forbidden token {forbidden:?}"
            );
        }
        let without_svg_ns = lower.replace("xmlns=\"http://www.w3.org/2000/svg\"", "");
        assert!(
            !without_svg_ns.contains("http://") && !without_svg_ns.contains("https://"),
            "{path} must not reference external URLs"
        );
        if expect_inline_style {
            assert!(
                lower.contains("<style>"),
                "{path} expected inline <style> for dark-mode color switching"
            );
        } else {
            assert!(
                !lower.contains("<style") && !lower.contains("style="),
                "{path} should use presentation attributes only"
            );
        }
    }

    #[tokio::test]
    async fn serves_all_contract_and_referenced_assets_with_mime_cache_and_csp() {
        let base = spawn_test_server().await;
        let client = reqwest::Client::new();

        let cases = [
            Case {
                path: "/brand/lockup.svg",
                content_type: "image/svg+xml",
                csp: ASSET_CSP,
                bytes: LOCKUP_SVG.bytes,
            },
            Case {
                path: "/brand/lockup-dark.svg",
                content_type: "image/svg+xml",
                csp: ASSET_CSP,
                bytes: LOCKUP_DARK_SVG.bytes,
            },
            Case {
                path: "/brand/mark.svg",
                content_type: "image/svg+xml",
                csp: ASSET_CSP,
                bytes: MARK_SVG.bytes,
            },
            Case {
                path: "/brand/favicon.svg",
                content_type: "image/svg+xml",
                csp: STYLED_SVG_CSP,
                bytes: FAVICON_SVG.bytes,
            },
            Case {
                path: "/brand/apple-touch-icon.png",
                content_type: "image/png",
                csp: ASSET_CSP,
                bytes: APPLE_TOUCH_ICON_PNG.bytes,
            },
            Case {
                path: "/brand/icon-192.png",
                content_type: "image/png",
                csp: ASSET_CSP,
                bytes: ICON_192_PNG.bytes,
            },
            Case {
                path: "/brand/icon-512.png",
                content_type: "image/png",
                csp: ASSET_CSP,
                bytes: ICON_512_PNG.bytes,
            },
            Case {
                path: "/brand/maskable-512.png",
                content_type: "image/png",
                csp: ASSET_CSP,
                bytes: MASKABLE_512_PNG.bytes,
            },
            Case {
                path: "/brand/site.webmanifest",
                content_type: "application/manifest+json",
                csp: ASSET_CSP,
                bytes: SITE_WEBMANIFEST.bytes,
            },
            Case {
                path: "/favicon.ico",
                content_type: "image/x-icon",
                csp: ASSET_CSP,
                bytes: FAVICON_ICO.bytes,
            },
            Case {
                path: "/brand/favicon.ico",
                content_type: "image/x-icon",
                csp: ASSET_CSP,
                bytes: FAVICON_ICO.bytes,
            },
            Case {
                path: "/brand/public-sans.woff2",
                content_type: "font/woff2",
                csp: ASSET_CSP,
                bytes: PUBLIC_SANS_WOFF2.bytes,
            },
            Case {
                path: "/brand/public-sans-italic.woff2",
                content_type: "font/woff2",
                csp: ASSET_CSP,
                bytes: PUBLIC_SANS_ITALIC_WOFF2.bytes,
            },
            Case {
                path: "/brand/public-sans-license.txt",
                content_type: "text/plain; charset=utf-8",
                csp: ASSET_CSP,
                bytes: PUBLIC_SANS_LICENSE.bytes,
            },
        ];

        for case in cases {
            let path = case.path;
            let resp = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
            let h = resp.headers();
            assert_eq!(h[header::CONTENT_TYPE], case.content_type);
            assert_eq!(h[header::CACHE_CONTROL], CACHE_CONTROL);
            assert_eq!(h[header::CONTENT_SECURITY_POLICY], case.csp);
            assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(h["x-robots-tag"], "noindex, nofollow");
            assert_eq!(h[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(h[header::STRICT_TRANSPORT_SECURITY], "max-age=31536000");
            let etag = h[header::ETAG].to_str().unwrap();
            assert!(
                etag.starts_with('"') && etag.ends_with('"') && etag.len() > 2,
                "strong ETag expected for {path}: {etag}"
            );
            let body = resp.bytes().await.unwrap();
            assert!(!body.is_empty(), "{path} must not be empty");
            assert_eq!(body.as_ref(), case.bytes, "body bytes for {path}");
        }
    }

    #[tokio::test]
    async fn svg_png_ico_font_and_manifest_contents_are_valid_and_safe() {
        let base = spawn_test_server().await;
        let client = reqwest::Client::new();

        // SVG safety and approved palette checks
        let lockup = std::str::from_utf8(LOCKUP_SVG.bytes).unwrap();
        assert_safe_svg("/brand/lockup.svg", lockup, false);
        assert!(lockup.contains("#FF542B") && lockup.contains("#171719"));

        let lockup_dark = std::str::from_utf8(LOCKUP_DARK_SVG.bytes).unwrap();
        assert_safe_svg("/brand/lockup-dark.svg", lockup_dark, false);
        assert!(lockup_dark.contains("#FF542B") && lockup_dark.contains("#FFF2DF"));

        let mark = std::str::from_utf8(MARK_SVG.bytes).unwrap();
        assert_safe_svg("/brand/mark.svg", mark, false);
        assert!(mark.contains("fill=\"currentColor\""));

        let favicon_svg = std::str::from_utf8(FAVICON_SVG.bytes).unwrap();
        assert_safe_svg("/brand/favicon.svg", favicon_svg, true);
        assert!(
            favicon_svg.contains("#171719")
                && favicon_svg.contains("#FFF2DF")
                && favicon_svg.contains("prefers-color-scheme:dark")
        );

        // PNG signatures and exact expected dimensions
        assert_eq!(png_dimensions(APPLE_TOUCH_ICON_PNG.bytes), (180, 180));
        assert_eq!(png_dimensions(ICON_192_PNG.bytes), (192, 192));
        assert_eq!(png_dimensions(ICON_512_PNG.bytes), (512, 512));
        assert_eq!(png_dimensions(MASKABLE_512_PNG.bytes), (512, 512));

        // ICO header and 3 embedded sizes (16, 32, 48)
        assert!(FAVICON_ICO.bytes.len() > 22);
        assert_eq!(&FAVICON_ICO.bytes[..4], b"\x00\x00\x01\x00");
        let ico_count = u16::from_le_bytes(FAVICON_ICO.bytes[4..6].try_into().unwrap());
        assert_eq!(ico_count, 3);
        let root_ico = client
            .get(format!("{base}/favicon.ico"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let brand_ico = client
            .get(format!("{base}/brand/favicon.ico"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(root_ico, brand_ico);

        // Public Sans WOFF2 headers and license
        for bytes in [PUBLIC_SANS_WOFF2.bytes, PUBLIC_SANS_ITALIC_WOFF2.bytes] {
            assert_eq!(&bytes[..4], b"wOF2");
            let declared_len = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
            assert_eq!(declared_len, bytes.len());
        }
        assert_ne!(PUBLIC_SANS_WOFF2.bytes, PUBLIC_SANS_ITALIC_WOFF2.bytes);
        let license = std::str::from_utf8(PUBLIC_SANS_LICENSE.bytes).unwrap();
        assert!(license.contains("Public Sans") && license.contains("SIL OPEN FONT LICENSE"));

        // Web manifest metadata and live icon route resolution
        let manifest_url = format!("{base}/brand/site.webmanifest");
        let manifest_resp = client.get(&manifest_url).send().await.unwrap();
        assert_eq!(manifest_resp.status(), StatusCode::OK);
        let manifest: Value = manifest_resp.json().await.unwrap();
        assert_eq!(manifest["name"], "Harksome");
        assert_eq!(manifest["short_name"], "Harksome");
        assert_eq!(manifest["theme_color"], "#171719");
        assert_eq!(manifest["background_color"], "#FFFFFF");

        let parsed_manifest = Url::parse(&manifest_url).unwrap();
        let icons = manifest["icons"].as_array().unwrap();
        assert_eq!(icons.len(), 3);
        for icon in icons {
            let src = icon["src"].as_str().unwrap();
            let resolved = parsed_manifest.join(src).unwrap();
            assert!(
                resolved.path().starts_with("/brand/"),
                "manifest icon should resolve under /brand/: {resolved}"
            );
            let icon_resp = client.get(resolved.as_str()).send().await.unwrap();
            assert_eq!(icon_resp.status(), StatusCode::OK, "GET {resolved}");
            let icon_ct = icon["type"].as_str().unwrap();
            assert_eq!(icon_resp.headers()[header::CONTENT_TYPE], icon_ct);
            let icon_bytes = icon_resp.bytes().await.unwrap();
            let (w, h) = png_dimensions(&icon_bytes);
            assert_eq!(format!("{w}x{h}"), icon["sizes"].as_str().unwrap());
        }
    }

    #[tokio::test]
    async fn supports_head_conditional_etag_and_preserves_default_no_store_elsewhere() {
        let base = spawn_test_server().await;
        let client = reqwest::Client::new();
        let font_url = format!("{base}/brand/public-sans.woff2");

        // HEAD returns metadata with expected Content-Length and empty body
        let head = client.head(&font_url).send().await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        let h = head.headers();
        assert_eq!(h[header::CONTENT_TYPE], "font/woff2");
        assert_eq!(h[header::CACHE_CONTROL], CACHE_CONTROL);
        let expected_len = PUBLIC_SANS_WOFF2.bytes.len().to_string();
        assert_eq!(h[header::CONTENT_LENGTH], expected_len);
        let etag = h[header::ETAG].to_str().unwrap().to_owned();
        assert!(head.bytes().await.unwrap().is_empty());

        // Matching If-None-Match (exact, weak, list, wildcard) returns 304 without body
        for header_val in [
            etag.clone(),
            format!("W/{etag}"),
            format!("\"other\", {etag}"),
            "*".to_owned(),
        ] {
            let resp = client
                .get(&font_url)
                .header(header::IF_NONE_MATCH, header_val.as_str())
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED, "{header_val}");
            let h = resp.headers();
            assert_eq!(h[header::ETAG], etag.as_str());
            assert_eq!(h[header::CACHE_CONTROL], CACHE_CONTROL);
            assert_eq!(h[header::CONTENT_SECURITY_POLICY], ASSET_CSP);
            assert!(resp.bytes().await.unwrap().is_empty());
        }

        // Non-matching If-None-Match returns full 200 OK
        let mismatch = client
            .get(&font_url)
            .header(header::IF_NONE_MATCH, "\"deadbeef\"")
            .send()
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::OK);
        let body = mismatch.bytes().await.unwrap();
        assert_eq!(body.as_ref(), PUBLIC_SANS_WOFF2.bytes);

        // Non-GET method is rejected with 405 and default no-store
        let lockup_url = format!("{base}/brand/lockup.svg");
        let post = client.post(&lockup_url).send().await.unwrap();
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(post.headers()[header::CACHE_CONTROL], "no-store");

        // Unknown brand path returns 404 with default no-store
        let missing_url = format!("{base}/brand/does-not-exist.svg");
        let missing = client.get(&missing_url).send().await.unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing.headers()[header::CACHE_CONTROL], "no-store");

        // Other application routes retain no-store and the default app CSP
        let stub_url = format!("{base}/health-stub");
        let stub = client.get(&stub_url).send().await.unwrap();
        assert_eq!(stub.status(), StatusCode::OK);
        let h = stub.headers();
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        let app_csp = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(app_csp.contains("font-src 'self' data:"));
        assert!(app_csp.contains("img-src 'self' data:"));
        assert!(app_csp.contains("manifest-src 'self'"));
        assert!(app_csp.contains("frame-ancestors 'none'"));
    }
}
