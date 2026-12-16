//! `ListKinds` and `ListTypes` declare plain proto3 paging fields (`int32 max_results`,
//! `string page_token`, `string next_page_token`): zero and the empty string mean unset. The
//! generated `into_stream` must follow the cursor and hold the `max_results` cap with them.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{OriginalUri, Query, State};
use axum::routing::get;
use futures::TryStreamExt;
use serde_json::{Value, json};

use crate::codegen::kind::{KindClient, KindServiceClient, ListKindsBuilder};
use crate::codegen::transport::HttpClient;
use crate::models::edge::v1::{Kind, Variety};

/// The query strings the server saw, in order.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<String>>>);

impl Seen {
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[derive(serde::Deserialize)]
struct Paging {
    #[serde(default)]
    max_results: i32,
    #[serde(default)]
    page_token: String,
}

/// Three items over two pages: the first page holds at most two, the second the rest, so a
/// cap of 1 is smaller than a page and a cap of 3 spans both. `max_results = 0` is unset.
fn page(items: &[&str], paging: &Paging) -> (Vec<String>, String) {
    let start = match paging.page_token.as_str() {
        "" => 0,
        "p2" => 2,
        other => panic!("unexpected page token {other:?}"),
    };
    let size = match paging.max_results {
        0 => 2,
        n => (n as usize).min(2),
    };
    let end = (start + size).min(items.len());
    let next = if end < items.len() {
        "p2".to_string()
    } else {
        String::new()
    };
    (
        items[start..end].iter().map(|s| s.to_string()).collect(),
        next,
    )
}

async fn list_kinds(
    State(seen): State<Seen>,
    uri: OriginalUri,
    Query(paging): Query<Paging>,
) -> axum::Json<Value> {
    seen.0
        .lock()
        .unwrap()
        .push(uri.query().unwrap_or_default().to_string());
    let (names, next) = page(&["k1", "k2", "k3"], &paging);
    let kinds: Vec<Value> = names.iter().map(|n| json!({ "type": n })).collect();
    axum::Json(json!({ "kinds": kinds, "nextPageToken": next }))
}

async fn list_types(
    State(seen): State<Seen>,
    uri: OriginalUri,
    Query(paging): Query<Paging>,
) -> axum::Json<Value> {
    seen.0
        .lock()
        .unwrap()
        .push(uri.query().unwrap_or_default().to_string());
    let (names, next) = page(&["t1", "t2", "t3"], &paging);
    let types: Vec<Value> = names.iter().map(|n| json!({ "name": n })).collect();
    axum::Json(json!({ "types": types, "nextPageToken": next }))
}

/// A local server and a `KindService` client on it.
async fn serve() -> (KindServiceClient, Seen) {
    let seen = Seen::default();
    let app = Router::new()
        .route("/kinds", get(list_kinds))
        .route("/types", get(list_types))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = KindServiceClient::new(
        HttpClient::new(reqwest::Client::new()),
        base.parse().unwrap(),
    );
    (client, seen)
}

async fn kinds(client: &KindServiceClient, max_results: i32) -> Vec<String> {
    let kinds: Vec<Kind> = ListKindsBuilder::new(client.clone(), max_results, "")
        .into_stream()
        .try_collect()
        .await
        .unwrap();
    kinds.into_iter().map(|k| k.r#type).collect()
}

#[tokio::test]
async fn plain_paging_fields_read_all_pages() {
    let (client, seen) = serve().await;
    assert_eq!(kinds(&client, 0).await, ["k1", "k2", "k3"]);
    // Unset `max_results` stays zero; the empty `next_page_token` of the last page ends the stream.
    assert_eq!(
        seen.all(),
        ["max_results=0&page_token=", "max_results=0&page_token=p2"]
    );
}

#[tokio::test]
async fn plain_paging_fields_hold_the_cap() {
    let (client, seen) = serve().await;
    // Smaller than a page: one request, truncated.
    assert_eq!(kinds(&client, 1).await, ["k1"]);
    // Over two pages: the second asks only for what is still wanted.
    assert_eq!(kinds(&client, 3).await, ["k1", "k2", "k3"]);
    assert_eq!(
        seen.all(),
        [
            "max_results=1&page_token=",
            "max_results=3&page_token=",
            "max_results=1&page_token=p2"
        ]
    );
}

/// The child list of the resource client (`KindClient::list_types`) streams the same way.
#[tokio::test]
async fn plain_paging_fields_on_a_child_list() {
    let (client, seen) = serve().await;
    let types: Vec<Variety> = KindClient::new("k1", client)
        .list_types(0, "")
        .into_stream()
        .try_collect()
        .await
        .unwrap();
    let names: Vec<_> = types.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["t1", "t2", "t3"]);
    assert_eq!(
        seen.all(),
        [
            "kind_name=k1&max_results=0&page_token=",
            "kind_name=k1&max_results=0&page_token=p2"
        ]
    );
}
