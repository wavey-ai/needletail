use anyhow::{Context, Result};
use clap::Parser;
use needletail::operations_entrypoint::{
    read_assignment_file, OperationsCollectorAssignment, OperationsEntrypointPolicy,
    OPERATIONS_WELL_KNOWN_PATH,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::{interval, timeout, MissedTickBehavior};

const MAX_REQUEST_HEAD_BYTES: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const ASSIGNMENT_REFRESH_INTERVAL: Duration = Duration::from_millis(100);
const MAX_REQUESTS_PER_CONNECTION: usize = 10_000;
const DEFAULT_MAX_CONNECTIONS: usize = 1024;

#[derive(Debug, Parser)]
#[command(
    name = "needletail-ops-entrypoint",
    about = "Redirect Needletail Operations discovery to the quorum-elected collector"
)]
struct Args {
    #[arg(long, env = "NEEDLETAIL_OPS_LISTEN", default_value = "127.0.0.1:19449")]
    listen: SocketAddr,

    #[arg(long, env = "NEEDLETAIL_OPS_ASSIGNMENT_FILE")]
    assignment_file: PathBuf,

    #[arg(long, env = "NEEDLETAIL_OPS_AUTHORITY")]
    authority: String,

    #[arg(long, env = "NEEDLETAIL_OPS_ENTRYPOINT_HOST")]
    entrypoint_host: String,

    #[arg(
        long = "allowed-endpoint",
        env = "NEEDLETAIL_OPS_ALLOWED_ENDPOINTS",
        value_delimiter = ',',
        required = true
    )]
    allowed_endpoints: Vec<String>,

    #[arg(
        long,
        env = "NEEDLETAIL_OPS_LEASE_SAFETY_MARGIN_MS",
        default_value_t = 5_000
    )]
    lease_safety_margin_ms: u64,

    #[arg(
        long,
        env = "NEEDLETAIL_OPS_MAX_CLOCK_SKEW_MS",
        default_value_t = 1_000
    )]
    max_clock_skew_ms: u64,

    #[arg(
        long,
        env = "NEEDLETAIL_OPS_MAX_LEASE_DURATION_MS",
        default_value_t = 30_000
    )]
    max_lease_duration_ms: u64,

    #[arg(
        long,
        env = "NEEDLETAIL_OPS_MAX_CONNECTIONS",
        default_value_t = DEFAULT_MAX_CONNECTIONS
    )]
    max_connections: usize,
}

#[derive(Clone)]
struct AppState {
    assignment_file: PathBuf,
    policy: OperationsEntrypointPolicy,
    cached_assignment: Option<watch::Receiver<Option<OperationsCollectorAssignment>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestMethod {
    Get,
    Head,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestRoute {
    Discover,
    Ready,
    Live,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestError {
    BadRequest,
    MethodNotAllowed,
    VersionNotSupported,
}

struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.max_connections == 0 {
        anyhow::bail!("--max-connections must be greater than zero");
    }
    if !args.listen.ip().is_loopback() {
        anyhow::bail!(
            "--listen must use loopback; terminate public TLS in the global reverse proxy"
        );
    }
    let policy = OperationsEntrypointPolicy::new(
        args.authority,
        args.entrypoint_host,
        args.allowed_endpoints,
        args.lease_safety_margin_ms,
        args.max_clock_skew_ms,
        args.max_lease_duration_ms,
    )
    .context("invalid Operations entry point policy")?;
    let initial_assignment = read_assignment_file(&args.assignment_file).ok();
    let (assignment_tx, assignment_rx) = watch::channel(initial_assignment);
    let refresh_path = args.assignment_file.clone();
    tokio::spawn(async move {
        let mut ticker = interval(ASSIGNMENT_REFRESH_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let path = refresh_path.clone();
            let loaded = tokio::task::spawn_blocking(move || read_assignment_file(&path).ok())
                .await
                .unwrap_or(None);
            assignment_tx.send_if_modified(|current| {
                if *current != loaded {
                    *current = loaded;
                    true
                } else {
                    false
                }
            });
            if assignment_tx.is_closed() {
                break;
            }
        }
    });
    let state = Arc::new(AppState {
        assignment_file: args.assignment_file,
        policy,
        cached_assignment: Some(assignment_rx),
    });
    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("failed to bind Operations entry point to {}", args.listen))?;
    let active_connections = Arc::new(AtomicUsize::new(0));

    println!(
        "Needletail Operations entry point listening on {}",
        args.listen
    );
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .context("failed to accept Operations entry point connection")?;
        let active = active_connections.fetch_add(1, Ordering::Relaxed) + 1;
        if active > args.max_connections {
            active_connections.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let guard = ConnectionGuard(Arc::clone(&active_connections));
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let _guard = guard;
            let _ = serve_connection(stream, &state).await;
        });
    }
}

