use super::{parse_range, Source};
use bytes::Bytes;
use futures_util::stream;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Empty, StreamBody};
use hyper::{
    body::Frame, header, server::conn::http1, service::service_fn, Method, Request, Response,
    StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{convert::Infallible, io, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::oneshot, task::JoinSet};

type Body = UnsyncBoxBody<Bytes, io::Error>;

pub(super) async fn serve(
    source: Arc<Source>,
    id: &str,
    duration_ms: i64,
    editor: bool,
) -> io::Result<(String, oneshot::Sender<()>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let host = listener.local_addr()?.to_string();
    let route = format!("/{id}");
    if editor && source.mime == "video/mp4" && source.size > 32 * 1024 * 1024 {
        let _ = source.scan.set((
            listener.local_addr()?.port(),
            uuid::Uuid::new_v4().as_u128(),
        ));
    }
    let url = format!("http://{host}{route}");
    let (stop, mut stopped) = oneshot::channel();
    tokio::spawn(async move {
        let mut active = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stopped => break,
                Some(_) = active.join_next(), if !active.is_empty() => {},
                accepted = listener.accept(), if active.len() < 8 => {
                    let Ok((socket,peer)) = accepted else { break };
                    if !peer.ip().is_loopback() { continue; }
                    let _ = socket.set_nodelay(true);
                    let (source,route,host) = (source.clone(),route.clone(),host.clone());
                    active.spawn(async move {
                        let service = service_fn(move |req| {
                            let response = respond(req, &host, &route, source.clone(), duration_ms);
                            std::future::ready(Ok::<_, Infallible>(response))
                        });
                        let _ = http1::Builder::new()
                            .timer(TokioTimer::new())
                            .max_buf_size(16 * 1024)
                            .max_headers(64)
                            .header_read_timeout(Duration::from_secs(5))
                            .serve_connection(TokioIo::new(socket), service)
                            .await;
                    });
                }
            }
        }
    });
    Ok((url, stop))
}

fn respond<T>(
    req: Request<T>,
    host: &str,
    route: &str,
    src: Arc<Source>,
    duration_ms: i64,
) -> Response<Body> {
    let empty = || {
        Empty::<Bytes>::new()
            .map_err(|never| match never {})
            .boxed_unsync()
    };
    let headers = req.headers();
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let target = req
        .uri()
        .path_and_query()
        .map(|r| r.as_str())
        .unwrap_or_default();
    let player = target == route
        && (origin == "http://tauri.localhost"
            || (cfg!(debug_assertions) && origin == "http://localhost:1420"));
    // A separate, unguessable path is used by the local waveform decoder.
    // Browser requests cannot select or receive this URL.
    let scan = !headers.contains_key(header::ORIGIN)
        && !headers.contains_key("sec-fetch-mode")
        && src
            .scan()
            .is_some_and(|(_, id)| target == format!("/{id:032x}"));
    if req.uri().authority().is_some()
        || headers.get(header::HOST).is_none_or(|h| h != host)
        || !(player || scan)
        || !matches!(*req.method(), Method::GET | Method::HEAD)
    {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(empty())
            .unwrap();
    }
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, src.mime)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ACCEPT_RANGES, "bytes");
    if player {
        builder = builder.header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    let size = src.size;
    let range = if let Some(value) = headers.get(header::RANGE) {
        let Some(r) = value.to_str().ok().and_then(|s| parse_range(s, size)) else {
            return builder
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(empty())
                .unwrap();
        };
        builder = builder.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{size}", r.start, r.end - 1),
        );
        r
    } else {
        0..size
    };
    builder = builder.header(header::CONTENT_LENGTH, range.end - range.start);
    if req.method() == Method::HEAD {
        return builder.body(empty()).unwrap();
    }
    if player {
        if let Ok(mut p) = src.priority.lock() {
            p.request(range.start);
        }
    }
    // Hyper polls one chunk at a time. A canceled seek drops the future, so
    // at most one small blocking read outlives the browser request.
    let pace = ReadAhead::new(size, if scan { 0 } else { duration_ms });
    let start = range.start;
    let requested = std::time::Instant::now();
    let chunks = stream::try_unfold(range, move |range| {
        let src = src.clone();
        async move {
            if range.is_empty() {
                return Ok(None);
            }
            // Delay before issuing a disk read. Waiting on decoded audio
            // would let FFmpeg's own buffers keep the drive busy for seconds.
            let next = range.start.saturating_add(CHUNK).min(range.end);
            if scan {
                loop {
                    let delay = src
                        .priority
                        .lock()
                        .map_err(|_| io::ErrorKind::Other)?
                        .delay(range.start, next);
                    let Some(delay) = delay else {
                        break;
                    };
                    tokio::time::sleep(delay).await;
                }
            }
            if let Some(delay) = pace
                .due(range.start - start)
                .checked_sub(requested.elapsed())
            {
                tokio::time::sleep(delay).await;
            }
            let buf = tokio::task::spawn_blocking(move || {
                let bytes = src.read(range.start..next)?;
                // Count only completed player reads, never the speculative request length.
                if player
                    && src.scan().is_some()
                    && (range.start < HEAD || range.start >= size.saturating_sub(TAIL))
                {
                    if let Ok(mut p) = src.priority.lock() {
                        p.completed(range.start, next);
                    }
                }
                Ok::<_, io::Error>(bytes)
            })
            .await??;
            Ok(Some((Frame::data(Bytes::from(buf)), next..range.end)))
        }
    });
    builder
        .body(StreamBody::new(chunks).boxed_unsync())
        .unwrap()
}

