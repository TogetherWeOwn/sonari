//! `GET /v1/tracks/:id/download`: the signed file streamed through the tagger.

use catalog_core::catalog::tags::{cover_urls, track_tags};
use catalog_core::catalog::upstream::{Album, Track};
use catalog_core::jobs::SourceVersion;
use catalog_core::resolve::Kind;
use catalog_core::tagger::{Format, Picture, Tagger, Tags, MAX_PICTURE_BYTES};
use futures_util::{future, stream, Stream, StreamExt};
use worker::js_sys::Uint8Array;
use worker::wasm_bindgen::JsCast;
use worker::{
    AbortController, AbortSignal, Delay, Env, Headers, Request, RequestInit, Response,
    ResponseBody, Url,
};

use crate::cost::{self, Phase};
use crate::jobs::{Chunks, CoverCache, SourceError};
use crate::routes::{Call, Query};
use crate::session_rejection::SessionRejection;
use crate::{now_ms, track_file, upstream, upstream_body, ApiError, RequestLog};

/// Bound the file fetch well within the account transfer lease, including its body.
const FILE_HEADERS_TIMEOUT_MS: u64 = 30_000;
const FILE_TIMEOUT_MS: u32 = 600_000;

pub(crate) async fn route(
    env: &Env,
    id: &str,
    url: &Url,
    log: &mut RequestLog,
    slot: crate::jobs::TransferSlot,
) -> Result<Response, ApiError> {
    let track_id = id
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| id.parse::<u64>().ok())
        .flatten()
        .filter(|&id| id > 0)
        .ok_or(ApiError::INVALID_IDENTIFIER)?;
    let query = Query::parse(url)?;
    let quality = match query.get("quality") {
        None | Some("27") => 27,
        Some("7") => 7,
        Some("6") => 6,
        Some("5") => 5,
        _ => return Err(ApiError::INVALID_QUALITY),
    };
    let started = now_ms();
    let tagged = tagged(env, track_id, quality, &query, &log.request_id).await?;
    let (track, format, body) = (tagged.track, tagged.format, tagged.body);
    log.upstream_ms = now_ms().saturating_sub(started);

    // The slot is held until the body ends, then released; an abandoned stream drops it.
    let body = holding(body, slot);
    let mut response = Response::from_stream(body).map_err(|_| ApiError::INTERNAL)?;
    let headers = response.headers_mut();
    headers
        .set("Content-Type", format.mime())
        .and_then(|_| {
            headers.set(
                "Content-Disposition",
                &disposition(&track, track_id, format),
            )
        })
        .and_then(|_| headers.set("X-Format-Id", &tagged.format_id.to_string()))
        .map_err(|_| ApiError::INTERNAL)?;
    Ok(response)
}

/// A track resolved through the owner session and streamed through the tagger.
pub(crate) struct TaggedFile<S> {
    pub track: Track,
    pub format: Format,
    pub format_id: u8,
    pub body: S,
}

/// Resolve the signed file and the track's tags, then start the direct download stream.
async fn tagged(
    env: &Env,
    track_id: u64,
    quality: u8,
    query: &Query,
    request_id: &str,
) -> Result<TaggedFile<impl Stream<Item = worker::Result<Vec<u8>>>>, ApiError> {
    let (track, tags, _) = prepare_tags(env, &track_id.to_string(), query, None).await?;
    let file = track_file::resolve(env, track_id, quality, Some(request_id)).await?;
    let (response, guard) = fetch_file(env, file.url.expose(), None)
        .await
        .map_err(|error| {
            if error.code() == ApiError::UPSTREAM_TIMEOUT.code() {
                file_unavailable()
            } else {
                error
            }
        })?;
    if response.status_code() != 200 {
        return Err(file_unavailable());
    }
    let source = guarded_body(&response, declared_length(&response), guard)?;
    let (format, body) = start(source, tags).await?;
    Ok(TaggedFile {
        track,
        format,
        format_id: file.format_id,
        body,
    })
}