async fn serve_connection(stream: TcpStream, state: &AppState) -> Result<()> {
    stream.set_nodelay(true)?;
    serve_io(stream, state).await
}

async fn serve_io<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    state: &AppState,
) -> Result<()> {
    let mut buffer = Vec::with_capacity(1024);
    for served in 0..MAX_REQUESTS_PER_CONNECTION {
        let read_timeout = if served == 0 {
            REQUEST_TIMEOUT
        } else {
            KEEP_ALIVE_IDLE_TIMEOUT
        };
        let request = match read_request_head(&mut stream, &mut buffer, read_timeout).await {
            Ok(Some(request)) => request,
            Ok(None) => return Ok(()),
            Err(error) => {
                let _ = timeout(
                    REQUEST_TIMEOUT,
                    write_response(&mut stream, error_response(error), RequestMethod::Get, false),
                )
                .await;
                return Ok(());
            }
        };
        let (method, route) = match parse_request(&request) {
            Ok(request) => request,
            Err(error) => {
                let _ = timeout(
                    REQUEST_TIMEOUT,
                    write_response(&mut stream, error_response(error), RequestMethod::Get, false),
                )
                .await;
                return Ok(());
            }
        };
        let keep_alive =
            !request_wants_close(&request) && served + 1 < MAX_REQUESTS_PER_CONNECTION;
        let response = route_request(route, state);
        match timeout(
            REQUEST_TIMEOUT,
            write_response(&mut stream, response, method, keep_alive),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => return Ok(()),
        }
        if !keep_alive {
            return Ok(());
        }
    }
    Ok(())
}

async fn read_request_head<S: AsyncRead + Unpin>(
    stream: &mut S,
    buffer: &mut Vec<u8>,
    first_byte_timeout: Duration,
) -> Result<Option<Vec<u8>>, RequestError> {
    if let Some(end) = find_header_end(buffer) {
        let head = buffer[..end].to_vec();
        buffer.drain(..end);
        return Ok(Some(head));
    }
    let mut chunk = [0_u8; 1024];
    let mut waiting_for_first_byte = buffer.is_empty();
    loop {
        let step_timeout = if waiting_for_first_byte {
            first_byte_timeout
        } else {
            REQUEST_TIMEOUT
        };
        let read = match timeout(step_timeout, stream.read(&mut chunk)).await {
            Ok(Ok(read)) => read,
            Ok(Err(_)) => return Err(RequestError::BadRequest),
            Err(_) => return Ok(None),
        };
        if read == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Err(RequestError::BadRequest);
        }
        waiting_for_first_byte = false;
        if buffer.len().saturating_add(read) > MAX_REQUEST_HEAD_BYTES {
            return Err(RequestError::BadRequest);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = find_header_end(buffer) {
            let head = buffer[..end].to_vec();
            buffer.drain(..end);
            return Ok(Some(head));
        }
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn request_wants_close(request: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(request) else {
        return true;
    };
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            if name.eq_ignore_ascii_case("connection")
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("close"))
            {
                return true;
            }
            if name.eq_ignore_ascii_case("transfer-encoding") {
                return true;
            }
            if name.eq_ignore_ascii_case("content-length") && value.trim() != "0" {
                return true;
            }
        }
    }
    false
}

fn parse_request(request: &[u8]) -> Result<(RequestMethod, RequestRoute), RequestError> {
    let request = std::str::from_utf8(request).map_err(|_| RequestError::BadRequest)?;
    let request_line = request
        .split_once("\r\n")
        .map(|(line, _)| line)
        .ok_or(RequestError::BadRequest)?;
    let mut fields = request_line.split(' ');
    let method = fields.next().ok_or(RequestError::BadRequest)?;
    let target = fields.next().ok_or(RequestError::BadRequest)?;
    let version = fields.next().ok_or(RequestError::BadRequest)?;
    if fields.next().is_some() || method.is_empty() || target.is_empty() {
        return Err(RequestError::BadRequest);
    }
    if version != "HTTP/1.1" {
        return Err(RequestError::VersionNotSupported);
    }
    let method = match method {
        "GET" => RequestMethod::Get,
        "HEAD" => RequestMethod::Head,
        _ => return Err(RequestError::MethodNotAllowed),
    };
    let route = match target {
        "/" | OPERATIONS_WELL_KNOWN_PATH => RequestRoute::Discover,
        "/readyz" => RequestRoute::Ready,
        "/healthz" => RequestRoute::Live,
        _ => RequestRoute::Missing,
    };
    Ok((method, route))
}

