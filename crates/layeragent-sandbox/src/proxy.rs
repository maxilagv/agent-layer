//! Host-side HTTP(S) proxy that is the only way out of a sandbox with `policy.network`.
//!
//! The workload sits in a network namespace with loopback only. A helper inside bridges
//! loopback TCP to this proxy's UNIX socket. Every destination is checked against the
//! domain allow list, resolved here, and refused if any resolved address is not public,
//! so allow-listed names cannot be rebound to internal services.
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const HEADER_LIMIT: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LOG_LIMIT: usize = 256;

/// Consulted for destinations outside the allow list (for example to ask the user).
#[async_trait]
pub trait NetworkDecider: Send + Sync {
    async fn decide(&self, host: &str, port: u16) -> bool;
}

#[derive(Clone, Debug, PartialEq)]
pub struct NetworkDecision {
    pub host: String,
    pub port: u16,
    pub allowed: bool,
    pub reason: String,
}

pub struct NetworkProxy {
    dir: Option<PathBuf>,
    socket: Option<PathBuf>,
    port: Option<u16>,
    task: tokio::task::JoinHandle<()>,
    log: Arc<Mutex<Vec<NetworkDecision>>>,
}

struct Shared {
    allow: Vec<String>,
    decider: Option<Arc<dyn NetworkDecider>>,
    allow_private: bool,
    log: Arc<Mutex<Vec<NetworkDecision>>>,
}

pub fn host_matches(host: &str, pattern: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
    if pattern == "*" {
        return true;
    }
    match pattern.strip_prefix("*.") {
        Some(suffix) => host.len() > suffix.len() + 1 && host.ends_with(&format!(".{suffix}")),
        None => host == pattern,
    }
}

fn v4_public(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (64..128).contains(&o[1]))
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || o[0] >= 240)
}

fn v6_public(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return v4_public(v4);
    }
    let s = ip.segments();
    // 64:ff9b::/96 (NAT64) embeds an IPv4 address.
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0; 4] {
        let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        return v4_public(v4);
    }
    // Accept ordinary globally allocated unicast only. Reject transition,
    // translation and documentation ranges that can encode local IPv4 targets.
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && (s[1] <= 0x01ff || s[1] == 0x0db8))
        && s[0] != 0x2002
        && !(s[0] == 0x3fff && s[1] < 0x1000)
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_public(v4),
        IpAddr::V6(v6) => v6_public(v6),
    }
}

impl NetworkProxy {
    #[cfg(unix)]
    pub async fn start(
        allow: Vec<String>,
        decider: Option<Arc<dyn NetworkDecider>>,
    ) -> Result<Self> {
        Self::start_with(allow, decider, false).await
    }

    /// Loopback TCP flavour for hosts without network namespaces (macOS Seatbelt allows
    /// the workload to reach exactly this port and nothing else).
    pub async fn start_tcp(
        allow: Vec<String>,
        decider: Option<Arc<dyn NetworkDecider>>,
    ) -> Result<Self> {
        Self::start_tcp_with(allow, decider, false).await
    }

    #[doc(hidden)]
    pub async fn start_tcp_with(
        allow: Vec<String>,
        decider: Option<Arc<dyn NetworkDecider>>,
        allow_private: bool,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let (shared, log) = Shared::new(allow, decider, allow_private);
        let listener = Arc::new(listener);
        let task = tokio::spawn(accept_loop(shared, move || {
            let listener = listener.clone();
            async move { listener.accept().await.map(|(s, _)| s) }
        }));
        Ok(Self {
            dir: None,
            socket: None,
            port: Some(port),
            task,
            log,
        })
    }

    #[cfg(unix)]
    #[doc(hidden)]
    pub async fn start_with(
        allow: Vec<String>,
        decider: Option<Arc<dyn NetworkDecider>>,
        allow_private: bool,
    ) -> Result<Self> {
        let dir = socket_dir(&std::env::temp_dir());
        std::fs::create_dir(&dir)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let socket = dir.join("proxy.sock");
        let listener = tokio::net::UnixListener::bind(&socket).context("binding proxy socket")?;
        let (shared, log) = Shared::new(allow, decider, allow_private);
        let listener = Arc::new(listener);
        let task = tokio::spawn(accept_loop(shared, move || {
            let listener = listener.clone();
            async move { listener.accept().await.map(|(s, _)| s) }
        }));
        Ok(Self {
            dir: Some(dir),
            socket: Some(socket),
            port: None,
            task,
            log,
        })
    }