/// Prepare tags independently of the audio so a job can repair them from its R2 copy.
pub(crate) async fn prepare_tags(
    env: &Env,
    id: &str,
    query: &Query,
    mut cache: Option<&mut CoverCache<'_>>,
) -> Result<(Track, Tags, bool), ApiError> {
    let body = upstream_body(env, &Call::entity(Kind::Track, id, query)?).await?;
    let track: Track = serde_json::from_str(&body).map_err(|_| ApiError::UPSTREAM)?;
    // The embedded album has no track list; fetch it only when per-disc totals need it.
    let needs_disc_total = track
        .album
        .as_deref()
        .filter(|album| album.media_count.unwrap_or(1) > 1);
    let album = if let Some(album) = needs_disc_total {
        let call = Call::entity(Kind::Album, &album.id.to_string(), query)?;
        upstream_body(env, &call)
            .await
            .ok()
            .and_then(|body| serde_json::from_str::<Album>(&body).ok())
    } else {
        None
    };
    let mut tags = track_tags(&track, album.as_ref());
    let mut cover_expected = false;
    for raw in cover_urls(&track, album.as_ref()) {
        let Ok(url) = Url::parse(&raw) else { continue };
        if url.scheme() != "https" {
            continue;
        }
        cover_expected = true;
        tags.cover = match &mut cache {
            Some(cache) => cache.picture(&url).await,
            None => fetch_cover(env, &url).await,
        };
        if tags.cover.is_some() {
            break;
        }
    }
    let complete = (needs_disc_total.is_none() || tags.track_total.is_some())
        && (!cover_expected || tags.cover.is_some());
    Ok((track, tags, complete))
}

/// Fetch one cover candidate, keeping only a complete body small enough for a tag.
pub(crate) async fn fetch_cover(env: &Env, url: &Url) -> Option<Picture> {
    let response = upstream::get(env, url, Headers::new()).await.ok()?;
    if response.status_code() != 200
        || declared_length(&response).is_some_and(|length| length > MAX_PICTURE_BYTES as u64)
    {
        return None;
    }
    let mime = response
        .headers()
        .get("Content-Type")
        .ok()
        .flatten()
        .filter(|mime| mime.starts_with("image/"))
        .unwrap_or_else(|| "image/jpeg".into());
    let data = read_capped(whole_body(&response)?, MAX_PICTURE_BYTES).await?;
    Some(Picture { mime, data })
}

async fn fetch_file(
    env: &Env,
    url: &str,
    offset: Option<u64>,
) -> Result<(Response, AbortFile), ApiError> {
    let url = Url::parse(url).map_err(|_| ApiError::UPSTREAM)?;
    let headers = Headers::new();
    headers
        .set("Accept", "*/*")
        .map_err(|_| ApiError::INTERNAL)?;
    if let Some(offset) = offset {
        headers
            .set("Range", &format!("bytes={offset}-"))
            .and_then(|_| headers.set("Accept-Encoding", "identity"))
            .map_err(|_| ApiError::INTERNAL)?;
    }
    let mut init = RequestInit::new();
    init.with_headers(headers);
    let request = Request::new_with_init(url.as_str(), &init).map_err(|_| ApiError::UPSTREAM)?;
    upstream::permit(env).await?;
    let controller = AbortController::default();
    let signals = worker::js_sys::Array::new();
    signals.push(&*controller.signal());
    signals.push(&web_sys::AbortSignal::timeout_with_u32(FILE_TIMEOUT_MS));
    let signal = AbortSignal::from(web_sys::AbortSignal::any(&signals));
    let guard = AbortFile(Some(controller));
    crate::cost::upstream();
    let send = std::pin::pin!(crate::outbound::send(request, &signal));
    let timeout = std::pin::pin!(Delay::from(std::time::Duration::from_millis(
        FILE_HEADERS_TIMEOUT_MS
    )));
    let response = match future::select(send, timeout).await {
        future::Either::Left((Ok(response), _)) => response,
        future::Either::Right(_) => return Err(ApiError::UPSTREAM_TIMEOUT),
        _ => return Err(file_unavailable()),
    };
    upstream::observe(env, &response).await?;
    if let Some(error) = cdn_session_rejection(&response).await {
        return Err(error);
    }
    Ok((response, guard))
}

