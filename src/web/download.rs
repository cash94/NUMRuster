use super::App;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use httpdate::HttpDate;
use std::{ops::Range, time::UNIX_EPOCH};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
};
use tokio_util::io::ReaderStream;

fn release_type(path: &str) -> Option<&'static str> {
    if path == "rutor.ls" {
        Some("application/octet-stream")
    } else if path.ends_with(".json")
        && path
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        && !path.starts_with('.')
    {
        Some("application/json")
    } else if path
        .strip_prefix("imgs/")
        .and_then(|s| s.strip_suffix(".png"))
        .is_some_and(|n| n.parse::<u32>().is_ok())
    {
        Some("image/png")
    } else {
        None
    }
}

pub(super) async fn release(
    State(app): State<App>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let mime = release_type(&path).ok_or(StatusCode::NOT_FOUND)?;
    let root = fs::canonicalize(app.paths.releases)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let file = fs::canonicalize(root.join(path))
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !file.starts_with(root) {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut file = fs::File::open(file)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let meta = file.metadata().await.map_err(|_| StatusCode::NOT_FOUND)?;
    if !meta.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }

    // Take size, timestamp and bytes from the same open file. A job can
    // atomically replace the published path while a download is in progress.
    let size = meta.len();
    let modified = meta
        .modified()
        .ok()
        .filter(|t| {
            t.duration_since(UNIX_EPOCH)
                .is_ok_and(|d| d.as_secs() < 253402300800)
        })
        .map(HttpDate::from);
    let date = |key| headers.get(key)?.to_str().ok()?.parse::<HttpDate>().ok();
    let mut response = Response::builder().header(header::ACCEPT_RANGES, "bytes");
    if let Some(stamp) = modified {
        response = response.header(header::LAST_MODIFIED, stamp.to_string());
        if !headers.contains_key(header::IF_NONE_MATCH)
            && date(header::IF_MODIFIED_SINCE).is_some_and(|since| since >= stamp)
        {
            return Ok(response
                .status(StatusCode::NOT_MODIFIED)
                .body(Body::empty())
                .unwrap());
        }
    }
    let resume = !headers.contains_key(header::IF_RANGE)
        || (modified.is_some() && date(header::IF_RANGE) == modified);
    let mut length = size;
    if resume && let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        match single_range(range, size) {
            Ok(Some(part)) => {
                length = part.end - part.start;
                file.seek(SeekFrom::Start(part.start))
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                response = response.status(StatusCode::PARTIAL_CONTENT).header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{size}", part.start, part.end - 1),
                );
            }
            Ok(None) => {}
            Err(()) => {
                return Ok(response
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                    .body(Body::empty())
                    .unwrap());
            }
        }
    }
    // Clients expect the compressed bytes directly, including for .json files.
    Ok(response
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, length)
        .body(Body::from_stream(ReaderStream::new(file.take(length))))
        .unwrap())
}

/// Return the full representation for unknown units and multipart requests.
fn single_range(raw: &str, size: u64) -> Result<Option<Range<u64>>, ()> {
    let Some(value) = raw.strip_prefix("bytes=").filter(|v| !v.contains(',')) else {
        return Ok(None);
    };
    let (left, right) = value.trim().split_once('-').ok_or(())?;
    let number = |s: &str| s.parse::<u64>().map_err(|_| ());
    let (start, end) = match (left.trim(), right.trim()) {
        ("", suffix) => (size.saturating_sub(number(suffix)?), size),
        (first, "") => (number(first)?, size),
        (first, last) => (number(first)?, number(last)?.saturating_add(1).min(size)),
    };
    if start >= end {
        return Err(());
    }
    Ok(Some(start..end))
}