    /// UNIX socket path (namespace-based sandboxes bind this into the workload).
    pub fn socket(&self) -> &Path {
        self.socket.as_deref().unwrap_or_else(|| Path::new(""))
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// Decisions made so far (bounded), for auditing and events.
    pub fn decisions(&self) -> Vec<NetworkDecision> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

/// UNIX socket paths are limited to ~104 bytes on macOS and 108 on Linux.
#[cfg(unix)]
const SOCKET_PATH_LIMIT: usize = 100;

/// A private directory for the proxy socket whose full socket path fits the
/// platform limit. A long temporary directory (macOS `TMPDIR`) falls back to
/// `/tmp`; the directory name carries 64 random bits and is created exclusively.
#[cfg(unix)]
fn socket_dir(base: &Path) -> PathBuf {
    let id = layeragent_protocol::new_id().replace('-', "");
    let name = format!("layeragent-net-{}", &id[..16]);
    let fits = |dir: &Path| dir.join("proxy.sock").as_os_str().len() <= SOCKET_PATH_LIMIT;
    let preferred = base.join(&name);
    if fits(&preferred) {
        preferred
    } else {
        Path::new("/tmp").join(name)
    }
}

impl Drop for NetworkProxy {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Shared {
    fn new(
        allow: Vec<String>,
        decider: Option<Arc<dyn NetworkDecider>>,
        allow_private: bool,
    ) -> (Arc<Self>, Arc<Mutex<Vec<NetworkDecision>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::new(Self {
            allow,
            decider,
            allow_private,
            log: log.clone(),
        });
        (shared, log)
    }
}

async fn accept_loop<S, F, Fut>(shared: Arc<Shared>, mut accept: F)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<S>>,
{
    // JoinSet owns every tunnel: dropping the proxy aborts established connections,
    // rather than merely stopping acceptance while detached tasks keep transmitting.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        if connections.len() >= MAX_CONNECTIONS {
            let _ = connections.join_next().await;
            continue;
        }
        tokio::select! {
            incoming = accept() => {
                let Ok(stream) = incoming else { break; };
                let shared = shared.clone();
                connections.spawn(async move {
                    if let Err(e) = tokio::time::timeout(Duration::from_secs(300), serve(stream, &shared)).await {
                        tracing::debug!(error = %e, "proxy connection expired");
                    }
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn authorize(shared: &Shared, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let record = |allowed: bool, reason: &str| {
        if let Ok(mut log) = shared.log.lock() {
            if log.len() >= LOG_LIMIT {
                log.remove(0);
            }
            log.push(NetworkDecision {
                host: host.into(),
                port,
                allowed,
                reason: reason.into(),
            });
        }
    };
    let listed = shared.allow.iter().any(|p| host_matches(host, p));
    let permitted = listed
        || match &shared.decider {
            Some(decider) => decider.decide(host, port).await,
            None => false,
        };
    if !permitted {
        record(false, "destination not allowed");
        bail!("destination {host} is not allowed");
    }
    // Literal addresses and resolved names are both held to the public-address rule.
    let candidates: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::net::lookup_host((host, port)).await?.collect(),
    };
    let blocked = |a: &SocketAddr| {
        !shared.allow_private && (!is_public(a.ip()) || connected_address(a.ip()).unwrap_or(true))
    };
    if candidates.is_empty() || candidates.iter().any(blocked) {
        record(false, "resolves to a non-public address");
        bail!("{host} resolves to a non-public address");
    }
    record(true, if listed { "allow list" } else { "approved" });
    Ok(candidates)
}

/// Tries each vetted address in turn, so an unroutable IPv6 record does not hide a working IPv4 one.
async fn connect_any(addresses: &[SocketAddr]) -> Result<TcpStream> {
    let mut last = None;
    for address in addresses {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last = Some(anyhow::Error::from(e)),
            Err(_) => last = Some(anyhow::anyhow!("connect timeout")),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no addresses to connect to")))
}

/// Request targets and authorities are forwarded verbatim, so they must be a
/// single token: no whitespace, control bytes (CR, LF, TAB, NUL) or DEL, and
/// nothing outside printable ASCII.
fn valid_target(target: &str) -> bool {
    !target.is_empty() && target.bytes().all(|b| b > 0x20 && b < 0x7f)
}

fn parse_port(text: &str) -> Result<u16> {
    // `u16::from_str` accepts a leading '+'; ports are plain decimal digits.
    ensure!(
        !text.is_empty() && text.len() <= 5 && text.bytes().all(|b| b.is_ascii_digit()),
        "invalid port"
    );
    let port: u16 = text.parse()?;
    ensure!(port > 0, "invalid port");
    Ok(port)
}

fn split_authority(authority: &str, default_port: u16) -> Result<(String, u16)> {
    ensure!(valid_target(authority), "invalid proxy authority");
    // [v6]:port, host:port or host
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').context("bad IPv6 authority")?;
        ensure!(
            tail.is_empty() || tail.starts_with(':'),
            "bad IPv6 authority suffix"
        );
        ensure!(host.parse::<Ipv6Addr>().is_ok(), "invalid IPv6 address");
        let port = tail
            .strip_prefix(':')
            .map_or(Ok(default_port), parse_port)?;
        ensure!(port > 0, "invalid port");
        return Ok((host.into(), port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (host, parse_port(port)?),
        _ => (authority, default_port),
    };
    ensure!(
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'),
        "invalid proxy host"
    );
    ensure!(port > 0, "invalid port");
    Ok((host.into(), port))
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(mut client: S, shared: &Shared) -> Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let end = loop {
        let n = tokio::time::timeout(CONNECT_TIMEOUT, client.read(&mut chunk))
            .await
            .context("proxy header timed out")??;
        ensure!(n > 0, "client closed before sending a request");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            ensure!(pos + 4 <= HEADER_LIMIT, "request header too large");
            break pos + 4;
        }
        ensure!(buf.len() <= HEADER_LIMIT, "request header too large");
    };
    let head = std::str::from_utf8(&buf[..end]).context("non-UTF-8 request header")?;
    let (line, headers) = head.split_once("\r\n").context("malformed request")?;
    let mut parts = line.split(' ');
    let (method, target, version) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
    );
    ensure!(
        matches!(version, "HTTP/1.0" | "HTTP/1.1") && parts.next().is_none(),
        "unsupported protocol"
    );
    ensure!(
        !method.is_empty() && method.bytes().all(|b| b.is_ascii_uppercase()),
        "invalid method"
    );
    // The target is copied into the upstream request line: a CR/LF/TAB/NUL would
    // let the workload smuggle extra request lines or headers past this proxy.
    ensure!(valid_target(target), "invalid request target");
    let mut parsed_headers = Vec::new();
    for line in headers.split("\r\n").filter(|h| !h.is_empty()) {
        let (name, value) = line.split_once(':').context("malformed proxy header")?;
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)),
            "invalid proxy header name"
        );
        ensure!(
            !value.bytes().any(|b| b < 32 && b != b'\t' || b == 127),
            "invalid proxy header value"
        );
        parsed_headers.push((name.to_ascii_lowercase(), value.trim()));
    }
    let length: Vec<_> = parsed_headers
        .iter()
        .filter(|(n, _)| n == "content-length")
        .collect();
    ensure!(length.len() <= 1, "duplicate content length");
    if let Some((_, value)) = length.first() {
        ensure!(value.parse::<u64>().is_ok(), "invalid content length");
    }
    ensure!(
        length.is_empty() || !parsed_headers.iter().any(|(n, _)| n == "transfer-encoding"),
        "ambiguous request framing"
    );
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_authority(target, 443)?;
        ensure!(
            shared.allow_private || port == 443,
            "CONNECT permits TLS port 443 only"
        );
        for (_, value) in parsed_headers.iter().filter(|(name, _)| name == "host") {
            ensure!(*value == target, "CONNECT Host differs from authority");
        }
        let addresses = authorize(shared, &host, port).await?;
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        // Private loopback fixture transport is explicit host-test authority.
        let initial = if shared.allow_private {
            buf[end..].to_vec()
        } else {
            let checked = tokio::time::timeout(
                CONNECT_TIMEOUT,
                checked_client_hello(&mut client, buf[end..].to_vec(), &host),
            )
            .await
            .context("TLS hello timeout")
            .and_then(|r| r);
            if let Err(error) = &checked
                && let Ok(mut log) = shared.log.lock()
            {
                if log.len() >= LOG_LIMIT {
                    log.remove(0);
                }
                log.push(NetworkDecision {
                    host: host.clone(),
                    port,
                    allowed: false,
                    reason: error.to_string(),
                });
            }
            checked?
        };
        let mut upstream = connect_any(&addresses).await?;
        upstream.write_all(&initial).await?;
        tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
        return Ok(());
    }
    // Plain HTTP in absolute form: METHOD http://host[:port]/path HTTP/1.1
    let url = target
        .strip_prefix("http://")
        .context("only absolute-form http:// or CONNECT requests are accepted")?;
    let (authority, path) = url
        .split_once('/')
        .map_or((url, "/".to_string()), |(a, p)| (a, format!("/{p}")));
    ensure!(!authority.contains('@'), "credentials in URLs are refused");
    let (host, port) = split_authority(authority, 80)?;
    // Plain HTTP is a request/response relay to web servers, never a generic
    // TCP tunnel: other ports (SMTP, databases, SSH...) must not be reachable.
    ensure!(
        shared.allow_private || port == 80,
        "plain HTTP permits port 80 only; use https:// for other services"
    );
    // Exactly one framed request per connection. Without chunked parsing, a
    // Transfer-Encoding body (or bytes after the declared body) could carry a
    // second request or arbitrary protocol data to the upstream.
    ensure!(
        !parsed_headers.iter().any(|(n, _)| n == "transfer-encoding"),
        "chunked request bodies are not supported over plain HTTP; use https://"
    );
    let body_length = match length.first() {
        Some((_, value)) => value.parse::<u64>()?,
        None => 0,
    };
    let buffered = &buf[end..];
    ensure!(
        buffered.len() as u64 <= body_length,
        "pipelined requests are not supported by the proxy"
    );
    let remaining = body_length - buffered.len() as u64;
    let addresses = authorize(shared, &host, port).await?;
    let mut upstream = connect_any(&addresses).await?;
    let mut request = format!("{method} {path} {version}\r\n");
    // Never let a user-supplied Host select a different virtual destination.
    request.push_str(&format!("Host: {authority}\r\n"));
    let hop_headers = parsed_headers
        .iter()
        .filter(|(n, _)| n == "connection")
        .flat_map(|(_, value)| value.split(',').map(|v| v.trim().to_ascii_lowercase()))
        .collect::<Vec<_>>();
    for (name, value) in parsed_headers {
        if ![
            "host",
            "proxy-connection",
            "proxy-authorization",
            "connection",
        ]
        .contains(&name.as_str())
            && !hop_headers.contains(&name)
        {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    request.push_str("Connection: close\r\n\r\n");
    upstream.write_all(request.as_bytes()).await?;
    upstream.write_all(buffered).await?;
    relay_one_exchange(client, upstream, remaining).await
}

/// Forwards exactly `body` more request bytes to the upstream and the response
/// back until the upstream closes. Client bytes beyond the declared body are
/// never relayed. Both directions run together so `Expect: 100-continue`
/// interim responses reach the client before it sends the body.
async fn relay_one_exchange<S: AsyncRead + AsyncWrite>(
    client: S,
    upstream: TcpStream,
    body: u64,
) -> Result<()> {
    let (client_read, mut client_write) = tokio::io::split(client);
    let (upstream_read, mut upstream_write) = upstream.into_split();
    let mut body_reader = client_read.take(body);
    let mut upstream_read = upstream_read;
    {
        let request = tokio::io::copy(&mut body_reader, &mut upstream_write);
        let response = tokio::io::copy(&mut upstream_read, &mut client_write);
        tokio::pin!(request, response);
        let mut request_done = body == 0;
        loop {
            tokio::select! {
                sent = &mut request, if !request_done => {
                    sent?;
                    request_done = true;
                }
                received = &mut response => {
                    received?;
                    break;
                }
            }
        }
    }
    client_write.shutdown().await.ok();
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, UnixStream};

    fn hello_name(name: &str, encrypted: bool) -> Vec<u8> {
        let mut body = vec![3, 3];
        body.extend([0; 32]);
        body.extend([0, 0, 2, 0x13, 1, 1, 0]);
        let mut names = vec![0];
        names.extend((name.len() as u16).to_be_bytes());
        names.extend(name.as_bytes());
        let mut extension = Vec::new();
        extension.extend((names.len() as u16).to_be_bytes());
        extension.extend(names);
        let mut extensions = vec![0, 0];
        extensions.extend((extension.len() as u16).to_be_bytes());
        extensions.extend(extension);
        if encrypted {
            extensions.extend([0xfe, 0x0d, 0, 0]);
        }
        body.extend((extensions.len() as u16).to_be_bytes());
        body.extend(extensions);
        body
    }
    #[test]
    fn tls_authority_requires_matching_cleartext_sni() {
        let hello = hello_name("approved.example", false);
        assert!(tls_name(&hello, "approved.example").is_ok());
        assert!(tls_name(&hello, "other.example").is_err());
        assert!(tls_name(&hello_name("approved.example", true), "approved.example").is_err());
        for length in 0..hello.len() {
            assert!(tls_name(&hello[..length], "approved.example").is_err());
        }
    }

    #[test]
    fn domain_patterns() {
        assert!(host_matches("Example.COM.", "example.com"));
        assert!(host_matches("api.example.com", "*.example.com"));
        assert!(!host_matches("example.com", "*.example.com"));
        assert!(!host_matches("evilexample.com", "*.example.com"));
        assert!(host_matches("anything.test", "*"));
    }

    #[test]
    fn non_public_ranges_are_rejected() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:10.0.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2001::1",
            "3fff::1",
            "100::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    async fn through_proxy(proxy: &NetworkProxy, request: &str) -> String {
        let mut stream = UnixStream::connect(proxy.socket()).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn socket_paths_fit_the_platform_limit_even_under_a_long_temporary_directory() {
        let long = Path::new("/var/folders/s6/5hzmn6lx4dz5nxs7k_0slzph0000gn/T/nested/deeper/x");
        let dir = socket_dir(long);
        assert!(dir.join("proxy.sock").as_os_str().len() <= SOCKET_PATH_LIMIT);
        assert!(dir.starts_with("/tmp"), "{dir:?}");
        let short = socket_dir(Path::new("/tmp"));
        assert!(short.to_string_lossy().starts_with("/tmp/layeragent-net-"));
        assert_ne!(socket_dir(Path::new("/tmp")), short, "names are random");
    }

    #[tokio::test]
    async fn unlisted_and_private_destinations_are_refused_without_connecting() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _upstream = upstream;
        let port = 443;
        let proxy = NetworkProxy::start(vec!["127.0.0.1".into(), "example.com".into()], None)
            .await
            .unwrap();
        // Listed, but loopback is never public.
        let r = through_proxy(
            &proxy,
            &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n"),
        )
        .await;
        assert!(!r.contains("200"));
        // Not listed at all.
        let r = through_proxy(&proxy, "CONNECT other.test:443 HTTP/1.1\r\n\r\n").await;
        assert!(!r.contains("200"));
        let decisions = proxy.decisions();
        assert_eq!(decisions.len(), 2);
        assert!(decisions.iter().all(|d| !d.allowed));
    }

    #[tokio::test]
    async fn allowed_connect_and_plain_http_are_tunnelled() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = upstream.accept().await {
                tokio::spawn(async move {
                    let mut b = [0u8; 512];
                    let n = s.read(&mut b).await.unwrap_or(0);
                    let echoed = String::from_utf8_lossy(&b[..n]).into_owned();
                    let _ = s.write_all(format!("echo:{echoed}").as_bytes()).await;
                });
            }
        });
        let proxy = NetworkProxy::start_with(vec!["127.0.0.1".into()], None, true)
            .await
            .unwrap();
        let r = through_proxy(
            &proxy,
            &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\nping"),
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("echo:ping"), "{r}");
        let r = through_proxy(
            &proxy,
            &format!("GET http://127.0.0.1:{port}/x HTTP/1.1\r\nHost: a\r\nProxy-Authorization: secret\r\n\r\n"),
        )
        .await;
        assert!(r.contains("echo:GET /x HTTP/1.1"), "{r}");
        assert!(!r.contains("secret"));
        assert!(proxy.decisions().iter().all(|d| d.allowed));
    }

    #[tokio::test]
    async fn tcp_flavour_serves_the_same_policy_on_a_loopback_port() {
        let proxy = NetworkProxy::start_tcp(vec!["example.com".into()], None)
            .await
            .unwrap();
        let port = proxy.port().expect("tcp proxy has a port");
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream
            .write_all(b"CONNECT blocked.test:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut out)).await;
        assert!(!String::from_utf8_lossy(&out).contains("200"));
        assert_eq!(proxy.decisions().len(), 1);
        assert!(!proxy.decisions()[0].allowed);
    }

    #[tokio::test]
    async fn dropping_proxy_closes_established_tunnels() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let proxy = NetworkProxy::start_with(vec!["127.0.0.1".into()], None, true)
            .await
            .unwrap();
        let mut client = UnixStream::connect(proxy.socket()).await.unwrap();
        client
            .write_all(format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let (_upstream, _) = upstream.accept().await.unwrap();
        let mut response = [0; 39];
        client.read_exact(&mut response).await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200"));
        drop(proxy);
        let mut byte = [0];
        let n = tokio::time::timeout(Duration::from_secs(1), client.read(&mut byte))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0, "an established tunnel survived proxy revocation");
    }

    #[tokio::test]
    async fn ambiguous_headers_and_malformed_authorities_never_reach_upstream() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let proxy = NetworkProxy::start_with(vec!["127.0.0.1".into()], None, true)
            .await
            .unwrap();
        for headers in [
            "Content-Length: 1\r\nContent-Length: 2\r\n",
            "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n",
            " Proxy-Authorization: secret\r\n",
            "Bad Header: x\r\n",
        ] {
            let reply = through_proxy(
                &proxy,
                &format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\n{headers}\r\n"),
            )
            .await;
            assert!(!reply.contains("200"));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), upstream.accept())
                .await
                .is_err()
        );
        assert!(split_authority("[::1]evil", 443).is_err());
        assert!(split_authority("user@example.com", 443).is_err());
        assert!(split_authority("example.com:0", 443).is_err());
    }

    #[tokio::test]
    async fn plain_http_is_limited_to_port_80_before_any_lookup() {
        let proxy = NetworkProxy::start(vec!["*".into()], None).await.unwrap();
        for target in [
            "http://example.com:25/",
            "http://example.com:443/",
            "http://example.com:5432/x",
            "http://[2606:4700:4700::1111]:22/",
        ] {
            let reply = through_proxy(&proxy, &format!("GET {target} HTTP/1.1\r\n\r\n")).await;
            assert!(reply.is_empty(), "{target}: {reply}");
        }
        // Refused before authorization: nothing was resolved or approved.
        assert!(proxy.decisions().is_empty());
    }

    #[tokio::test]
    async fn control_bytes_in_targets_and_authorities_never_reach_upstream() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let proxy = NetworkProxy::start_with(vec!["127.0.0.1".into()], None, true)
            .await
            .unwrap();
        for target in [
            format!("http://127.0.0.1:{port}/a\tb"),
            format!("http://127.0.0.1:{port}/a\0b"),
            format!("http://127.0.0.1:{port}/a\x7fb"),
            format!("http://127.0.0.1:{port}/a\nInjected: yes"),
            format!("http://127.0.0.1:{port}/a\rInjected: yes"),
            format!("http://127.0.0.1:{port}/\u{e9}"),
            format!("http://127.0.0.1:+{port}/"),
        ] {
            let reply = through_proxy(&proxy, &format!("GET {target} HTTP/1.1\r\n\r\n")).await;
            assert!(reply.is_empty(), "{target:?}: {reply}");
        }
        for request in [
            format!("CONNECT 127.0.0.1:{port}\t HTTP/1.1\r\n\r\n"),
            format!("CONNECT 127.0.0.1:+{port} HTTP/1.1\r\n\r\n"),
            format!("GET  http://127.0.0.1:{port}/ HTTP/1.1\r\n\r\n"),
            format!("GET http://127.0.0.1:{port}/ HTTP/1.1 \r\n\r\n"),
        ] {
            let reply = through_proxy(&proxy, &request).await;
            assert!(!reply.contains("200"), "{request:?}: {reply}");
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), upstream.accept())
                .await
                .is_err()
        );
        assert!(!valid_target("a b") && !valid_target("") && valid_target("/x?y=1"));
    }

    #[tokio::test]
    async fn plain_http_relays_one_framed_request_and_nothing_after_it() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = upstream.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut b = [0u8; 512];
            // Collect everything the proxy forwards for a while, then answer.
            while let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(400), s.read(&mut b)).await
            {
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&b[..n]);
            }
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\ndone").await;
            let _ = seen_tx.send(seen);
        });
        let proxy = NetworkProxy::start_with(vec!["127.0.0.1".into()], None, true)
            .await
            .unwrap();
        let mut client = UnixStream::connect(proxy.socket()).await.unwrap();
        client
            .write_all(
                format!("POST http://127.0.0.1:{port}/u HTTP/1.1\r\nContent-Length: 4\r\n\r\npi")
                    .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.write_all(b"ng").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Raw bytes after the declared body must never become a tunnel.
        let _ = client
            .write_all(b"GET /smuggled HTTP/1.1\r\nHost: x\r\n\r\n")
            .await;
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut out)).await;
        assert!(String::from_utf8_lossy(&out).ends_with("done"));
        let seen = String::from_utf8(seen_rx.await.unwrap()).unwrap();
        assert!(seen.starts_with("POST /u HTTP/1.1\r\n"), "{seen}");
        assert!(seen.ends_with("\r\n\r\nping"), "{seen}");
        assert!(!seen.contains("smuggled"), "{seen}");
    }

    #[tokio::test]
    async fn pipelined_and_chunked_plain_requests_are_refused() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let proxy = NetworkProxy::start_with(vec!["127.0.0.1".into()], None, true)
            .await
            .unwrap();
        for request in [
            format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\n\r\nGET /second HTTP/1.1\r\n\r\n"),
            format!(
                "POST http://127.0.0.1:{port}/ HTTP/1.1\r\nContent-Length: 1\r\n\r\nxGET / HTTP/1.1\r\n\r\n"
            ),
            format!(
                "POST http://127.0.0.1:{port}/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
            ),
        ] {
            let reply = through_proxy(&proxy, &request).await;
            assert!(reply.is_empty(), "{request:?}: {reply}");
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), upstream.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn decider_can_approve_unlisted_hosts_and_socket_is_removed_on_drop() {
        struct Yes;
        #[async_trait]
        impl NetworkDecider for Yes {
            async fn decide(&self, host: &str, _: u16) -> bool {
                host == "127.0.0.1"
            }
        }
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = upstream.accept().await {
                let _ = s.write_all(b"hi").await;
            }
        });
        let proxy = NetworkProxy::start_with(vec![], Some(Arc::new(Yes)), true)
            .await
            .unwrap();
        let r = through_proxy(
            &proxy,
            &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n"),
        )
        .await;
        assert!(r.contains("200") && r.ends_with("hi"), "{r}");
        let dir = proxy.dir.clone().unwrap();
        drop(proxy);
        assert!(!dir.exists());
    }
}