const CHUNK: u64 = 256 * 1024;
const HEAD: u64 = 16 * 1024 * 1024;
const TAIL: u64 = 2 * 1024 * 1024;

/// For the initial MP4 open, the player has usually already read the index
/// at the end and the first seconds of audio. Let FFmpeg read those ranges
/// from the OS file cache. Don't allocate another copy or speculate on holes.
pub(super) struct Priority {
    last_request: std::time::Instant,
    opening: Option<std::time::Instant>,
    prefix: u64,
    tail: std::ops::Range<u64>,
    size: u64,
}

impl Priority {
    pub(super) fn new(size: u64) -> Self {
        let now = std::time::Instant::now();
        Self {
            last_request: now,
            opening: None,
            prefix: 0,
            tail: size..size,
            size,
        }
    }

    fn request(&mut self, start: u64) {
        self.last_request = std::time::Instant::now();
        if start == 0 && self.prefix == 0 {
            self.opening = Some(self.last_request);
        } else if start > self.prefix
            && (start < self.size.saturating_sub(TAIL) || !self.tail.is_empty())
        {
            // Allow the initial request for a trailing MP4 index. A jump
            // to an unrelated range gets the full quiet period.
            self.opening = None;
        }
    }

    fn completed(&mut self, start: u64, end: u64) {
        if start <= self.prefix {
            self.prefix = self.prefix.max(end.min(HEAD));
        }
        if start >= self.size.saturating_sub(TAIL) {
            if start <= self.tail.end && end >= self.tail.start {
                self.tail.start = start.min(self.tail.start);
                self.tail.end = end.max(self.tail.end);
            } else {
                self.tail = start..end;
            }
        }
    }

    fn delay(&self, start: u64, end: u64) -> Option<Duration> {
        if self
            .opening
            .is_some_and(|t| t.elapsed() < Duration::from_millis(1200))
            && (end <= self.prefix || (start >= self.tail.start && end <= self.tail.end))
        {
            return None;
        }
        Duration::from_millis(650).checked_sub(self.last_request.elapsed())
    }
}

