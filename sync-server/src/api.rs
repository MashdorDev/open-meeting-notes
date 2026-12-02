//! HTTP routes. Everything but /health needs `Authorization: Bearer <token>`.

use crate::store::{self, Change, Outcome, Record, KINDS};
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

/// A push carries lines with word times; a long meeting's first push is a
/// few MB.
const MAX_PUSH_BYTES: usize = 32 * 1024 * 1024;
const MAX_PUSH_CHANGES: usize = 5000;
const DEFAULT_PULL_LIMIT: i64 = 500;
const MAX_PULL_LIMIT: i64 = 2000;
/// A change stamped further ahead than this would win every later conflict
/// for its record (a bad clock, or microseconds sent as milliseconds).
const MAX_CLOCK_AHEAD_MS: i64 = 5 * 60 * 1000;

#[derive(Clone)]
struct Device(String);

pub fn router(pool: SqlitePool, files: crate::files::Files) -> Router {
    Router::new()
        .route("/push", post(push))
        .route("/pull", get(pull))
        .route("/files/{sha}", get(crate::files::get))
        .route("/files/{sha}/parts/{part}", put(crate::files::put_part))
        .route("/files/{sha}/finish", post(crate::files::finish))
        .route_layer(middleware::from_fn_with_state(pool.clone(), auth))
        .layer(Extension(files))
        .route("/health", get(|| async { "ok" }))
        .layer(DefaultBodyLimit::max(MAX_PUSH_BYTES))
        .with_state(pool)
}

async fn auth(State(pool): State<SqlitePool>, mut request: Request, next: Next) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(token) = token else { return StatusCode::UNAUTHORIZED.into_response() };
    match store::device_for_token(&pool, token).await {
        Ok(Some(device)) => {
            request.extensions_mut().insert(Device(device));
            next.run(request).await
        }
        Ok(None) => StatusCode::UNAUTHORIZED.into_response(),
        Err(e) => internal(e),
    }
}