#[cfg(unix)]
fn connected_address(ip: IpAddr) -> Result<bool> {
    let mut head = std::ptr::null_mut();
    // SAFETY: getifaddrs initializes a linked list owned until freeifaddrs.
    ensure!(
        unsafe { libc::getifaddrs(&mut head) } == 0,
        "cannot inspect host networks"
    );
    struct Interfaces(*mut libc::ifaddrs);
    impl Drop for Interfaces {
        fn drop(&mut self) {
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let _guard = Interfaces(head);
    let mut cursor = head;
    while !cursor.is_null() {
        let entry = unsafe { &*cursor };
        if !entry.ifa_addr.is_null() && !entry.ifa_netmask.is_null() {
            match (ip, unsafe { (*entry.ifa_addr).sa_family } as i32) {
                (IpAddr::V4(ip), libc::AF_INET) => {
                    let address = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
                    let mask = unsafe { &*(entry.ifa_netmask as *const libc::sockaddr_in) };
                    let a = u32::from_be(address.sin_addr.s_addr);
                    let m = u32::from_be(mask.sin_addr.s_addr);
                    if u32::from(ip) & m == a & m {
                        return Ok(true);
                    }
                }
                (IpAddr::V6(ip), libc::AF_INET6) => {
                    let address = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in6) };
                    let mask = unsafe { &*(entry.ifa_netmask as *const libc::sockaddr_in6) };
                    let a = u128::from_be_bytes(address.sin6_addr.s6_addr);
                    let m = u128::from_be_bytes(mask.sin6_addr.s6_addr);
                    if u128::from(ip) & m == a & m {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
        cursor = entry.ifa_next;
    }
    Ok(false)
}
#[cfg(not(unix))]
fn connected_address(_ip: IpAddr) -> Result<bool> {
    bail!("host network inventory unavailable")
}

fn tls_name(body: &[u8], host: &str) -> Result<()> {
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        ensure!(n <= bytes.len(), "truncated TLS hello");
        let (a, b) = bytes.split_at(n);
        *bytes = b;
        Ok(a)
    }
    fn word(bytes: &mut &[u8]) -> Result<usize> {
        let n = take(bytes, 2)?;
        Ok(u16::from_be_bytes([n[0], n[1]]) as usize)
    }
    let mut body = body;
    take(&mut body, 34)?;
    let n = take(&mut body, 1)?[0] as usize;
    take(&mut body, n)?;
    let n = word(&mut body)?;
    take(&mut body, n)?;
    let n = take(&mut body, 1)?[0] as usize;
    take(&mut body, n)?;
    let n = word(&mut body)?;
    let mut extensions = take(&mut body, n)?;
    ensure!(body.is_empty(), "invalid TLS hello suffix");
    let mut name = None;
    while !extensions.is_empty() {
        let kind = word(&mut extensions)?;
        let n = word(&mut extensions)?;
        let mut data = take(&mut extensions, n)?;
        ensure!(
            kind != 0xfe0d,
            "encrypted client hello cannot be authorized by this proxy"
        );
        if kind == 0 {
            ensure!(name.is_none(), "duplicate TLS server name");
            let n = word(&mut data)?;
            ensure!(n == data.len(), "invalid TLS names length");
            ensure!(take(&mut data, 1)? == [0], "unsupported TLS name type");
            let n = word(&mut data)?;
            let value = std::str::from_utf8(take(&mut data, n)?)?;
            ensure!(data.is_empty(), "multiple TLS server names");
            name = Some(value);
        }
    }
    ensure!(
        name.is_some_and(|n| n
            .trim_end_matches('.')
            .eq_ignore_ascii_case(host.trim_end_matches('.'))),
        "TLS server name differs from CONNECT authority"
    );
    Ok(())
}
async fn checked_client_hello<S: AsyncRead + Unpin>(
    client: &mut S,
    mut wire: Vec<u8>,
    host: &str,
) -> Result<Vec<u8>> {
    let mut offset = 0;
    let mut handshake = Vec::new();
    loop {
        while wire.len() < offset + 5 {
            let mut chunk = [0u8; 4096];
            let n = client.read(&mut chunk).await?;
            ensure!(n > 0 && wire.len() + n <= 65_536, "invalid TLS hello size");
            wire.extend_from_slice(&chunk[..n]);
        }
        ensure!(
            wire[offset] == 22 && wire[offset + 1] == 3,
            "CONNECT requires a TLS handshake"
        );
        let size = u16::from_be_bytes([wire[offset + 3], wire[offset + 4]]) as usize;
        ensure!(
            size > 0 && size <= 16_384 && offset + 5 + size <= 65_536,
            "TLS record size limit"
        );
        while wire.len() < offset + 5 + size {
            let mut chunk = [0u8; 4096];
            let n = client.read(&mut chunk).await?;
            ensure!(n > 0 && wire.len() + n <= 65_536, "invalid TLS hello size");
            wire.extend_from_slice(&chunk[..n]);
        }
        handshake.extend_from_slice(&wire[offset + 5..offset + 5 + size]);
        offset += 5 + size;
        if handshake.len() >= 4 {
            ensure!(handshake[0] == 1, "TLS client hello required");
            let n = ((handshake[1] as usize) << 16)
                | ((handshake[2] as usize) << 8)
                | handshake[3] as usize;
            ensure!(n <= 60_000, "TLS hello exceeds limit");
            if handshake.len() >= n + 4 {
                tls_name(&handshake[4..n + 4], host)?;
                return Ok(wire);
            }
        }
    }
}