fn guarded_body(
    response: &Response,
    expected: Option<u64>,
    guard: AbortFile,
) -> Result<impl Stream<Item = worker::Result<Vec<u8>>> + Unpin, ApiError> {
    let body = body_stream(response)?;
    Ok(Box::pin(checked(body, expected).map(move |chunk| {
        // Keep the abort guard alive until the stream ends or the client drops it.
        let _guard = &guard;
        chunk
    })))
}

async fn cdn_session_rejection(response: &Response) -> Option<ApiError> {
    const MAX_ERROR_BYTES: usize = 4096;
    if !matches!(response.status_code(), 401 | 403 | 409)
        || declared_length(response).is_some_and(|length| length > MAX_ERROR_BYTES as u64)
    {
        return None;
    }
    let content_type = response.headers().get("Content-Type").ok().flatten()?;
    let mime = content_type.split(';').next()?.trim();
    if !mime.eq_ignore_ascii_case("application/json") {
        return None;
    }
    let read = std::pin::pin!(read_capped(whole_body(response)?, MAX_ERROR_BYTES));
    let timeout = std::pin::pin!(Delay::from(std::time::Duration::from_secs(2)));
    let future::Either::Left((body, _)) = future::select(read, timeout).await else {
        return None;
    };
    let body = body?;
    let body = serde_json::from_slice(&body).ok()?;
    SessionRejection::from_json(&body)?;
    // The CDN sees a signed URL. Only a token rejection from the signing API
    // should trigger a login. Retry at the queue boundary with a fresh URL.
    Some(SessionRejection::retry_later(response.headers()))
}

pub(crate) struct JobFile {
    pub body: Chunks,
    pub format_id: u8,
    pub version: Option<SourceVersion>,
    /// Size of the whole file, when the host declared it.
    pub size: Option<u64>,
}

/// Open the exact remaining source bytes. Signed URLs stay inside this function
/// and are resolved again on CDN authorization failure.
pub(crate) async fn open_job_file(
    env: &Env,
    track_id: u64,
    quality: u8,
    offset: u64,
    previous: Option<&SourceVersion>,
) -> Result<JobFile, SourceError> {
    let quality = previous.map_or(quality, |source| source.format_id);
    let open = async || {
        let file = cost::timed(
            Phase::FileUrl,
            track_file::resolve(env, track_id, quality, None),
        )
        .await?;
        let (response, guard) = cost::timed(
            Phase::SourceConnect,
            fetch_file(env, file.url.expose(), Some(offset)),
        )
        .await?;
        Ok::<_, ApiError>((file.format_id, response, guard))
    };
    let (mut format_id, mut response, mut guard) =
        open().await.map_err(SourceError::from_upstream)?;
    if matches!(response.status_code(), 401 | 403) {
        drop(response);
        drop(guard);
        (format_id, response, guard) = open().await.map_err(SourceError::from_upstream)?;
    }
    let invalid_range = || SourceError::fatal("invalid_source_range");
    let total = match response.status_code() {
        206 if identity_encoding(&response) => {
            let range = header(&response, "Content-Range").ok_or_else(invalid_range)?;
            let total = range_total(&range, offset).ok_or_else(invalid_range)?;
            if declared_length(&response).is_some_and(|length| length != total - offset) {
                return Err(invalid_range());
            }
            Some(total)
        }
        200 if offset == 0 => declared_length(&response),
        200 | 206 | 412 | 416 => return Err(invalid_range()),
        404 | 410 => return Err(SourceError::fatal("not_found")),
        408 => return Err(SourceError::from_upstream(ApiError::UPSTREAM_TIMEOUT)),
        _ => return Err(SourceError::retryable("file_unavailable")),
    };
    let version = total
        .filter(|_| response.status_code() == 206)
        .zip(strong_etag(&response))
        .map(|(bytes, etag)| SourceVersion {
            bytes,
            etag,
            format_id,
        });
    if previous.is_some() && previous != version.as_ref() {
        return Err(SourceError::fatal("source_changed"));
    }
    let body = guarded_body(&response, total.map(|total| total - offset), guard)
        .map_err(SourceError::from_upstream)?
        .map(|chunk| chunk.map_err(|_| SourceError::retryable("file_fetch_failed")))
        .boxed_local();
    Ok(JobFile {
        body,
        format_id,
        version,
        size: total,
    })
}