fn internal(e: anyhow::Error) -> Response {
    log::error!("{e:#}");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

#[derive(Deserialize)]
struct PushRequest {
    changes: Vec<Change>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Accepted {
    kind: String,
    id: String,
    seq: i64,
}

#[derive(Serialize, Deserialize, Debug)]
struct PushResponse {
    accepted: Vec<Accepted>,
    /// The server's newer versions of changes it refused.
    rejected: Vec<Record>,
}

async fn push(
    State(pool): State<SqlitePool>,
    Extension(Device(device)): Extension<Device>,
    Json(request): Json<PushRequest>,
) -> Response {
    if request.changes.len() > MAX_PUSH_CHANGES {
        return (StatusCode::PAYLOAD_TOO_LARGE, format!("at most {MAX_PUSH_CHANGES} changes per push")).into_response();
    }
    if let Some(bad) = request.changes.iter().find(|c| !KINDS.contains(&c.kind.as_str()) || c.id.is_empty()) {
        return (StatusCode::BAD_REQUEST, format!("unknown kind or empty id: {} {:?}", bad.kind, bad.id)).into_response();
    }
    let latest = crate::now_ms() + MAX_CLOCK_AHEAD_MS;
    if let Some(bad) = request.changes.iter().find(|c| c.updated_at > latest) {
        return (StatusCode::BAD_REQUEST, format!("{} {} is stamped in the future; check this machine's clock", bad.kind, bad.id))
            .into_response();
    }
    let outcomes = match store::apply_all(&pool, &request.changes, &device).await {
        Ok(outcomes) => outcomes,
        Err(e) => return internal(e),
    };
    let mut response = PushResponse { accepted: Vec::new(), rejected: Vec::new() };
    for (change, outcome) in request.changes.iter().zip(outcomes) {
        match outcome {
            Outcome::Accepted(seq) => {
                response.accepted.push(Accepted { kind: change.kind.clone(), id: change.id.clone(), seq })
            }
            Outcome::Rejected(current) => response.rejected.push(current),
        }
    }
    log::info!("{device}: pushed {}, accepted {}", request.changes.len(), response.accepted.len());
    Json(response).into_response()
}

#[derive(Deserialize)]
struct PullQuery {
    #[serde(default)]
    since: i64,
    limit: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug)]
struct PullResponse {
    records: Vec<Record>,
    /// Pass as `since` next time; equal to the request's when nothing is new.
    next: i64,
    /// Whether more records are waiting past this page.
    more: bool,
}

async fn pull(State(pool): State<SqlitePool>, Query(query): Query<PullQuery>) -> Response {
    let limit = query.limit.unwrap_or(DEFAULT_PULL_LIMIT).clamp(1, MAX_PULL_LIMIT);
    match store::changes_since(&pool, query.since, limit).await {
        Ok(records) => {
            let next = records.last().map_or(query.since, |r| r.seq);
            let more = records.len() as i64 == limit;
            Json(PullResponse { records, next, more }).into_response()
        }
        Err(e) => internal(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::json;
    use tower::ServiceExt;

    struct Server {
        router: Router,
        laptop: String,
        desktop: String,
        _dir: TempDir,
    }

    /// A data folder removed when the test ends.
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn server() -> Server {
        let dir = std::env::temp_dir().join(format!("omn-sync-test-{}", rand::random::<u64>()));
        let pool = store::open(&dir).await.unwrap();
        let laptop = store::add_device(&pool, "laptop", 0).await.unwrap();
        let desktop = store::add_device(&pool, "desktop", 0).await.unwrap();
        Server { router: router(pool, crate::files::Files::new(dir.clone())), laptop, desktop, _dir: TempDir(dir) }
    }

    async fn call(router: &Router, method: &str, uri: &str, token: Option<&str>, body: Option<serde_json::Value>) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let request = request.body(body.map_or(Body::empty(), |b| Body::from(b.to_string()))).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    async fn raw(router: &Router, method: &str, uri: &str, token: &str, range: Option<&str>, body: Vec<u8>) -> (StatusCode, Vec<u8>) {
        let mut request = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(range) = range {
            request = request.header(header::RANGE, range);
        }
        let response = router.clone().oneshot(request.body(Body::from(body)).unwrap()).await.unwrap();
        let status = response.status();
        (status, axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
    }

    #[tokio::test]
    async fn a_file_uploaded_in_parts_is_kept_under_its_hash_and_read_back_by_range() {
        let s = server().await;
        let content = b"hello, meeting audio".to_vec();
        let sha = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&content));
        let url = format!("/files/{sha}");
        assert_eq!(raw(&s.router, "GET", &url, &s.laptop, None, vec![]).await.0, StatusCode::NOT_FOUND);

        // Out of order, and part 0 twice, as after a retry.
        assert_eq!(raw(&s.router, "PUT", &format!("{url}/parts/1"), &s.laptop, None, content[7..].to_vec()).await.0, StatusCode::NO_CONTENT);
        assert_eq!(raw(&s.router, "PUT", &format!("{url}/parts/0"), &s.laptop, None, content[..7].to_vec()).await.0, StatusCode::NO_CONTENT);
        assert_eq!(raw(&s.router, "PUT", &format!("{url}/parts/0"), &s.laptop, None, content[..7].to_vec()).await.0, StatusCode::NO_CONTENT);
        let (status, _) = call(&s.router, "POST", &format!("{url}/finish"), Some(&s.laptop), Some(json!({ "parts": 3 }))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = call(&s.router, "POST", &format!("{url}/finish"), Some(&s.laptop), Some(json!({ "parts": 2 }))).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        assert_eq!(raw(&s.router, "GET", &url, &s.desktop, None, vec![]).await, (StatusCode::OK, content.clone()));
        assert_eq!(raw(&s.router, "HEAD", &url, &s.desktop, None, vec![]).await, (StatusCode::OK, vec![]));
        assert_eq!(raw(&s.router, "GET", &url, &s.desktop, Some("bytes=7-"), vec![]).await, (StatusCode::PARTIAL_CONTENT, content[7..].to_vec()));
        assert_eq!(raw(&s.router, "GET", &url, &s.desktop, Some("bytes=99-"), vec![]).await.0, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(raw(&s.router, "GET", &url, "wrong", None, vec![]).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn two_finishes_at_once_store_the_file_once_and_whole() {
        let s = server().await;
        let content: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let sha = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&content));
        let url = format!("/files/{sha}");
        for (n, part) in content.chunks(1_000_000).enumerate() {
            raw(&s.router, "PUT", &format!("{url}/parts/{n}"), &s.laptop, None, part.to_vec()).await;
        }
        let finish_url = format!("{url}/finish");
        let finish = || call(&s.router, "POST", &finish_url, Some(&s.laptop), Some(json!({ "parts": 3 })));
        let (a, b) = tokio::join!(finish(), finish());
        assert_eq!((a.0, b.0), (StatusCode::NO_CONTENT, StatusCode::NO_CONTENT));
        assert_eq!(raw(&s.router, "GET", &url, &s.desktop, None, vec![]).await, (StatusCode::OK, content));
    }

    #[tokio::test]
    async fn parts_that_do_not_match_their_hash_are_thrown_away() {
        let s = server().await;
        let url = format!("/files/{}", "a".repeat(64));
        raw(&s.router, "PUT", &format!("{url}/parts/0"), &s.laptop, None, b"not that".to_vec()).await;
        let (status, _) = call(&s.router, "POST", &format!("{url}/finish"), Some(&s.laptop), Some(json!({ "parts": 1 }))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(raw(&s.router, "GET", &url, &s.laptop, None, vec![]).await.0, StatusCode::NOT_FOUND);
        assert_eq!(raw(&s.router, "PUT", "/files/not-a-hash/parts/0", &s.laptop, None, vec![]).await.0, StatusCode::BAD_REQUEST);
    }

    fn change(id: &str, title: &str, updated_at: i64) -> serde_json::Value {
        json!({ "kind": "meeting", "id": id, "body": { "title": title }, "updated_at": updated_at })
    }

    #[tokio::test]
    async fn a_change_pushed_by_one_device_is_pulled_by_another() {
        let s = server().await;
        let (status, pushed) = call(&s.router, "POST", "/push", Some(&s.laptop), Some(json!({ "changes": [change("meeting-1", "Standup", 100)] }))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(pushed["accepted"][0]["seq"], 1);
        let (_, pulled) = call(&s.router, "GET", "/pull?since=0", Some(&s.desktop), None).await;
        assert_eq!(pulled["records"][0]["body"]["title"], "Standup");
        assert_eq!(pulled["records"][0]["device"], "laptop");
        assert_eq!(pulled["next"], 1);
        let (_, again) = call(&s.router, "GET", "/pull?since=1", Some(&s.desktop), None).await;
        assert_eq!(again["records"], json!([]));
        assert_eq!(again["next"], 1);
    }

    #[tokio::test]
    async fn the_last_edit_wins_and_the_loser_gets_the_winner_back() {
        let s = server().await;
        call(&s.router, "POST", "/push", Some(&s.laptop), Some(json!({ "changes": [change("meeting-1", "Newer", 200)] }))).await;
        let (_, reply) = call(&s.router, "POST", "/push", Some(&s.desktop), Some(json!({ "changes": [change("meeting-1", "Older", 100)] }))).await;
        assert_eq!(reply["accepted"], json!([]));
        assert_eq!(reply["rejected"][0]["body"]["title"], "Newer");
        let (_, reply) = call(&s.router, "POST", "/push", Some(&s.desktop), Some(json!({ "changes": [change("meeting-1", "Newest", 300)] }))).await;
        assert_eq!(reply["accepted"][0]["seq"], 2);
        let (_, pulled) = call(&s.router, "GET", "/pull?since=0", Some(&s.laptop), None).await;
        assert_eq!(pulled["records"].as_array().unwrap().len(), 1);
        assert_eq!(pulled["records"][0]["body"]["title"], "Newest");
    }

    #[tokio::test]
    async fn a_delete_is_kept_as_a_tombstone() {
        let s = server().await;
        call(&s.router, "POST", "/push", Some(&s.laptop), Some(json!({ "changes": [change("meeting-1", "Standup", 100)] }))).await;
        let delete = json!({ "kind": "meeting", "id": "meeting-1", "body": null, "updated_at": 200, "deleted": true });
        call(&s.router, "POST", "/push", Some(&s.laptop), Some(json!({ "changes": [delete] }))).await;
        let (_, pulled) = call(&s.router, "GET", "/pull?since=0", Some(&s.desktop), None).await;
        assert_eq!(pulled["records"][0]["deleted"], true);
        assert_eq!(pulled["records"][0]["body"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn pull_pages_in_order() {
        let s = server().await;
        let changes: Vec<_> = (1..=5).map(|i| change(&format!("meeting-{i}"), "x", i)).collect();
        call(&s.router, "POST", "/push", Some(&s.laptop), Some(json!({ "changes": changes }))).await;
        let (_, page) = call(&s.router, "GET", "/pull?since=0&limit=3", Some(&s.laptop), None).await;
        assert_eq!((page["records"].as_array().unwrap().len(), page["next"].clone(), page["more"].clone()), (3, json!(3), json!(true)));
        let (_, rest) = call(&s.router, "GET", "/pull?since=3&limit=3", Some(&s.laptop), None).await;
        assert_eq!(rest["records"][0]["id"], "meeting-4");
        assert_eq!(rest["more"], false);
    }

    #[tokio::test]
    async fn a_missing_or_wrong_token_or_unknown_kind_is_refused() {
        let s = server().await;
        assert_eq!(call(&s.router, "GET", "/pull", None, None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&s.router, "GET", "/pull", Some("nope"), None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&s.router, "GET", "/health", None, None).await.0, StatusCode::OK);
        let bad = json!({ "changes": [{ "kind": "settings", "id": "1", "body": {}, "updated_at": 1 }] });
        assert_eq!(call(&s.router, "POST", "/push", Some(&s.laptop), Some(bad)).await.0, StatusCode::BAD_REQUEST);
        // Microseconds sent as milliseconds: year 58000.
        let future = json!({ "changes": [change("meeting-1", "x", crate::now_ms() * 1000)] });
        assert_eq!(call(&s.router, "POST", "/push", Some(&s.laptop), Some(future)).await.0, StatusCode::BAD_REQUEST);
    }
}
