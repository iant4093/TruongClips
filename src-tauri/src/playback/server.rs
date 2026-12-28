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
        src.prioritize();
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
            if scan {
                loop {
                    let elapsed = src
                        .priority
                        .lock()
                        .map_err(|_| io::ErrorKind::Other)?
                        .elapsed();
                    let Some(delay) = Duration::from_millis(650).checked_sub(elapsed) else {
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
            let next = range.start.saturating_add(256 * 1024).min(range.end);
            let buf = tokio::task::spawn_blocking(move || src.read(range.start..next)).await??;
            Ok(Some((Frame::data(Bytes::from(buf)), next..range.end)))
        }
    });
    builder
        .body(StreamBody::new(chunks).boxed_unsync())
        .unwrap()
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
