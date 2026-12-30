//! The public site and the two independent app origins share a binary, never an
//! inferred issuer. Only exact configured names can select an app router.
use super::*;
use axum::response::Redirect;
use tower::ServiceExt;
pub(super) const LEGACY: &str = "legacy.example.invalid";
pub(super) const APP: &str = "app.harksome.com";
const SITE: &str = "harksome.com";
const WWW: &str = "www.harksome.com";

#[derive(Clone)]
pub(super) struct Issuer(pub Option<String>);

pub(super) fn production(s: &str) -> bool {
    matches!(s, LEGACY | APP | SITE | WWW)
}
fn destination(req: &Request) -> Option<&'static str> {
    let headers = req.headers();
    if headers.get_all(header::HOST).iter().count() > 1 {
        return None;
    }
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let authority = req.uri().authority().map(|a| a.as_str());
    let raw = host.or(authority)?;
    if authority.is_some_and(|a| !a.eq_ignore_ascii_case(raw)) {
        return None;
    }
    let name = raw.strip_suffix(":443").unwrap_or(raw);
    [APP, LEGACY, SITE, WWW]
        .into_iter()
        .find(|d| name.eq_ignore_ascii_case(d))
}

pub(super) fn by_host(legacy: Router, app: Router) -> Router {
    Router::new().fallback(move |req: Request| {
        let selected = match destination(&req) {
            Some(APP) => Some(app.clone()),
            Some(LEGACY) => Some(legacy.clone()),
            _ => None,
        };
        async move {
            match selected {
                Some(service) => service.oneshot(req).await.unwrap(),
                None => StatusCode::MISDIRECTED_REQUEST.into_response(),
            }
        }
    })
}

async fn home() -> Response {
    (
        [("x-robots-tag", "index, follow")],
        Html(include_str!("../web/site.html")),
    )
        .into_response()
}
pub(super) fn pages() -> Router {
    Router::new()
        .route("/welcome", get(home))
        .route(
            "/help",
            get(|| async { Html(include_str!("../web/help.html")) }),
        )
        .route(
            "/privacy",
            get(|| async { Html(include_str!("../web/privacy.html")) }),
        )
        .route(
            "/terms",
            get(|| async { Html(include_str!("../web/terms.html")) }),
        )
        .route(
            "/site.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/site.css"),
                )
            }),
        )
        .route(
            "/site.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/site.js"),
                )
            }),
        )
}
pub(super) fn public_front(console: Router, hosted: bool) -> Router {
    if !hosted {
        return console;
    }
    let public = pages().merge(brand::routes()).route("/", get(home)).route(
        "/robots.txt",
        get(|| async { "User-agent: *\nAllow: /\nDisallow: /welcome\n" }),
    );
    Router::new().fallback(move |req: Request| {
        let target = destination(&req);
        let service = if matches!(target, Some(SITE | WWW)) {
            public.clone()
        } else {
            console.clone()
        };
        async move {
            if target == Some(WWW)
                && matches!(
                    *req.method(),
                    axum::http::Method::GET | axum::http::Method::HEAD
                )
            {
                return Redirect::permanent(&format!(
                    "https://harksome.com{}",
                    req.uri().path_and_query().map_or("/", |p| p.as_str())
                ))
                .into_response();
            }
            if target.is_none() && req.uri().path() != "/health" {
                return StatusCode::MISDIRECTED_REQUEST.into_response();
            }
            let page =
                target == Some(SITE) && matches!(req.uri().path(), "/privacy" | "/help" | "/terms");
            let mut response = service.oneshot(req).await.unwrap();
            if page && response.status().is_success() {
                response
                    .headers_mut()
                    .insert("x-robots-tag", "index, follow".parse().unwrap());
            }
            response
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    #[tokio::test]
    async fn site_cannot_receive_app_requests_and_both_app_origins_work() {
        let legacy = Router::new().route("/mcp", get(|| async { StatusCode::ACCEPTED }));
        let app = Router::new().route("/mcp", get(|| async { StatusCode::NO_CONTENT }));
        let router = public_front(by_host(legacy, app), true).layer(middleware::from_fn(headers));
        for (host, path, status) in [
            (SITE, "/", 200),
            (SITE, "/mcp", 404),
            (SITE, "/auth/config", 404),
            (WWW, "/", 308),
            (APP, "/mcp", 204),
            (LEGACY, "/mcp", 202),
            ("unknown.invalid", "/mcp", 421),
        ] {
            let request = Request::builder()
                .uri(path)
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap();
            let r = router.clone().oneshot(request).await.unwrap();
            assert_eq!(r.status().as_u16(), status, "{host}{path}");
            if host == SITE && path == "/" {
                assert_eq!(r.headers()["x-robots-tag"], "index, follow");
            }
        }
    }
}
