//! Meeting files (audio, speakers.json, ...), stored by SHA-256 so each is
//! uploaded once. Uploads come in parts: Cloudflare refuses request bodies
//! over 100 MB, and a long meeting's audio is bigger. A `file` record names
//! which meeting a hash belongs to; this module only stores bytes.

use axum::body::{Body, Bytes};
use axum::extract::Path;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// Parts beyond this many would be a client bug, not a meeting: at the
/// app's 16 MB parts it is 160 GB.
const MAX_PARTS: u32 = 10_000;
/// An upload untouched this long was given up on.
const ABANDONED: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone)]
pub struct Files {
    dir: PathBuf,
    /// One lock per hash: a finish retried while the first is still joining
    /// (a client timeout, Cloudflare's 100 s limit), or two devices sending
    /// the same file, would otherwise write the same temp file at once.
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl Files {
    pub fn new(dir: PathBuf) -> Self {
        Files { dir, locks: Arc::default() }
    }
    fn lock(&self, sha: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap_or_else(|e| e.into_inner()).entry(sha.to_string()).or_default().clone()
    }
    fn stored(&self, sha: &str) -> PathBuf {
        self.dir.join("files").join(sha)
    }
    fn uploads(&self, sha: &str) -> PathBuf {
        self.dir.join("uploads").join(sha)
    }
}

fn valid(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn internal(e: impl std::fmt::Display) -> Response {
    log::error!("files: {e}");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// Stores one part. Parts may come in any order and again after a dropped
/// connection.
pub async fn put_part(
    Extension(files): Extension<Files>,
    Path((sha, part)): Path<(String, u32)>,
    body: Bytes,
) -> Response {
    if !valid(&sha) || part >= MAX_PARTS {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let lock = files.lock(&sha);
    let _held = lock.lock().await;
    if tokio::fs::try_exists(files.stored(&sha)).await.unwrap_or(false) {
        return StatusCode::NO_CONTENT.into_response();
    }
    let dir = files.uploads(&sha);
    let result = async {
        tokio::fs::create_dir_all(&dir).await?;
        // Written aside and renamed, so a cut-off request leaves no short part.
        let temp = dir.join(format!("{part}.tmp"));
        tokio::fs::write(&temp, &body).await?;
        tokio::fs::rename(&temp, dir.join(part.to_string())).await
    };
    match result.await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
pub struct Finish {
    parts: u32,
}

/// Joins parts 0..parts, and keeps the result only when its hash is the
/// one it was uploaded under.
pub async fn finish(Extension(files): Extension<Files>, Path(sha): Path<String>, Json(finish): Json<Finish>) -> Response {
    if !valid(&sha) || finish.parts == 0 || finish.parts > MAX_PARTS {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let lock = files.lock(&sha);
    let _held = lock.lock().await;
    let stored = files.stored(&sha);
    if tokio::fs::try_exists(&stored).await.unwrap_or(false) {
        return StatusCode::NO_CONTENT.into_response();
    }
    let dir = files.uploads(&sha);
    for part in 0..finish.parts {
        if !tokio::fs::try_exists(dir.join(part.to_string())).await.unwrap_or(false) {
            return (StatusCode::CONFLICT, format!("part {part} is missing")).into_response();
        }
    }
    let joined = dir.join("joined.tmp");
    let result: std::io::Result<String> = async {
        let mut out = tokio::fs::File::create(&joined).await?;
        let mut hasher = Sha256::new();
        for part in 0..finish.parts {
            let bytes = tokio::fs::read(dir.join(part.to_string())).await?;
            hasher.update(&bytes);
            out.write_all(&bytes).await?;
        }
        out.flush().await?;
        Ok(format!("{:x}", hasher.finalize()))
    }
    .await;
    let actual = match result {
        Ok(actual) => actual,
        Err(e) => return internal(e),
    };
    if actual != sha {
        // Parts from a different upload, or damaged on the way.
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return (StatusCode::UNPROCESSABLE_ENTITY, format!("the parts hash to {actual}")).into_response();
    }
    let moved = async {
        tokio::fs::create_dir_all(stored.parent().expect("files dir")).await?;
        tokio::fs::rename(&joined, &stored).await?;
        tokio::fs::remove_dir_all(&dir).await
    };
    match moved.await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => internal(e),
    }
}

/// The file, or the one byte range asked for (`bytes=a-b` or `bytes=a-`),
/// so a download cut off halfway can carry on. HEAD tells whether the
/// server has it.
pub async fn get(Extension(files): Extension<Files>, Path(sha): Path<String>, method: Method, headers: HeaderMap) -> Response {
    if !valid(&sha) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut file = match tokio::fs::File::open(files.stored(&sha)).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return internal(e),
    };
    let size = match file.metadata().await {
        Ok(m) => m.len(),
        Err(e) => return internal(e),
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(|v| parse_range(v, size));
    let (status, start, end) = match range {
        None => (StatusCode::OK, 0, size),
        Some(Some((start, end))) => (StatusCode::PARTIAL_CONTENT, start, end),
        Some(None) => {
            return (StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, format!("bytes */{size}"))]).into_response()
        }
    };
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, end - start)
        .header(header::ACCEPT_RANGES, "bytes");
    if status == StatusCode::PARTIAL_CONTENT {
        response = response.header(header::CONTENT_RANGE, format!("bytes {start}-{}/{size}", end - 1));
    }
    if method == Method::HEAD {
        return response.body(Body::empty()).unwrap_or_else(internal);
    }
    if let Err(e) = file.seek(std::io::SeekFrom::Start(start)).await {
        return internal(e);
    }
    let stream = tokio_util::io::ReaderStream::new(file.take(end - start));
    response.body(Body::from_stream(stream)).unwrap_or_else(internal)
}

/// Removes uploads untouched for ABANDONED, then again every hour: a
/// device can stop halfway (a meeting deleted, a token revoked) and its
/// parts would stay on the disk.
pub async fn sweep_abandoned(files: Files) {
    let mut every = tokio::time::interval(Duration::from_secs(60 * 60));
    loop {
        every.tick().await;
        let uploads = files.dir.join("uploads");
        let Ok(mut entries) = tokio::fs::read_dir(&uploads).await else { continue };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let sha = entry.file_name().to_string_lossy().to_string();
            let lock = files.lock(&sha);
            let _held = lock.lock().await;
            if newest_change(&entry.path()).await.is_some_and(|t| t.elapsed().unwrap_or_default() > ABANDONED) {
                match tokio::fs::remove_dir_all(entry.path()).await {
                    Ok(()) => log::info!("files: removed the abandoned upload {sha}"),
                    Err(e) => log::warn!("files: could not remove the abandoned upload {sha}: {e}"),
                }
            }
        }
    }
}

async fn newest_change(dir: &FsPath) -> Option<std::time::SystemTime> {
    let mut newest = tokio::fs::metadata(dir).await.ok()?.modified().ok()?;
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Ok(modified) = entry.metadata().await.and_then(|m| m.modified()) {
            newest = newest.max(modified);
        }
    }
    Some(newest)
}

/// [start, end) of a single `bytes=` range, or None when it cannot be served.
fn parse_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end = match end.trim() {
        "" => size,
        end => end.parse::<u64>().ok()?.checked_add(1)?.min(size),
    };
    (start < end).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 10)));
        assert_eq!(parse_range("bytes=90-", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=90-500", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=-5", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }
}