fn route_request(route: RequestRoute, state: &AppState) -> HttpResponse {
    match route {
        RequestRoute::Live => HttpResponse::text(200, "OK\n"),
        RequestRoute::Ready => match resolve_collector(state) {
            Ok(_) => HttpResponse::text(200, "ready\n"),
            Err(()) => HttpResponse::unavailable(),
        },
        RequestRoute::Discover => match resolve_collector(state) {
            Ok(location) => HttpResponse::redirect(location),
            Err(()) => HttpResponse::unavailable(),
        },
        RequestRoute::Missing => HttpResponse::text(404, "Not found.\n"),
    }
}

fn resolve_collector(state: &AppState) -> Result<String, ()> {
    let now = unix_time_ms();
    if let Some(cache) = &state.cached_assignment {
        let assignment = cache.borrow();
        return assignment
            .as_ref()
            .ok_or(())
            .and_then(|assignment| state.policy.resolve(assignment, now).map_err(|_| ()));
    }
    state
        .policy
        .resolve_file(&state.assignment_file, now)
        .map_err(|_| ())
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

struct HttpResponse {
    status: u16,
    body: &'static str,
    location: Option<String>,
    allow: Option<&'static str>,
}

impl HttpResponse {
    fn text(status: u16, body: &'static str) -> Self {
        Self {
            status,
            body,
            location: None,
            allow: None,
        }
    }

    fn redirect(location: String) -> Self {
        Self {
            status: 307,
            body: "Redirecting to Needletail Operations.\n",
            location: Some(location),
            allow: None,
        }
    }

    fn unavailable() -> Self {
        Self {
            status: 503,
            body: "Needletail Operations is temporarily unavailable.\n",
            location: None,
            allow: None,
        }
    }
}

fn error_response(error: RequestError) -> HttpResponse {
    match error {
        RequestError::BadRequest => HttpResponse::text(400, "Bad request.\n"),
        RequestError::MethodNotAllowed => HttpResponse {
            status: 405,
            body: "Method not allowed.\n",
            location: None,
            allow: Some("GET, HEAD"),
        },
        RequestError::VersionNotSupported => {
            HttpResponse::text(505, "HTTP version not supported.\n")
        }
    }
}

async fn write_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    response: HttpResponse,
    method: RequestMethod,
    keep_alive: bool,
) -> Result<()> {
    let reason = match response.status {
        200 => "OK",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Internal Server Error",
    };
    let connection_header = if keep_alive { "keep-alive" } else { "close" };
    let mut payload = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store, max-age=0\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: {}\r\n",
        response.status,
        reason,
        response.body.len(),
        connection_header
    );
    if let Some(location) = response.location {
        payload.push_str("Location: ");
        payload.push_str(&location);
        payload.push_str("\r\n");
    }
    if let Some(allow) = response.allow {
        payload.push_str("Allow: ");
        payload.push_str(allow);
        payload.push_str("\r\n");
    }
    if response.status == 503 {
        payload.push_str("Retry-After: 2\r\n");
    }
    payload.push_str("\r\n");
    if method == RequestMethod::Get {
        payload.push_str(response.body);
    }
    stream.write_all(payload.as_bytes()).await?;
    if !keep_alive {
        stream.shutdown().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use needletail::operations_assignment_publisher::OperationsAssignmentPublisher;
    use needletail::operations_entrypoint::OperationsCollectorAssignment;
    use std::env;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::process;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIRECTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn only_get_and_head_can_use_discovery() {
        assert_eq!(
            parse_request(b"GET /.well-known/needletail-operations HTTP/1.1\r\n\r\n"),
            Ok((RequestMethod::Get, RequestRoute::Discover))
        );
        assert_eq!(
            parse_request(b"HEAD / HTTP/1.1\r\n\r\n"),
            Ok((RequestMethod::Head, RequestRoute::Discover))
        );
        assert_eq!(
            parse_request(b"POST / HTTP/1.1\r\n\r\n"),
            Err(RequestError::MethodNotAllowed)
        );
    }

    #[test]
    fn query_strings_and_lookalike_paths_do_not_redirect() {
        for request in [
            "GET /?next=https://attacker.example HTTP/1.1\r\n\r\n",
            "GET /.well-known/needletail-operations/ HTTP/1.1\r\n\r\n",
            "GET //attacker.example HTTP/1.1\r\n\r\n",
            "GET https://attacker.example/ HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(
                parse_request(request.as_bytes()),
                Ok((RequestMethod::Get, RequestRoute::Missing))
            );
        }
    }

    #[test]
    fn refuses_ambiguous_request_lines_and_old_http() {
        assert_eq!(
            parse_request(b"GET  / HTTP/1.1\r\n\r\n"),
            Err(RequestError::BadRequest)
        );
        assert_eq!(
            parse_request(b"GET / HTTP/1.0\r\n\r\n"),
            Err(RequestError::VersionNotSupported)
        );
    }

    #[test]
    fn discovery_redirects_only_while_the_published_fence_is_live() {
        let now = unix_time_ms();
        let sequence = TEST_DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let directory =
            env::temp_dir().join(format!("needletail-ops-http-{}-{sequence}", process::id()));
        fs::create_dir(&directory).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let assignment_file = directory.join("operations-collector.json");
        let policy = OperationsEntrypointPolicy::new(
            "needletail-controller".to_owned(),
            "ops.example.test".to_owned(),
            vec!["https://ops-eu.example.test/mesh".to_owned()],
            5_000,
            1_000,
            30_000,
        )
        .unwrap();
        let publisher = OperationsAssignmentPublisher::new(assignment_file.clone(), policy.clone());
        publisher
            .publish_committed(
                &OperationsCollectorAssignment {
                    schema_version: 1,
                    authority: "needletail-controller".to_owned(),
                    term: 8,
                    fencing_generation: 21,
                    leader_node_id: "collector-eu".to_owned(),
                    leader_region: "europe-west4".to_owned(),
                    quorum_healthy: true,
                    voters_online: 3,
                    voters_total: 5,
                    committed_at_unix_ms: now.saturating_sub(1_000),
                    lease_expires_unix_ms: now.saturating_add(10_000),
                    public_endpoint: "https://ops-eu.example.test/mesh".to_owned(),
                },
                now,
            )
            .unwrap();
        let state = AppState {
            assignment_file,
            policy,
            cached_assignment: None,
        };

        let redirect = route_request(RequestRoute::Discover, &state);
        assert_eq!(redirect.status, 307);
        assert_eq!(
            redirect.location.as_deref(),
            Some("https://ops-eu.example.test/mesh")
        );

        publisher.withdraw().unwrap();
        let unavailable = route_request(RequestRoute::Discover, &state);
        assert_eq!(unavailable.status, 503);
        assert!(unavailable.location.is_none());

        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn serves_multiple_requests_over_keep_alive_connection_and_honors_close() {
        let policy = OperationsEntrypointPolicy::new(
            "needletail-controller".to_owned(),
            "ops.example.test".to_owned(),
            vec!["https://ops-eu.example.test/mesh".to_owned()],
            5_000,
            1_000,
            30_000,
        )
        .unwrap();
        let now = unix_time_ms();
        let (_tx, rx) = watch::channel(Some(OperationsCollectorAssignment {
            schema_version: 1,
            authority: "needletail-controller".to_owned(),
            term: 8,
            fencing_generation: 21,
            leader_node_id: "collector-eu".to_owned(),
            leader_region: "europe-west4".to_owned(),
            quorum_healthy: true,
            voters_online: 3,
            voters_total: 5,
            committed_at_unix_ms: now.saturating_sub(1_000),
            lease_expires_unix_ms: now.saturating_add(10_000),
            public_endpoint: "https://ops-eu.example.test/mesh".to_owned(),
        }));
        let state = Arc::new(AppState {
            assignment_file: PathBuf::from("/nonexistent/cached-only.json"),
            policy,
            cached_assignment: Some(rx),
        });
        let (mut client, server_stream) = tokio::io::duplex(4096);
        let server_state = Arc::clone(&state);
        let server = tokio::spawn(async move {
            serve_io(server_stream, &server_state).await.unwrap();
        });

        client
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: ops.example.test\r\n\r\n")
            .await
            .unwrap();
        let mut buf = vec![0_u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        let resp1 = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(resp1.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(resp1.contains("Connection: keep-alive\r\n"));

        client
            .write_all(
                b"GET /.well-known/needletail-operations HTTP/1.1\r\nHost: ops.example.test\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp2 = Vec::new();
        client.read_to_end(&mut resp2).await.unwrap();
        let resp2 = std::str::from_utf8(&resp2).unwrap();
        assert!(resp2.starts_with("HTTP/1.1 307 Temporary Redirect\r\n"));
        assert!(resp2.contains("Connection: close\r\n"));
        assert!(resp2.contains("Location: https://ops-eu.example.test/mesh\r\n"));

        server.await.unwrap();
    }
}