fn range_total(header: &str, offset: u64) -> Option<u64> {
    let (range, total) = header.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    let total = total.parse::<u64>().ok()?;
    (start == offset && start <= end && end.checked_add(1) == Some(total)).then_some(total)
}

fn header(response: &Response, name: &str) -> Option<String> {
    response.headers().get(name).ok().flatten()
}

fn strong_etag(response: &Response) -> Option<String> {
    // The CDN also sends bare opaque tags. Compare these verbatim across responses.
    header(response, "ETag")
        .filter(|etag| !etag.is_empty() && etag.len() <= 128 && !etag.starts_with("W/"))
}

struct AbortFile(Option<AbortController>);

impl Drop for AbortFile {
    fn drop(&mut self) {
        if let Some(controller) = self.0.take() {
            controller.abort();
        }
    }
}

/// Passes `source` through, releasing `slot` once it ends or fails.
fn holding<S>(
    source: S,
    slot: crate::jobs::TransferSlot,
) -> impl Stream<Item = worker::Result<Vec<u8>>>
where
    S: Stream<Item = worker::Result<Vec<u8>>>,
{
    stream::unfold(Some((Box::pin(source), slot)), |state| async move {
        let (mut source, slot) = state?;
        match source.next().await {
            Some(Ok(chunk)) => Some((Ok(chunk), Some((source, slot)))),
            Some(Err(error)) => {
                slot.release().await;
                Some((Err(error), None))
            }
            None => {
                slot.release().await;
                None
            }
        }
    })
}

/// The body of `response` as chunks that end in an error, never a clean end, when the
/// upstream read is aborted or falls short of the declared length.
pub(crate) fn whole_body(
    response: &Response,
) -> Option<impl Stream<Item = worker::Result<Vec<u8>>> + Unpin> {
    let expected = declared_length(response);
    let body = body_stream(response).ok()?;
    Some(Box::pin(checked(body, expected)))
}

/// The response body as chunks. Unlike `Response::stream`, an aborted read stays an error
/// instead of looking like the end of the body.
fn body_stream(
    response: &Response,
) -> Result<impl Stream<Item = worker::Result<Vec<u8>>> + Unpin, ApiError> {
    let ResponseBody::Stream(body) = response.body() else {
        return Err(file_unavailable());
    };
    let raw: wasm_streams::readable::sys::ReadableStream = body.clone().unchecked_into();
    let chunks = wasm_streams::ReadableStream::from_raw(raw)
        .into_stream()
        .map(|chunk| match chunk {
            Ok(value) => Ok(Uint8Array::new(&value).to_vec()),
            Err(_) => Err(worker::Error::RustError("file stream failed".into())),
        });
    Ok(Box::pin(chunks))
}

/// Body length the host promised, when the body is not content-encoded.
fn declared_length(response: &Response) -> Option<u64> {
    if !identity_encoding(response) {
        return None;
    }
    header(response, "Content-Length")?.trim().parse().ok()
}

fn identity_encoding(response: &Response) -> bool {
    header(response, "Content-Encoding")
        .is_none_or(|encoding| encoding.eq_ignore_ascii_case("identity"))
}

/// Reads a whole body, giving up (and dropping the stream) once it passes `cap` bytes.
async fn read_capped<S>(mut body: S, cap: usize) -> Option<Vec<u8>>
where
    S: Stream<Item = worker::Result<Vec<u8>>> + Unpin,
{
    let mut data = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.ok()?;
        if chunk.len() > cap - data.len() {
            return None;
        }
        data.extend(chunk);
    }
    (!data.is_empty()).then_some(data)
}