// Give every new seek an immediate burst (~one keyframe interval) then
// pace speculative reads. A superseded seek should not read tens of
// megabytes on a fast drive. Never cap the media bitrate or transcode.
#[derive(Copy, Clone)]
struct ReadAhead {
    burst: u64,
    sustained: u64,
}
impl ReadAhead {
    fn new(bytes: u64, duration_ms: i64) -> Self {
        const MIB: u64 = 1024 * 1024;
        let rate = bytes
            .saturating_mul(1000)
            .checked_div(duration_ms.max(0) as u64);
        Self {
            burst: rate.map_or(bytes, |r| r.clamp(8 * MIB, 64 * MIB)),
            sustained: rate
                .unwrap_or(0)
                .saturating_mul(5)
                .saturating_div(2)
                .max(32 * MIB),
        }
    }
    fn due(self, transferred: u64) -> Duration {
        Duration::from_secs_f64(
            transferred.saturating_sub(self.burst) as f64 / self.sustained as f64,
        )
        // Only pace speculative work immediately after a seek. Stale library
        // durations and variable-bitrate peaks must not starve steady playback.
        .min(Duration::from_millis(500))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_contiguous_player_reads_can_skip_the_initial_delay() {
        let size = 4 * HEAD;
        let mut p = Priority::new(size);
        p.request(0);
        assert!(p.delay(0, CHUNK).is_some());
        p.completed(0, CHUNK);
        assert!(p.delay(0, CHUNK).is_none());
        assert!(p.delay(48, CHUNK + 48).is_some());
        p.completed(2 * CHUNK, 3 * CHUNK);
        assert!(p.delay(CHUNK, 2 * CHUNK).is_some());
        p.request(size - 2 * CHUNK);
        p.completed(size - 2 * CHUNK, size - CHUNK);
        assert!(p.delay(size - 100, size).is_some());
        p.completed(size - CHUNK, size);
        assert!(p.delay(size - 2 * CHUNK, size).is_none());
        assert!(p.delay(size - 100, size).is_none());
        assert!(p.delay(size - 2 * CHUNK - 1, size).is_some());
        p.request(2 * HEAD);
        assert!(p.delay(0, CHUNK).is_some());
        assert!(p.delay(size - 100, size).is_some());
    }

    #[test]
    fn speculation_is_short_and_scales_with_the_recording() {
        let slow = ReadAhead::new(100_000_000, 60000);
        let high = ReadAhead::new(2_000_000_000, 60000);
        assert_eq!(slow.due(4_000_000), Duration::ZERO);
        assert!(slow.due(20_000_000) > Duration::ZERO);
        assert_eq!(high.due(20_000_000), Duration::ZERO);
        assert!(slow.due(90_000_000) <= Duration::from_millis(500));
        assert_eq!(
            ReadAhead::new(100_000_000, 0).due(90_000_000),
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn range_reader_serves_browser_and_scan_separately() {
        let path = std::env::temp_dir().join(format!("tc-http-{}.mp4", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"0123456789").unwrap();
        let src = Source::new(std::fs::File::open(&path).unwrap(), "video/mp4").unwrap();
        let scan = uuid::Uuid::new_v4().as_u128();
        src.scan.set((55110, scan)).unwrap();
        let host = "127.0.0.1:55110";
        let target = format!("/{scan:032x}");
        let route = "/player";
        let request = |path: &str, origin: Option<&str>| {
            let mut b = Request::builder()
                .uri(path)
                .header(header::HOST, host)
                .header(header::RANGE, "bytes=3-6");
            if let Some(allowed) = origin {
                b = b.header(header::ORIGIN, allowed);
            }
            respond(b.body(()).unwrap(), host, route, src.clone(), 1000)
        };
        let app = Some("http://tauri.localhost");
        let reply = request(route, app);
        assert_eq!(reply.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(reply.headers()[header::CONTENT_RANGE], "bytes 3-6/10");
        assert_eq!(
            reply
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            b"3456"
        );
        assert_eq!(request(route, None).status(), StatusCode::NOT_FOUND);
        assert_eq!(request(&target, app).status(), StatusCode::NOT_FOUND);
        let scan_reply = request(&target, None);
        assert_eq!(scan_reply.status(), StatusCode::PARTIAL_CONTENT);
        assert!(!scan_reply
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        drop(scan_reply);
        drop(src);
        std::fs::remove_file(path).unwrap();
    }
}
