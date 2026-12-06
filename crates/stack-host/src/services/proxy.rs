//! The proxy behind `@open-lakehouse/host`'s `ServiceBinding.fetch`.
//!
//! A UI addresses a service by its [key](super::ServiceKeys) and a path; it never sees a base
//! URL or a credential. [`Proxy`] resolves the key through a [`ServiceDirectory`], joins the
//! path onto the upstream's base URL (refusing anything that would leave it), adds the
//! upstream's own headers (a function's bearer token) and streams the response back.
//!
//! A service can also run inside the front end: an axum router the proxy calls in-process
//! ([`Proxy::with_in_process`]), listed as local. It wins over the directory, so a front end
//! registers one only where nothing is bound by hand.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use url::Url;

use super::directory::{Placement, ServiceDirectory, ServiceInfo, Upstream};

/// A request from a UI: a service and a path under it, never a URL.
#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ProxyRequest {
    /// The service key: the API its module serves, else its module id (`ServiceKeys`).
    pub key: String,
    pub method: String,
    /// Absolute path under the service, with the query:
    /// `/api/2.1/unity-catalog/catalogs?max_results=10`.
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// The status line and headers, sent to the UI before the body streams.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ResponseHead {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
}

/// Why a proxied request failed before (or while) a response arrived.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ProxyError {
    /// The current environment binds no such service. A UI turns this into
    /// `@open-lakehouse/host`'s `ServiceUnavailableError`.
    #[error("no service is bound for `{key}`")]
    Unbound { key: String },
    /// The UI sent something the proxy won't forward.
    #[error("invalid request: {message}")]
    InvalidRequest { message: String },
    /// The upstream couldn't be reached, or the body broke off.
    #[error("upstream error: {message}")]
    Upstream { message: String },
}

/// The response body, chunk by chunk.
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, ProxyError>> + Send>>;

/// Hop-by-hop headers, which describe one connection and are never forwarded
/// (RFC 9110 §7.6.1), plus those the client library sets itself.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "content-length",
    "host",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn forwardable(name: &str) -> bool {
    !HOP_BY_HOP.iter().any(|h| name.eq_ignore_ascii_case(h))
}

/// Where in-process requests are addressed: never dialed, only the path and query are kept.
const IN_PROCESS_BASE: &str = "http://in-process.invalid/";

/// Resolves services and forwards requests to them.
#[derive(Clone)]
pub struct Proxy {
    client: reqwest::Client,
    directory: Arc<dyn ServiceDirectory>,
    in_process: BTreeMap<String, axum::Router>,
}

impl Proxy {
    pub fn new(directory: Arc<dyn ServiceDirectory>) -> Self {
        Proxy {
            client: reqwest::Client::new(),
            directory,
            in_process: BTreeMap::new(),
        }
    }

    /// Serve `key` with `router`, in-process, ahead of the directory.
    pub fn with_in_process(mut self, key: impl Into<String>, router: axum::Router) -> Self {
        self.in_process.insert(key.into(), router);
        self
    }

    /// The services a UI can reach: the in-process ones, then the directory's.
    pub fn services(&self) -> Vec<ServiceInfo> {
        let mut services: Vec<ServiceInfo> = self
            .in_process
            .keys()
            .map(|key| ServiceInfo {
                key: key.clone(),
                placement: Placement::Local,
            })
            .collect();
        services.extend(
            self.directory
                .list()
                .into_iter()
                .filter(|s| !self.in_process.contains_key(&s.key)),
        );
        services
    }

    /// The upstream and the URL `request` goes to.
    pub fn target(&self, request: &ProxyRequest) -> Result<(Upstream, Url), ProxyError> {
        let upstream = self
            .directory
            .resolve(&request.key)
            .ok_or_else(|| ProxyError::Unbound {
                key: request.key.clone(),
            })?;
        let url = join_under(&upstream.base_url, &request.path)?;
        Ok((upstream, url))
    }

    /// Send `request`; the head arrives with the result, the body as a stream.
    pub async fn send(
        &self,
        request: ProxyRequest,
    ) -> Result<(ResponseHead, BodyStream), ProxyError> {
        if let Some(router) = self.in_process.get(&request.key) {
            return send_in_process(router.clone(), request).await;
        }
        let (upstream, url) = self.target(&request)?;
        let method = reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|_| {
            ProxyError::InvalidRequest {
                message: format!("bad method `{}`", request.method),
            }
        })?;
        let mut builder = self.client.request(method, url);
        for (name, value) in &request.headers {
            let overridden = upstream
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(name));
            if forwardable(name) && !overridden {
                builder = builder.header(name, value);
            }
        }
        for (name, value) in &upstream.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder.send().await.map_err(upstream_error)?;
        let head = response_head(response.status(), response.headers());
        let body = response.bytes_stream().map_err(upstream_error).boxed();
        Ok((head, body))
    }
}