/// Turns an early end of `source` into an error. The runtime reports an aborted upstream
/// read as a clean end of stream, so a short body would otherwise pass as a whole file.
fn checked<S>(source: S, expected: Option<u64>) -> impl Stream<Item = worker::Result<Vec<u8>>>
where
    S: Stream<Item = worker::Result<Vec<u8>>> + Unpin,
{
    stream::unfold(Some((source, 0u64)), move |state| async move {
        let (mut source, received) = state?;
        match source.next().await {
            Some(Ok(chunk))
                if expected.is_none_or(|length| received + chunk.len() as u64 <= length) =>
            {
                let received = received + chunk.len() as u64;
                Some((Ok(chunk), Some((source, received))))
            }
            Some(Ok(_)) => Some((
                Err(worker::Error::RustError(
                    "file stream exceeded its length".into(),
                )),
                None,
            )),
            Some(Err(error)) => Some((Err(error), None)),
            None if expected.is_some_and(|expected| expected != received) => Some((
                Err(worker::Error::RustError("file stream ended early".into())),
                None,
            )),
            None => None,
        }
    })
}

fn file_unavailable() -> ApiError {
    ApiError::FILE_UNAVAILABLE
}

/// Reads until the format is known, so a bad file fails with a status instead of a cut stream.
/// Returns the format and the tagged body (header bytes first, then the rest of `source`).
pub(crate) async fn start<S>(
    mut source: S,
    tags: Tags,
) -> Result<(Format, impl Stream<Item = worker::Result<Vec<u8>>>), ApiError>
where
    S: Stream<Item = worker::Result<Vec<u8>>> + Unpin,
{
    let mut tagger = Tagger::new(tags);
    let mut head = Vec::new();
    let format = loop {
        if let Some(format) = tagger.format() {
            break format;
        }
        match source.next().await {
            Some(Ok(chunk)) => head.extend(tagger.push_owned(chunk).map_err(|_| unsupported())?),
            Some(Err(_)) => return Err(file_unavailable()),
            None => return Err(unsupported()),
        }
    };
    let rest = stream::unfold(Some((source, tagger)), |state| async move {
        let (mut source, mut tagger) = state?;
        loop {
            match source.next().await {
                Some(Ok(chunk)) => match tagger.push_owned(chunk) {
                    Ok(bytes) if bytes.is_empty() => continue,
                    Ok(bytes) => return Some((Ok(bytes), Some((source, tagger)))),
                    Err(error) => return Some((Err(stream_error(error)), None)),
                },
                Some(Err(_)) => {
                    return Some((
                        Err(worker::Error::RustError("file stream failed".into())),
                        None,
                    ))
                }
                None => {
                    return match tagger.finish() {
                        Ok(bytes) => Some((Ok(bytes), None)),
                        Err(error) => Some((Err(stream_error(error)), None)),
                    }
                }
            }
        }
    });
    let head = stream::iter((!head.is_empty()).then_some(Ok(head)));
    Ok((format, head.chain(rest)))
}

fn unsupported() -> ApiError {
    ApiError::UNSUPPORTED_FILE
}

fn stream_error(error: catalog_core::tagger::TagError) -> worker::Error {
    worker::Error::RustError(error.to_string())
}

/// `attachment` with an ASCII fallback name and the full UTF-8 name.
fn disposition(track: &Track, track_id: u64, format: Format) -> String {
    let artist = track
        .album
        .as_ref()
        .and_then(|album| album.credits.artist.as_ref())
        .or(track.credits.performer.as_ref())
        .and_then(|artist| artist.name.as_deref())
        .unwrap_or_default();
    let title = track.title.trim();
    let stem = match (artist.trim(), title) {
        ("", "") => track_id.to_string(),
        ("", title) => title.to_owned(),
        (artist, "") => artist.to_owned(),
        (artist, title) => format!("{artist} - {title}"),
    };
    let stem = safe_file_stem(&stem);
    let name = format!("{}.{}", stem.trim(), format.extension());
    let ascii: String = name
        .chars()
        .map(|character| if character.is_ascii() { character } else { '_' })
        .collect();
    attachment_disposition(&ascii, &name)
}

