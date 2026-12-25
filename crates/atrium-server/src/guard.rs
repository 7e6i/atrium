use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Reject requests that did not arrive over a loopback connection.
///
/// Trusted-local routes (filesystem browsing, node process control) are safe
/// only because the listener is bound to loopback. This guard makes that an
/// explicit, testable property instead of an assumption: binding the agent to
/// a LAN address will not silently expose them.
pub async fn loopback_only(req: Request<Body>, next: Next) -> Response {
    let remote = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0);
    let Some(addr) = remote else {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "detail": "trusted local API requires a loopback connection",
            })),
        )
            .into_response();
    };
    let allowed = match addr.ip() {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| v4.is_loopback())
                    .unwrap_or(false)
        }
    };
    if !allowed {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "detail": "trusted local API is only available on localhost",
            })),
        )
            .into_response();
    }
    next.run(req).await
}

/// Attach the bundle MIME type to a byte body.
pub fn bytes_response(bytes: Vec<u8>, mime: &'static str) -> Response {
    ([(header::CONTENT_TYPE, mime)], Body::from(bytes)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;

    async fn ok() -> &'static str {
        "ok"
    }

    fn app() -> Router {
        Router::new()
            .route("/local", get(ok))
            .layer(axum::middleware::from_fn(loopback_only))
    }

    #[tokio::test]
    async fn allows_loopback_and_denies_remote() {
        use tower::ServiceExt;
        let req = |addr: &str| {
            let mut request = Request::builder()
                .uri("/local")
                .body(Body::empty())
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                addr.parse::<std::net::SocketAddr>().unwrap(),
            ));
            request
        };
        let allowed = app().oneshot(req("127.0.0.1:5000")).await.unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
        let denied = app().oneshot(req("192.168.1.10:5000")).await.unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    }
}