fn response_head(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> ResponseHead {
    ResponseHead {
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or_default().to_owned(),
        headers: headers
            .iter()
            .filter(|(name, _)| forwardable(name.as_str()))
            .filter_map(|(name, value)| {
                Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
            })
            .collect(),
    }
}

/// `request` through `router`, without a socket. The path is checked as for an upstream.
async fn send_in_process(
    router: axum::Router,
    request: ProxyRequest,
) -> Result<(ResponseHead, BodyStream), ProxyError> {
    use tower::ServiceExt;

    let base = Url::parse(IN_PROCESS_BASE).expect("a valid base");
    let url = join_under(&base, &request.path)?;
    let invalid = |message: String| ProxyError::InvalidRequest { message };
    let uri = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let mut builder = axum::http::Request::builder()
        .method(request.method.as_str())
        .uri(uri);
    for (name, value) in &request.headers {
        if forwardable(name) {
            builder = builder.header(name, value);
        }
    }
    let http_request = builder
        .body(axum::body::Body::from(request.body.unwrap_or_default()))
        .map_err(|e| invalid(e.to_string()))?;
    let response = match router.oneshot(http_request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    // axum's `http` is the one reqwest re-exports, so the head maps the same way.
    let head = response_head(response.status(), response.headers());
    let body = response
        .into_body()
        .into_data_stream()
        .map_err(|e| ProxyError::Upstream {
            message: e.to_string(),
        })
        .boxed();
    Ok((head, body))
}

fn upstream_error(e: reqwest::Error) -> ProxyError {
    ProxyError::Upstream {
        message: e.without_url().to_string(),
    }
}

/// `path` (with its query) under `base`, refusing anything that would leave `base`: another
/// origin, a scheme-relative path, or `..` above `base`'s path.
pub fn join_under(base: &Url, path: &str) -> Result<Url, ProxyError> {
    let invalid = |message: &str| ProxyError::InvalidRequest {
        message: format!("{message}: `{path}`"),
    };
    if !path.starts_with('/') || path.starts_with("//") || path.contains('\\') {
        return Err(invalid("path must be absolute under the service"));
    }
    let prefix = base.path().trim_end_matches('/');
    let mut url = base.clone();
    let (p, query) = match path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path, None),
    };
    // Setting the path normalizes `.` and `..` segments, so check the prefix afterwards.
    url.set_path(&format!("{prefix}{p}"));
    url.set_query(query);
    url.set_fragment(None);
    let within = url.path() == prefix
        || url
            .path()
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'));
    if url.origin() != base.origin() || !within {
        return Err(invalid("path leaves the service"));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::services::StaticDirectory;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn request(key: &str, path: &str) -> ProxyRequest {
        ProxyRequest {
            key: key.into(),
            method: "GET".into(),
            path: path.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    #[test]
    fn an_empty_directory_binds_nothing() {
        let proxy = Proxy::new(Arc::new(StaticDirectory::default()));
        assert!(proxy.services().is_empty());
        assert_eq!(
            proxy.target(&request("unity-catalog", "/")).unwrap_err(),
            ProxyError::Unbound {
                key: "unity-catalog".into()
            }
        );
        assert_eq!(
            serde_json::to_value(ProxyError::Unbound { key: "x".into() }).unwrap(),
            serde_json::json!({"kind": "unbound", "key": "x"})
        );
    }

    #[test]
    fn joins_under_the_base_path() {
        let base = url("http://127.0.0.1:8080/uc/");
        assert_eq!(
            join_under(&base, "/api/2.1/catalogs?max_results=1")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8080/uc/api/2.1/catalogs?max_results=1"
        );
        assert_eq!(
            join_under(&url("http://h"), "/x").unwrap().as_str(),
            "http://h/x"
        );
    }

    #[test]
    fn refuses_paths_that_leave_the_service() {
        let base = url("http://127.0.0.1:8080/uc");
        for path in [
            "relative",
            "//evil.example/x",
            "/../admin",
            "/a/../../admin",
            "/%2e%2e/admin",
            "\\evil",
            "http://evil.example/",
        ] {
            assert!(
                matches!(
                    join_under(&base, path),
                    Err(ProxyError::InvalidRequest { .. })
                ),
                "{path} should be refused, got {:?}",
                join_under(&base, path)
            );
        }
        // `..` that stays inside is fine.
        assert_eq!(
            join_under(&base, "/a/../b").unwrap().as_str(),
            "http://127.0.0.1:8080/uc/b"
        );
    }

    /// One HTTP/1.1 exchange: returns the raw request it read, answers with a chunked body.
    async fn serve_once(listener: TcpListener, chunks: &'static [&'static str]) -> String {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0; 8192];
        let mut req = Vec::new();
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            req.extend_from_slice(&buf[..n]);
            if n == 0 || req.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let mut resp = String::from(
            "HTTP/1.1 201 Created\r\ncontent-type: text/plain\r\nx-upstream: yes\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n",
        );
        for c in chunks {
            resp.push_str(&format!("{:x}\r\n{c}\r\n", c.len()));
        }
        resp.push_str("0\r\n\r\n");
        sock.write_all(resp.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&req).into_owned()
    }

    async fn collect(body: BodyStream) -> String {
        let chunks: Vec<Bytes> = body.try_collect().await.unwrap();
        String::from_utf8(chunks.concat()).unwrap()
    }

    #[tokio::test]
    async fn in_process_routers_win_and_see_the_path_query_and_body() {
        use axum::routing::post;

        let router = axum::Router::new().route(
            "/svc/{name}",
            post(
                |axum::extract::Path(name): axum::extract::Path<String>,
                 uri: axum::http::Uri,
                 headers: axum::http::HeaderMap,
                 body: String| async move {
                    let kind = headers["content-type"].to_str().unwrap().to_owned();
                    (
                        [("x-seen", "yes"), ("connection", "close")],
                        format!("{name} {} {kind} {body}", uri.query().unwrap_or("")),
                    )
                },
            ),
        );
        // Bound by the directory too: the in-process router answers.
        let directory = StaticDirectory::parse("app=http://127.0.0.1:9").unwrap();
        let proxy = Proxy::new(Arc::new(directory)).with_in_process("app", router);
        assert_eq!(
            proxy.services(),
            vec![ServiceInfo {
                key: "app".into(),
                placement: Placement::Local,
            }]
        );
        let (head, body) = proxy
            .send(ProxyRequest {
                method: "POST".into(),
                headers: vec![("content-type".into(), "text/plain".into())],
                body: Some(b"hello".to_vec()),
                ..request("app", "/svc/a?x=1")
            })
            .await
            .unwrap();
        assert_eq!(head.status, 200);
        assert!(head.headers.contains(&("x-seen".into(), "yes".into())));
        assert!(!head.headers.iter().any(|(n, _)| n == "connection"));
        assert_eq!(collect(body).await, "a x=1 text/plain hello");

        let (head, _) = proxy.send(request("app", "/nowhere")).await.unwrap();
        assert_eq!(head.status, 404);
        assert!(matches!(
            proxy.send(request("app", "//evil.example/x")).await,
            Err(ProxyError::InvalidRequest { .. })
        ));
    }

    #[tokio::test]
    async fn forwards_and_streams() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_once(listener, &["hello ", "streamed ", "world"]));

        let mut upstream = Upstream::new(url(&format!("http://{addr}/base/")), Placement::Local);
        upstream
            .headers
            .push(("authorization".into(), "Bearer secret".into()));
        let proxy = Proxy::new(Arc::new(StaticDirectory::default().with("svc", upstream)));

        let mut req = request("svc", "/items?q=1");
        req.headers = vec![
            ("accept".into(), "text/plain".into()),
            ("authorization".into(), "Bearer from-ui".into()),
            ("host".into(), "evil.example".into()),
        ];
        let (head, body) = proxy.send(req).await.unwrap();
        assert_eq!(head.status, 201);
        assert_eq!(head.status_text, "Created");
        assert!(head.headers.contains(&("x-upstream".into(), "yes".into())));
        assert!(
            !head
                .headers
                .iter()
                .any(|(n, _)| n == "transfer-encoding" || n == "connection"),
            "{:?}",
            head.headers
        );
        assert_eq!(collect(body).await, "hello streamed world");

        let raw = server.await.unwrap().to_ascii_lowercase();
        assert!(raw.starts_with("get /base/items?q=1 http/1.1"), "{raw}");
        assert!(raw.contains("authorization: bearer secret"), "{raw}");
        assert!(!raw.contains("from-ui"), "{raw}");
        assert!(!raw.contains("evil.example"), "{raw}");
        assert!(raw.contains("accept: text/plain"), "{raw}");
    }

    #[tokio::test]
    async fn unreachable_upstream_is_an_upstream_error() {
        // Bind and drop, so the port is (very likely) closed.
        let addr = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let proxy = Proxy::new(Arc::new(StaticDirectory::default().with(
            "svc",
            Upstream::new(url(&format!("http://{addr}/")), Placement::Local),
        )));
        let err = proxy.send(request("svc", "/")).await.err().unwrap();
        assert!(matches!(err, ProxyError::Upstream { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn bad_method_is_invalid() {
        let proxy = Proxy::new(Arc::new(StaticDirectory::default().with(
            "svc",
            Upstream::new(url("http://127.0.0.1:1/"), Placement::Local),
        )));
        let mut req = request("svc", "/");
        req.method = "GE T".into();
        assert!(matches!(
            proxy.send(req).await.err().unwrap(),
            ProxyError::InvalidRequest { .. }
        ));
    }
}