pub(crate) fn safe_file_stem(stem: &str) -> String {
    stem.chars()
        .map(|character| match character {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            character if character.is_control() => '_',
            character => character,
        })
        .take(200)
        .collect()
}

pub(crate) fn attachment_disposition(ascii: &str, name: &str) -> String {
    let encoded: String = name
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            byte => format!("%{byte:02X}"),
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use futures_util::TryStreamExt;

    use super::*;
    use crate::routes::Route;

    const FILE_URL: &str = "https://files.example/track.flac?etsp=1&hmac=FakeFileSignature";
    const FLAC: &[u8] = include_bytes!("../../../crates/core/src/tagger/testdata/input.flac");

    fn ready<T>(future: impl Future<Output = T>) -> T {
        match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("expected a synchronous fake stream"),
        }
    }

    fn source(chunks: Vec<worker::Result<Vec<u8>>>) -> impl Stream<Item = worker::Result<Vec<u8>>> {
        stream::iter(chunks)
    }

    fn tags() -> Tags {
        Tags {
            isrc: Some("USABC2600001".into()),
            upc: Some("0123456789012".into()),
            ..Tags::default()
        }
    }

    #[test]
    fn streams_the_tagged_file_in_chunks() {
        let chunks = FLAC.chunks(100).map(|chunk| Ok(chunk.to_vec())).collect();
        let Ok((format, body)) = ready(start(source(chunks), tags())) else {
            panic!("expected a stream")
        };
        assert_eq!(format, Format::Flac);
        let parts: Vec<Vec<u8>> = ready(body.try_collect()).unwrap();
        assert!(parts.len() > 2, "body is streamed, not buffered");
        let expected = catalog_core::tagger::tag_bytes(tags(), FLAC).unwrap();
        assert!(parts.concat() == expected);
    }

    #[test]
    fn download_errors_and_logs_exclude_the_file_url() {
        let route = Route::from_path("/v1/tracks/123/download");
        let leak = || worker::Error::RustError(format!("fetch failed for {FILE_URL}"));
        let failures = [
            (source(vec![Err(leak())]), "file_unavailable"),
            (source(vec![Ok(b"<html>".to_vec())]), "unsupported_file"),
            (source(vec![]), "unsupported_file"),
        ];
        for (input, expected) in failures {
            let Err(error) = ready(start(input, tags())) else {
                panic!("expected an error")
            };
            assert_eq!(error.code(), expected);
            let output = format!(
                "{} {}",
                error.body("test-request-id"),
                RequestLog::default().entry(route, error.status(), Some(error.code()))
            );
            assert!(!output.contains(FILE_URL) && !output.contains("FakeFileSignature"));
        }

        // A failure after the headers went out ends the stream without the URL either.
        let mut chunks: Vec<_> = vec![Ok(FLAC[..FLAC.len() - 50].to_vec())];
        chunks.push(Err(leak()));
        let Ok((_, body)) = ready(start(source(chunks), tags())) else {
            panic!("expected a stream")
        };
        let error = ready(body.try_collect::<Vec<Vec<u8>>>()).unwrap_err();
        assert!(!error.to_string().contains("FakeFileSignature"));
        let log = RequestLog::default().entry(route, 200, None);
        assert!(!log.to_string().contains("FakeFileSignature"));
        assert!(!format!(
            "{:?}",
            catalog_core::track_file::Redacted::new(FILE_URL.into())
        )
        .contains("FakeFileSignature"));
    }

    #[test]
    fn names_the_file_safely() {
        let track: Track = serde_json::from_str(
            r#"{"id": 1, "title": "Señal / \"Live\"", "album": {"id": "a", "title": "A", "artist": {"name": "Zoë"}}}"#,
        )
        .unwrap();
        assert_eq!(
            disposition(&track, 1, Format::Flac),
            "attachment; filename=\"Zo_ - Se_al _ _Live_.flac\"; filename*=UTF-8''Zo%C3%AB%20-%20Se%C3%B1al%20_%20_Live_.flac"
        );
        let untitled: Track = serde_json::from_str(r#"{"id": 9, "title": ""}"#).unwrap();
        assert_eq!(
            disposition(&untitled, 9, Format::Mp3),
            "attachment; filename=\"9.mp3\"; filename*=UTF-8''9.mp3"
        );
    }

    #[test]
    fn download_routes_answer_only_the_owner_key() {
        let readers = r#"["reader-key"]"#;
        let policies = catalog_core::jobs::Policies::parse(None).unwrap();
        let authorize = |header, access| {
            crate::authorize(header, "owner-key", readers, &policies, access).map(|_| ())
        };
        let catalog = Route::from_path("/v1/tracks/123");
        assert!(authorize(Some("Bearer reader-key"), catalog.access()).is_ok());
        for path in ["/v1/tracks/123/download", "/v1/tracks/123/file"] {
            let access = Route::from_path(path).access();
            for header in [
                None,
                Some("Bearer reader-key"),
                Some("Bearer other"),
                Some("reader-key"),
            ] {
                let Err(error) = authorize(header, access) else {
                    panic!("{path} accepted {header:?}")
                };
                assert_eq!((error.status(), error.code()), (403, "forbidden"), "{path}");
            }
            assert!(authorize(Some("Bearer owner-key"), access).is_ok());
        }
        assert_eq!(
            Route::from_path("/v1/tracks/123/download").name(),
            "/v1/tracks/:id/download"
        );
    }

    #[test]
    fn a_resumed_range_covers_exactly_the_remaining_bytes() {
        assert_eq!(range_total("bytes 6-14/15", 6), Some(15));
        assert_eq!(range_total("bytes 14-14/15", 14), Some(15));
        for header in [
            "bytes 0-14/15",
            "bytes 5-14/15",
            "bytes 6-13/15",
            "bytes 6-15/15",
            "bytes 6-14/*",
            "bytes 6-5/6",
            "bytes 6-18446744073709551615/15",
            "bytes 6-14/15, 20-30/31",
        ] {
            assert_eq!(range_total(header, 6), None, "{header}");
        }
    }

    #[test]
    fn short_file_bodies_fail_instead_of_ending_cleanly() {
        let whole = || source(vec![Ok(vec![1; 10]), Ok(vec![2; 5])]);
        let parts: Vec<Vec<u8>> =
            ready(checked(Box::pin(whole()), Some(15)).try_collect()).unwrap();
        assert_eq!(parts.concat().len(), 15);
        assert!(ready(checked(Box::pin(whole()), None).try_collect::<Vec<Vec<u8>>>()).is_ok());
        let short = ready(checked(Box::pin(whole()), Some(20)).try_collect::<Vec<Vec<u8>>>());
        assert!(short.is_err());
        let long = ready(checked(Box::pin(whole()), Some(14)).try_collect::<Vec<Vec<u8>>>());
        assert!(long.is_err());

        let chunks = FLAC[..FLAC.len() - 10]
            .chunks(100)
            .map(|chunk| Ok(chunk.to_vec()))
            .collect();
        let source = Box::pin(checked(Box::pin(source(chunks)), Some(FLAC.len() as u64)));
        let Ok((_, body)) = ready(start(source, tags())) else {
            panic!("expected a stream")
        };
        assert!(ready(body.try_collect::<Vec<Vec<u8>>>()).is_err());
    }

    #[test]
    fn covers_over_the_cap_are_dropped_while_reading() {
        let chunks = || {
            source(vec![
                Ok(vec![0; 6]),
                Ok(vec![0; 6]),
                Err(worker::Error::RustError("unread".into())),
            ])
        };
        assert_eq!(ready(read_capped(Box::pin(chunks()), 10)), None);
        let small = source(vec![Ok(vec![1; 4]), Ok(vec![2; 4])]);
        assert_eq!(
            ready(read_capped(Box::pin(small), 10)),
            Some([[1; 4], [2; 4]].concat())
        );
    }
}
