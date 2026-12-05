//! A minimal, dependency-free HTTP/1.1 client: SPARQL `SERVICE` federation —
//! the counterpart to the [`crate::server`] endpoint — and generic `POST`s
//! such as the asynchronous-operation callbacks of [`crate::gapi::tasks`].
//!
//! It does exactly enough to drive a federated query: open a TCP connection,
//! `POST` a SPARQL query to an `http://host:port/path` endpoint, read the whole
//! response, and parse the returned SPARQL 1.1 Query Results JSON into bindings.
//! [`post`] / [`post_with`] send any body (e.g. a JSON callback) the same way.
//!
//! Scope (mirroring `server.rs`): `http://` (and, for [`post_with`] with the
//! optional `tls` feature, `https://`; `SERVICE` stays `http://` only),
//! `Connection: close` one-shot requests, and SPARQL-results JSON read with
//! the crate's depth-limited [`crate::json`] parser (a hostile endpoint's
//! reply is untrusted input: nesting it absurdly deep is a parse error, not
//! a stack overflow that aborts the process). The body is read to EOF
//! after the headers, so it assumes a `Content-Length` / connection-close
//! response — `Transfer-Encoding: chunked` and `gzip` are NOT decoded (works
//! against this crate's own `server.rs`; some public endpoints chunk). Auth
//! and redirects are out of scope. Every exchange is bounded by [`Limits`].

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::json::Json;
use crate::model::Term;

/// A single returned solution: each bound variable mapped to its RDF term.
pub type ServiceSolution = Vec<(String, Term)>;

/// Bounds on one [`sparql_post`] exchange, so a slow, dead or hostile
/// endpoint cannot hold the query (and the database lock it runs under)
/// indefinitely, nor make it buffer unbounded data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The whole exchange — connect, send, receive — must finish within this.
    /// (A per-read timeout alone would let a peer trickling one byte at a time
    /// keep it going forever.)
    pub total: Duration,
    /// Largest response accepted, headers included.
    pub max_response: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            total: Duration::from_secs(30),
            max_response: 64 << 20,
        }
    }
}

/// POST `query` to a SPARQL endpoint at `url` and return the raw response body.
///
/// The body is sent verbatim with `Content-Type: application/sparql-query`,
/// which [`crate::server`] accepts as the query text. Errors on a non-2xx
/// status so callers can treat a remote failure like a connection failure, and
/// when the exchange exceeds the default [`Limits`].
pub fn sparql_post(url: &str, query: &str) -> io::Result<String> {
    sparql_post_with(url, query, Limits::default())
}

/// [`sparql_post`] with explicit [`Limits`].
pub fn sparql_post_with(url: &str, query: &str, limits: Limits) -> io::Result<String> {
    sparql_post_opts(
        url,
        query,
        &PostOptions {
            limits,
            ..PostOptions::default()
        },
    )
}

/// [`sparql_post`] under `opts`: its [`Limits`] and its
/// [`refuse_local`](PostOptions::refuse_local) policy (`ca_file` is unused:
/// `SERVICE` is `http://` only). A refused host-local address is a
/// [`PermissionDenied`](io::ErrorKind::PermissionDenied) error that
/// [`is_host_local_refusal`] recognises. The query engine calls this for
/// `SERVICE`, refusing host-local addresses unless the database's
/// [`LoadPolicy`](crate::db::LoadPolicy) allows them.
pub fn sparql_post_opts(url: &str, query: &str, opts: &PostOptions) -> io::Result<String> {
    let (host, port, path) = parse_http_url(url)?;
    // RFC 9112: the port is part of `Host` unless it is the default (the
    // host is as written in the URL, an IPv6 literal with its brackets).
    let host_header = if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: gstore-rust/0.1\r\n\
         Accept: application/sparql-results+json\r\n\
         Content-Type: application/sparql-query\r\n\
         Content-Length: {len}\r\n\
         Connection: close\r\n\r\n{query}",
        len = query.len()
    );
    let target = HttpUrl {
        tls: false,
        host,
        port,
        path,
    };
    let raw = exchange(
        &target,
        request.as_bytes(),
        opts.limits,
        None,
        opts.refuse_local,
        "SERVICE endpoint",
    )?;
    let reply = parse_reply(&raw)?;
    if !reply.is_success() {
        return Err(io::Error::other(format!(
            "endpoint returned HTTP {}",
            reply.status
        )));
    }
    Ok(reply.body)
}

/// The response to a [`post`]: its HTTP status and body (decoded lossily as
/// UTF-8; a chunked body is returned as sent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: String,
}

impl HttpReply {
    /// Whether the status is 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Options of [`post_with`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostOptions {
    /// Bounds on the exchange (time and response size).
    pub limits: Limits,
    /// For `https://` (feature `tls`): a PEM file of the CA certificates to
    /// trust. `None` = the system bundle (`$SSL_CERT_FILE`, else the usual
    /// Linux / BSD / macOS locations).
    pub ca_file: Option<PathBuf>,
    /// Refuse to connect to a host-local address ([`is_local_addr`]):
    /// checked on every address the host resolves to, right before
    /// connecting to it (so a DNS answer cannot slip one past a check made
    /// earlier).
    pub refuse_local: bool,
}

/// Whether `ip` reaches this host, its link or the provider's
/// infrastructure rather than a network service a client may name — an
/// address a client must not make the server contact (`SERVICE` under a
/// policy without host-local hosts, `remote=true` downloads, asynchronous
/// callbacks):
///
/// * IPv4: this network `0.0.0.0/8` (unspecified included), loopback
///   `127.0.0.0/8`, link-local `169.254.0.0/16` (cloud metadata endpoints
///   live there), the shared address space `100.64.0.0/10` (RFC 6598; e.g.
///   a cloud metadata service at `100.100.100.200`), benchmarking
///   `198.18.0.0/15` (RFC 2544), multicast `224.0.0.0/4` and the reserved
///   `240.0.0.0/4` (broadcast included);
/// * IPv6: loopback, unspecified, link-local `fe80::/10`, site-local
///   `fec0::/10` (deprecated), unique-local `fc00::/7` (an IPv6 cloud
///   metadata endpoint lives at `fd00:ec2::254`) and multicast `ff00::/8`;
/// * IPv4 embedded in IPv6: mapped `::ffff:a.b.c.d`, NAT64
///   `64:ff9b::a.b.c.d` and 6to4 `2002:aabb:ccdd::/48` addresses whose IPv4
///   address is one of the above, and the whole deprecated IPv4-compatible
///   block `::/96` (never a public endpoint).
///
/// Other private networks (`10/8`, `172.16/12`, `192.168/16`) are not
/// host-local: the outbound features reach internal hosts by design (see
/// docs/DEPLOY.md).
pub fn is_local_addr(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 0
                || v4.is_loopback()
                || v4.is_link_local()
                || (a == 100 && (b & 0xc0) == 64)
                || (a == 198 && (b & 0xfe) == 18)
                || a >= 224
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let embedded = |hi: u16, lo: u16| {
                IpAddr::V4(std::net::Ipv4Addr::from(
                    (u32::from(hi) << 16) | u32::from(lo),
                ))
            };
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_local_addr(&IpAddr::V4(v4));
            }
            if seg[..6] == [0; 6] {
                // `::/96`: unspecified, loopback and the IPv4-compatible block.
                return true;
            }
            if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_local_addr(&embedded(seg[6], seg[7]));
            }
            if seg[0] == 0x2002 {
                return is_local_addr(&embedded(seg[1], seg[2]));
            }
            (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xffc0) == 0xfec0
                || (seg[0] & 0xfe00) == 0xfc00
                || v6.is_multicast()
        }
    }
}

/// The error inside the [`io::Error`] of a connection refused because the
/// address is host-local ([`PostOptions::refuse_local`]).
#[derive(Debug)]
struct HostLocalRefused {
    what: String,
    ip: IpAddr,
}

impl std::fmt::Display for HostLocalRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} address {} is host-local; refused",
            self.what, self.ip
        )
    }
}

impl std::error::Error for HostLocalRefused {}

/// Whether `e` is the refusal of a host-local address
/// ([`PostOptions::refuse_local`], [`is_local_addr`]) — a policy decision,
/// as opposed to the endpoint failing — for every address the host resolved
/// to.
pub fn is_host_local_refusal(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied
        && e.get_ref()
            .is_some_and(|inner| inner.is::<HostLocalRefused>())
}

/// `POST` `body` (labelled `content_type`) to `url` with the default
/// [`PostOptions`]; see [`post_with`].
pub fn post(url: &str, content_type: &str, body: &[u8]) -> io::Result<HttpReply> {
    post_with(url, content_type, body, &PostOptions::default())
}

/// `POST` `body` (labelled `content_type`) to `url` — `http://host[:port]/path`,
/// or `https://…` when the crate is built with the `tls` feature — and return
/// the response status and body, whatever the status. Errors are transport
/// failures: an unsupported or malformed URL, a refused connection, the
/// exchange exceeding [`Limits::total`], a response over
/// [`Limits::max_response`], a malformed response.
pub fn post_with(
    url: &str,
    content_type: &str,
    body: &[u8],
    opts: &PostOptions,
) -> io::Result<HttpReply> {
    let target = parse_url(url)?;
    if content_type.contains(['\r', '\n']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "malformed Content-Type",
        ));
    }
    let default_port = if target.tls { 443 } else { 80 };
    let host_header = if target.port == default_port {
        host_for_header(&target.host)
    } else {
        format!("{}:{}", host_for_header(&target.host), target.port)
    };
    let head = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: gstore-rust/0.1\r\n\
         Accept: */*\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {len}\r\n\
         Connection: close\r\n\r\n",
        path = target.path,
        len = body.len()
    );
    let mut request = head.into_bytes();
    request.extend_from_slice(body);
    let raw = exchange(
        &target,
        &request,
        opts.limits,
        opts.ca_file.as_deref(),
        opts.refuse_local,
        "HTTP endpoint",
    )?;
    parse_reply(&raw)
}

/// The response to a [`get_with`]: its HTTP status and raw body bytes (a
/// `Transfer-Encoding: chunked` body is decoded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpGetReply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl HttpGetReply {
    /// Whether the status is 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// `GET` `url` (`http://`, or `https://` with the `tls` feature) asking for
/// `accept`, within `opts` (time, size, local-address policy), and return the
/// status and body, whatever the status. Used to download RDF sources
/// (`gbuild`/`gadd` URLs, `/api` `remote` files, SPARQL `LOAD`).
pub fn get_with(url: &str, accept: &str, opts: &PostOptions) -> io::Result<HttpGetReply> {
    let target = parse_url(url)?;
    if accept.contains(['\r', '\n']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "malformed Accept",
        ));
    }
    let default_port = if target.tls { 443 } else { 80 };
    let host_header = if target.port == default_port {
        host_for_header(&target.host)
    } else {
        format!("{}:{}", host_for_header(&target.host), target.port)
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: gstore-rust/0.1\r\n\
         Accept: {accept}\r\n\
         Connection: close\r\n\r\n",
        path = target.path,
    );
    let raw = exchange(
        &target,
        request.as_bytes(),
        opts.limits,
        opts.ca_file.as_deref(),
        opts.refuse_local,
        "HTTP endpoint",
    )?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status"))?;
    let chunked = head.lines().skip(1).any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });
    let body = &raw[split + 4..];
    let body = if chunked {
        dechunk(body)?
    } else {
        body.to_vec()
    };
    Ok(HttpGetReply { status, body })
}

/// Decode a `Transfer-Encoding: chunked` body.
fn dechunk(mut b: &[u8]) -> io::Result<Vec<u8>> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "malformed chunked body");
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").ok_or_else(bad)?;
        let size_line = std::str::from_utf8(&b[..eol]).map_err(|_| bad())?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| bad())?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        // A size near `usize::MAX` (from a hostile server) must not wrap.
        let end = size
            .checked_add(2)
            .filter(|&end| end <= b.len())
            .ok_or_else(bad)?;
        out.extend_from_slice(&b[..size]);
        b = &b[end..];
    }
}

/// A parsed `http://` / `https://` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpUrl {
    /// `https://`.
    pub tls: bool,
    /// The host name or IP address (an IPv6 literal without its brackets).
    pub host: String,
    pub port: u16,
    /// The path and query (`/` when the URL has none).
    pub path: String,
}

/// Parse an `http://host[:port][/path]` URL — or `https://…` when the crate
/// is built with the `tls` feature (otherwise an `https://` URL is an
/// `Unsupported` error). A fragment is dropped; user info is refused.
pub fn parse_url(url: &str) -> io::Result<HttpUrl> {
    let url = url.trim();
    let url = url.split_once('#').map_or(url, |(u, _)| u);
    let (tls, rest) = if let Some(rest) = strip_prefix_ci(url, "http://") {
        (false, rest)
    } else if let Some(rest) = strip_prefix_ci(url, "https://") {
        if !cfg!(feature = "tls") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "https:// needs the `tls` feature; only http:// is supported",
            ));
        }
        (true, rest)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "only http:// and https:// URLs are supported",
        ));
    };
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) if rest.as_bytes()[i] == b'?' => (&rest[..i], format!("/{}", &rest[i..])),
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.contains('@') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "URLs with user info are not supported",
        ));
    }
    let default_port = if tls { 443 } else { 80 };
    let bad_port = || io::Error::new(io::ErrorKind::InvalidInput, "bad port");
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6
            .split_once(']')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad IPv6 host"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| bad_port())?,
            None if after.is_empty() => default_port,
            None => return Err(bad_port()),
        };
        (host.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| bad_port())?),
            None => (authority.to_string(), default_port),
        }
    };
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty host"));
    }
    if path.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "malformed path (whitespace or control characters)",
        ));
    }
    Ok(HttpUrl {
        tls,
        host,
        port,
        path,
    })
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

/// `host` as written in a `Host:` header (an IPv6 literal in brackets).
fn host_for_header(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Connect to `target`, send `request` and read the raw response to EOF, all
/// within `limits`: the deadline covers connect, send and receive (a per-read
/// timeout alone would let a peer trickling one byte at a time go on
/// forever), and the response may not exceed the size cap.
fn exchange(
    target: &HttpUrl,
    request: &[u8],
    limits: Limits,
    ca_file: Option<&Path>,
    refuse_local: bool,
    what: &str,
) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + limits.total;
    let timed_out = || io::Error::new(io::ErrorKind::TimedOut, format!("{what} timed out"));
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(timed_out)
    };
    let mut stream = None;
    let mut last_err = io::Error::new(io::ErrorKind::NotFound, "endpoint host did not resolve");
    for addr in resolve_within(&target.host, target.port, remaining()?, what)? {
        if refuse_local && is_local_addr(&addr.ip()) {
            last_err = io::Error::new(
                io::ErrorKind::PermissionDenied,
                HostLocalRefused {
                    what: what.to_string(),
                    ip: addr.ip(),
                },
            );
            continue;
        }
        match TcpStream::connect_timeout(&addr, remaining()?) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = e,
        }
    }
    let mut stream = stream.ok_or(last_err)?;
    stream.set_write_timeout(Some(remaining()?))?;
    // A second handle on the socket re-arms the read timeout while the
    // (possibly TLS-wrapped) stream is borrowed for reading.
    let ctl = stream.try_clone()?;
    let arm = || -> io::Result<()> { ctl.set_read_timeout(Some(remaining()?)) };
    if target.tls {
        #[cfg(feature = "tls")]
        {
            // The handshake reads the peer many times inside the first
            // write: every one of those reads (and writes) is bounded by
            // what is left of the deadline (`DeadlineStream`), so neither a
            // peer that never answers the ClientHello (review gapi#12) nor
            // one trickling its handshake a byte at a time (round-2 review)
            // holds the caller past it.
            let stream = DeadlineStream {
                inner: stream,
                deadline,
            };
            let mut tls = tls_client::connect(stream, &target.host, ca_file)?;
            arm()?;
            tls.write_all(request).map_err(|e| match e.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => timed_out(),
                _ => e,
            })?;
            tls.flush()?;
            return read_to_eof(&mut tls, &arm, limits, &timed_out, what);
        }
        #[cfg(not(feature = "tls"))]
        {
            let _ = ca_file;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "https:// needs the `tls` feature",
            ));
        }
    }
    stream.write_all(request)?;
    stream.flush()?;
    read_to_eof(&mut stream, &arm, limits, &timed_out, what)
}

/// Start a TLS client session to `host` over `sock` — the `https://` client
/// side of [`post_with`] (`rustls`, pure-`ring` backend), verifying the
/// server's certificate against the CA certificates of `ca_file` (`None`:
/// `$SSL_CERT_FILE`, else the system bundle), for a caller that runs its own
/// exchange over the stream (`gconsole`, which must be able to shut the
/// socket down from another thread on Ctrl-C and to wait for a long query
/// without a deadline). The handshake runs on the first read or write, or
/// when the caller drives it (`conn.complete_io`); bound it with the
/// socket's timeouts.
#[cfg(feature = "tls")]
pub fn tls_client_stream<S: Read + Write>(
    sock: S,
    host: &str,
    ca_file: Option<&Path>,
) -> io::Result<rustls::StreamOwned<rustls::ClientConnection, S>> {
    tls_client::connect(sock, host, ca_file)
}

/// A TCP stream each of whose reads and writes is bounded by what is left
/// of `deadline`, failing with `TimedOut` once it has passed — what the TLS
/// session runs over: rustls drives the whole handshake with many reads
/// inside one write, and a read timeout armed once before it bounded only
/// each read, so a peer sending a byte now and then held the caller
/// indefinitely (round-2 review).
#[cfg(feature = "tls")]
struct DeadlineStream {
    inner: TcpStream,
    deadline: Instant,
}

#[cfg(feature = "tls")]
impl DeadlineStream {
    fn left(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "deadline passed"))
    }
}

#[cfg(feature = "tls")]
impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.left()?;
        self.inner.set_read_timeout(Some(left))?;
        self.inner.read(buf)
    }
}

#[cfg(feature = "tls")]
impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.left()?;
        self.inner.set_write_timeout(Some(left))?;
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Resolve `host:port` within `limit`: the system resolver runs on a helper
/// thread, so a resolver that hangs costs the caller at most `limit` (the
/// helper finishes in the background when the resolver gives up). An IP
/// literal is not looked up. Review gapi#12: a callback (or `SERVICE`)
/// host whose name never resolves could otherwise hold a task thread far
/// past its deadline.
fn resolve_within(
    host: &str,
    port: u16,
    limit: Duration,
    what: &str,
) -> io::Result<Vec<SocketAddr>> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let name = host.to_string();
    std::thread::Builder::new()
        .name("gstore-resolve".to_string())
        .spawn(move || {
            #[cfg(test)]
            resolve_hook::maybe_hang(&name);
            let found = (name.as_str(), port)
                .to_socket_addrs()
                .map(|addrs| addrs.collect::<Vec<_>>());
            let _ = tx.send(found);
        })?;
    match rx.recv_timeout(limit) {
        Ok(found) => found,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{what} timed out resolving '{host}'"),
        )),
    }
}

/// Test hook: a resolver that hangs. A name ending in [`HANGING`] blocks its
/// lookup until [`release`] (or a hang guard) — for the test that the
/// caller's deadline bounds name resolution.
#[cfg(test)]
pub(crate) mod resolve_hook {
    use std::sync::{Condvar, Mutex, PoisonError};
    use std::time::Duration;

    /// The suffix of names whose lookup hangs.
    pub(crate) const HANGING: &str = ".resolver-hangs.invalid";

    /// (lookups hanging now, released)
    static STATE: Mutex<(u32, bool)> = Mutex::new((0, false));
    static CHANGED: Condvar = Condvar::new();

    pub(super) fn maybe_hang(name: &str) {
        if !name.ends_with(HANGING) {
            return;
        }
        let mut st = STATE.lock().unwrap_or_else(PoisonError::into_inner);
        st.0 += 1;
        CHANGED.notify_all();
        let (mut st, _) = CHANGED
            .wait_timeout_while(st, Duration::from_secs(60), |s| !s.1)
            .unwrap_or_else(PoisonError::into_inner);
        st.0 -= 1;
    }

    /// Whether a lookup is hanging now.
    pub(crate) fn hanging() -> bool {
        STATE.lock().unwrap_or_else(PoisonError::into_inner).0 > 0
    }

    /// Let every hanging lookup (and every later one) go on.
    pub(crate) fn release() {
        STATE.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
        CHANGED.notify_all();
    }
}

/// Read to EOF, re-arming the read timeout with what is left of the deadline
/// before every read (`arm`), and stop at the size cap.
fn read_to_eof<S: Read>(
    stream: &mut S,
    arm: &dyn Fn() -> io::Result<()>,
    limits: Limits,
    timed_out: &dyn Fn() -> io::Error,
    what: &str,
) -> io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        arm()?;
        let n = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(timed_out())
            }
            // A TLS peer that closes without `close_notify` after sending its
            // response (common with `Connection: close`): keep what arrived.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !raw.is_empty() => break,
            Err(e) => return Err(e),
        };
        if raw.len() + n > limits.max_response {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{what} response larger than {} bytes", limits.max_response),
            ));
        }
        raw.extend_from_slice(&buf[..n]);
    }
    Ok(raw)
}

/// Split a raw HTTP response into its status and body.
fn parse_reply(raw: &[u8]) -> io::Result<HttpReply> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    // Status line: `HTTP/1.1 200 OK`.
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status"))?;
    Ok(HttpReply {
        status,
        body: body.to_string(),
    })
}

/// The `https://` client side (feature `tls`): `rustls` with the pure-`ring`
/// backend, trusting the CA certificates of a PEM bundle.
#[cfg(feature = "tls")]
mod tls_client {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// Where the system CA bundle usually lives.
    const SYSTEM_BUNDLES: &[&str] = &[
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/ssl/cert.pem",
        "/usr/local/etc/openssl/cert.pem",
    ];

    fn bundle_path(ca_file: Option<&Path>) -> io::Result<PathBuf> {
        if let Some(p) = ca_file {
            return Ok(p.to_path_buf());
        }
        if let Some(p) = std::env::var_os("SSL_CERT_FILE") {
            return Ok(PathBuf::from(p));
        }
        SYSTEM_BUNDLES
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "no CA certificate bundle found for https:// (set SSL_CERT_FILE)",
                )
            })
    }

    /// Start a TLS session to `host` over `sock`, verifying the server's
    /// certificate against the CA bundle.
    pub(super) fn connect<S: io::Read + io::Write>(
        sock: S,
        host: &str,
        ca_file: Option<&Path>,
    ) -> io::Result<rustls::StreamOwned<rustls::ClientConnection, S>> {
        let path = bundle_path(ca_file)?;
        let pem = std::fs::read(&path)?;
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&pem) {
            // A certificate the store rejects is skipped, not fatal.
            let _ = roots.add(cert.map_err(crate::server::pem_io_error)?);
        }
        if roots.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("no usable CA certificate in {}", path.display()),
            ));
        }
        let provider = crate::server::tls_crypto_provider();
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(host.to_string())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let conn =
            rustls::ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
        Ok(rustls::StreamOwned::new(conn, sock))
    }
}

/// Split an `http://host[:port]/path` URL into `(host, port, path)`.
///
/// Whitespace and control characters are refused anywhere in the URL, as
/// [`parse_url`] does: the host and path are written into the request line
/// and the `Host:` header verbatim, and a SPARQL IRIREF can carry them
/// (`\u000D\u000A` decodes to CR LF), which would inject request headers.
fn parse_http_url(url: &str) -> io::Result<(String, u16, String)> {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "malformed URL (whitespace or control characters)",
        ));
    }
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "only http:// is supported"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port = p
                .parse::<u16>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad port"))?;
            (h.to_string(), port)
        }
        None => (authority.to_string(), 80),
    };
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty host"));
    }
    Ok((host, port, path))
}

/// Parse SPARQL 1.1 Query Results JSON into a list of solutions.
///
/// Expects the standard envelope
/// `{"head":{"vars":[…]},"results":{"bindings":[ {var: {type,value,…}}, … ]}}`
/// and decodes each binding object into an RDF [`Term`].
///
/// The body is untrusted (any endpoint a query names): it is read with the
/// crate's [`crate::json::parse`] — byte-based, nesting limited to
/// [`crate::json::MAX_DEPTH`], surrogate-pair escapes combined (a lone
/// surrogate is malformed) — so a hostile reply is an
/// [`InvalidData`](io::ErrorKind::InvalidData) error, never a stack overflow.
pub fn parse_sparql_json(body: &str) -> io::Result<Vec<ServiceSolution>> {
    let json = crate::json::parse(body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad JSON: {e}")))?;
    let bindings = json
        .get("results")
        .and_then(|r| r.get("bindings"))
        .and_then(Json::as_array)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no results.bindings array"))?;

    let mut out = Vec::with_capacity(bindings.len());
    for row in bindings {
        let obj = row.as_object().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "binding is not an object")
        })?;
        let mut sol = Vec::with_capacity(obj.len());
        for (var, cell) in obj {
            let term = rdf_term_from_json(cell)?;
            sol.push((var.clone(), term));
        }
        out.push(sol);
    }
    Ok(out)
}

/// Decode one `{"type":…,"value":…}` RDF-term JSON object into a [`Term`].
fn rdf_term_from_json(cell: &Json) -> io::Result<Term> {
    let ty = cell
        .get("type")
        .and_then(Json::as_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "binding cell missing type"))?;
    let value = cell
        .get("value")
        .and_then(Json::as_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "binding cell missing value"))?
        .to_string();
    Ok(match ty {
        "uri" => Term::Iri(value),
        "bnode" => Term::Blank(value),
        // "literal" and the legacy "typed-literal" both carry datatype/lang.
        _ => {
            let datatype = cell
                .get("datatype")
                .and_then(Json::as_str)
                .map(str::to_string);
            let lang = cell
                .get("xml:lang")
                .and_then(Json::as_str)
                .map(str::to_string);
            Term::Literal {
                value,
                datatype,
                lang,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dechunk_refuses_sizes_that_would_overflow() {
        assert_eq!(dechunk(b"3\r\nabc\r\n0\r\n\r\n").unwrap(), b"abc");
        for body in [
            &b"fffffffffffffffe\r\nabc\r\n0\r\n\r\n"[..],
            b"ffffffffffffffff\r\nabc\r\n0\r\n\r\n",
            b"4\r\nabc\r\n0\r\n\r\n",
        ] {
            assert_eq!(
                dechunk(body).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{body:?}"
            );
        }
    }
    use std::net::TcpListener;

    /// Serve one connection: read the request, then run `respond` on it.
    fn one_shot(respond: impl FnOnce(TcpStream) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/sparql", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            respond(s);
        });
        url
    }

    /// A peer that trickles its response (each byte well within a per-read
    /// timeout) cannot stretch the exchange past the total deadline. review
    /// http#20: the trickle never ends by itself (it stops when the client
    /// hangs up), so a call that returns at all — with `TimedOut` — was cut
    /// off by the deadline; the receive timeout is only a hang guard (this
    /// used to be "within 3 s" against a 10 s trickle).
    #[test]
    fn a_trickling_endpoint_hits_the_total_deadline() {
        let url = one_shot(|mut s| loop {
            if s.write_all(b"x").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        });
        let limits = Limits {
            total: Duration::from_millis(700),
            ..Limits::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(sparql_post_with(
                &url,
                "SELECT * WHERE { ?s ?p ?o }",
                limits,
            ));
        });
        let err = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the trickle held the request past its deadline")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
    }

    /// A response over the size cap is refused instead of buffered whole.
    #[test]
    fn an_oversized_response_is_refused() {
        let url = one_shot(|mut s| {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            let _ = s.write_all(&vec![b' '; 300 * 1024]);
        });
        let limits = Limits {
            max_response: 64 * 1024,
            ..Limits::default()
        };
        let err = sparql_post_with(&url, "ASK {}", limits).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(err.to_string().contains("larger than"), "{err}");
    }

    #[test]
    fn parses_select_results_json() {
        let body = r#"{"head":{"vars":["o","name"]},"results":{"bindings":[
            {"o":{"type":"uri","value":"http://ex/b"},
             "name":{"type":"literal","value":"Alice"}},
            {"name":{"type":"literal","value":"Bonjour","xml:lang":"fr"}}
        ]}}"#;
        let sols = parse_sparql_json(body).unwrap();
        assert_eq!(sols.len(), 2);
        assert_eq!(
            sols[0],
            vec![
                ("o".to_string(), Term::iri("http://ex/b")),
                ("name".to_string(), Term::plain_literal("Alice")),
            ]
        );
        assert_eq!(
            sols[1][0].1,
            Term::Literal {
                value: "Bonjour".into(),
                datatype: None,
                lang: Some("fr".into()),
            }
        );
    }

    #[test]
    fn parses_typed_literal_and_empty_bindings() {
        let body = r#"{"head":{"vars":["n"]},"results":{"bindings":[
            {"n":{"type":"literal","value":"42","datatype":"http://www.w3.org/2001/XMLSchema#integer"}}
        ]}}"#;
        let sols = parse_sparql_json(body).unwrap();
        assert_eq!(
            sols[0][0].1,
            Term::typed_literal("42", "http://www.w3.org/2001/XMLSchema#integer")
        );

        let empty = r#"{"head":{"vars":[]},"results":{"bindings":[]}}"#;
        assert!(parse_sparql_json(empty).unwrap().is_empty());
    }

    #[test]
    fn rejects_non_results_json() {
        assert!(parse_sparql_json(r#"{"error":"boom"}"#).is_err());
        assert!(parse_sparql_json("not json").is_err());
    }

    #[test]
    fn splits_http_urls() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:7000/sparql").unwrap(),
            ("127.0.0.1".to_string(), 7000, "/sparql".to_string())
        );
        assert_eq!(
            parse_http_url("http://example.org/q").unwrap(),
            ("example.org".to_string(), 80, "/q".to_string())
        );
        assert_eq!(
            parse_http_url("http://host:9").unwrap(),
            ("host".to_string(), 9, "/".to_string())
        );
        assert!(parse_http_url("https://secure/x").is_err());
        // Whitespace / control characters would reach the request line or
        // the Host header verbatim (review M8).
        for bad in [
            "http://h/a\r\nX: y",
            "http://h/a b",
            "http://h/a\tb",
            "http://h\r\nX: y/a",
            "http://h/a\u{7f}",
        ] {
            assert_eq!(
                parse_http_url(bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{bad:?}"
            );
        }
    }

    /// A refused host-local address is recognisable as a policy refusal.
    #[test]
    fn sparql_post_opts_refuses_host_local_addresses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/sparql", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let opts = PostOptions {
            refuse_local: true,
            ..PostOptions::default()
        };
        let err = sparql_post_opts(&url, "ASK {}", &opts).unwrap_err();
        assert!(is_host_local_refusal(&err), "{err}");
        assert!(err.to_string().contains("is host-local"), "{err}");
        assert!(listener.accept().is_err(), "nothing connected");
        let other = io::Error::new(io::ErrorKind::PermissionDenied, "EACCES");
        assert!(!is_host_local_refusal(&other));
    }

    #[test]
    fn parses_post_urls() {
        let u = parse_url("http://127.0.0.1:8080/cb?x=1").unwrap();
        assert_eq!(
            (u.tls, u.host.as_str(), u.port, u.path.as_str()),
            (false, "127.0.0.1", 8080, "/cb?x=1")
        );
        let u = parse_url("HTTP://example.org?q=1#frag").unwrap();
        assert_eq!((u.port, u.path.as_str()), (80, "/?q=1"));
        let u = parse_url("http://[::1]:9/x").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("::1", 9));
        assert_eq!(parse_url("http://[::1]").unwrap().port, 80);
        for bad in [
            "ftp://x/y",
            "http://",
            "http://:80/x",
            "http://h:notaport/",
            "http://user:pw@h/",
            "http://h/a b",
            "http://h/a\r\nX: y",
            "/relative",
        ] {
            assert!(parse_url(bad).is_err(), "{bad:?}");
        }
        let https = parse_url("https://secure/x");
        if cfg!(feature = "tls") {
            assert_eq!(https.unwrap().port, 443);
        } else {
            assert_eq!(https.unwrap_err().kind(), io::ErrorKind::Unsupported);
        }
    }

    /// `post` sends the body with its content type and returns any status.
    #[test]
    fn post_sends_the_body_and_returns_the_status() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook?k=v", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            // Read until the whole body has arrived.
            while !String::from_utf8_lossy(&req).ends_with(r#"{"a":"bcdefgh"}"#) {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 2\r\n\r\nno")
                .unwrap();
            String::from_utf8(req).unwrap()
        });
        let reply = post(&url, "application/json", br#"{"a":"bcdefgh"}"#).unwrap();
        assert_eq!(reply.status, 503);
        assert_eq!(reply.body, "no");
        assert!(!reply.is_success());
        let req = server.join().unwrap();
        assert!(req.starts_with("POST /hook?k=v HTTP/1.1\r\n"), "{req}");
        assert!(
            req.contains("\r\nContent-Type: application/json\r\n"),
            "{req}"
        );
        assert!(req.contains("\r\nContent-Length: 15\r\n"), "{req}");
        assert!(req.contains("\r\nHost: 127.0.0.1:"), "{req}");
    }

    /// A self-signed EC end-entity cert (CN=localhost, SAN DNS:localhost + IP
    /// 127.0.0.1) and its key — the same pair as the `server.rs` TLS tests.
    #[cfg(feature = "tls")]
    const CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBvTCCAWOgAwIBAgIUKHclqAxNOvVOQ3kWyfFT+rCJUHwwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MB4XDTI2MDcwMjIwMjkyMFoXDTM2MDYyOTIw
MjkyMFowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYIKoZIzj0D
AQcDQgAEYHEfrA2tZnM3sdpdua9aH0oSv8G2EmRrc10JlY7xgVO8+6VoyIJqtvH5
AxyPvu6UfMZMa+/UFLAmk+WCYEKCi6OBkjCBjzAdBgNVHQ4EFgQUJOZ8AYKC5S5i
QJhbdtMpHgmjlaowHwYDVR0jBBgwFoAUJOZ8AYKC5S5iQJhbdtMpHgmjlaowGgYD
VR0RBBMwEYIJbG9jYWxob3N0hwR/AAABMAwGA1UdEwEB/wQCMAAwDgYDVR0PAQH/
BAQDAgeAMBMGA1UdJQQMMAoGCCsGAQUFBwMBMAoGCCqGSM49BAMCA0gAMEUCIQCo
ndoh3KosHMemvMMbjxtaNbbXmxGjfsgme3rBkLuziQIgFeUx/cU+Fpw/Dl5McuKP
cCWfronEM/ASghi4/9ldMUI=
-----END CERTIFICATE-----
";

    #[cfg(feature = "tls")]
    const KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgUBOdoa9/azwl851s
NPlNYkOXVnBaUKf3fk8J38AOaYehRANCAARgcR+sDa1mczex2l25r1ofShK/wbYS
ZGtzXQmVjvGBU7z7pWjIgmq28fkDHI++7pR8xkxr79QUsCaT5YJgQoKL
-----END PRIVATE KEY-----
";

    /// An unrelated self-signed certificate (CN=other-ca): a valid root that
    /// did not issue [`CERT_PEM`].
    #[cfg(feature = "tls")]
    const OTHER_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBeTCCAR6gAwIBAgIUfJWIBdjY/8dCLv+oYH0m7P9hIrgwCgYIKoZIzj0EAwIw
EzERMA8GA1UEAwwIb3RoZXItY2EwHhcNMjYxMDMxMTIzMzUzWhcNMzYxMDI4MTIz
MzUzWjATMREwDwYDVQQDDAhvdGhlci1jYTBZMBMGByqGSM49AgEGCCqGSM49AwEH
A0IABPen7Zo1/Ggc3JUCj+tkkD76osA2UJMESsotlGWGjvixxKzjTBDxg6CzRLUK
zYHGM1cVp9hqTQBvkpvUlkHqqPCjUDBOMB0GA1UdDgQWBBSrD+I4q0sHlyaKbseJ
McxIgQ8FfTAfBgNVHSMEGDAWgBSrD+I4q0sHlyaKbseJMcxIgQ8FfTAMBgNVHRMB
Af8EAjAAMAoGCCqGSM49BAMCA0kAMEYCIQCEK8zaCbrSKDrvkMGiurz/ncmDQOUC
mIjSMKbBFgquUgIhAPHupNklmfNjoKbt7eKBPIKOTzsJbKSpBaMVuL/X4bNv
-----END CERTIFICATE-----
";

    /// review gapi#12: an `https://` peer that accepts the connection and
    /// never answers the TLS handshake is bounded by the deadline too (the
    /// handshake reads inside the first write, before any read timeout used
    /// to be armed). The receive timeout is only a hang guard.
    #[cfg(feature = "tls")]
    #[test]
    fn an_https_peer_that_never_answers_the_handshake_hits_the_deadline() {
        use std::sync::mpsc;
        /// Removes the directory, also when the test fails.
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "gstore_https_silent_{}_{}",
            std::process::id(),
            crate::sysdb::clock::unix_millis()
        ));
        let _cleanup = Cleanup(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        std::fs::write(&cert, CERT_PEM).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release, latch) = mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let _ = latch.recv();
            drop(sock);
        });
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let opts = PostOptions {
                limits: Limits {
                    total: Duration::from_millis(300),
                    max_response: 1 << 10,
                },
                ca_file: Some(cert),
                refuse_local: false,
            };
            let url = format!("https://localhost:{port}/cb");
            let _ = tx.send(post_with(&url, "application/json", b"{}", &opts));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(60));
        let _ = release.send(());
        holder.join().unwrap();
        let err = outcome
            .expect("the request was still blocked in the handshake")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
    }

    /// Round-2 review: a peer that trickles its TLS handshake a byte at a
    /// time — each byte well within the per-read timeout — is bounded by
    /// the request's deadline too. Before the fix the read timeout was
    /// armed once before the handshake, every read got a byte in time, and
    /// the call ended only when the peer gave up (here: with a closed
    /// connection, not a timeout).
    #[cfg(feature = "tls")]
    #[test]
    fn an_https_peer_trickling_its_handshake_hits_the_deadline() {
        use std::sync::mpsc;
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "gstore_https_trickle_{}_{}",
            std::process::id(),
            crate::sysdb::clock::unix_millis()
        ));
        let _cleanup = Cleanup(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        std::fs::write(&cert, CERT_PEM).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // A handshake record header announcing 16 KiB, then its bytes one
        // at a time, 50 ms apart, until the client hangs up (review http#20:
        // it used to stop after 5 s, so only that bounded the call).
        let trickler = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.write_all(&[0x16, 0x03, 0x03, 0x40, 0x00]);
            loop {
                std::thread::sleep(Duration::from_millis(50));
                if sock.write_all(&[0x02]).is_err() {
                    break;
                }
            }
        });
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let opts = PostOptions {
                limits: Limits {
                    total: Duration::from_millis(500),
                    max_response: 1 << 10,
                },
                ca_file: Some(cert),
                refuse_local: false,
            };
            let url = format!("https://localhost:{port}/cb");
            let _ = tx.send(post_with(&url, "application/json", b"{}", &opts));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(60));
        let err = outcome
            .expect("the request was still blocked in the handshake")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        trickler.join().unwrap();
    }

    /// Round-2 review (gapi#12): name resolution is bounded by the request's
    /// deadline — a resolver that hangs (test hook `resolve_hook`) costs the
    /// caller its deadline, and the lookup goes on in the background.
    #[test]
    fn a_hanging_resolver_costs_the_caller_only_its_deadline() {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel();
        let url = format!("http://callback{}/cb", resolve_hook::HANGING);
        std::thread::spawn(move || {
            let opts = PostOptions {
                limits: Limits {
                    total: Duration::from_millis(300),
                    max_response: 1 << 10,
                },
                ca_file: None,
                refuse_local: false,
            };
            let _ = tx.send(post_with(&url, "application/json", b"{}", &opts));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(60));
        let still_hanging = resolve_hook::hanging();
        resolve_hook::release();
        let err = outcome
            .expect("the request waited for the hanging resolver")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(err.to_string().contains("timed out resolving"), "{err}");
        assert!(
            still_hanging,
            "the lookup was still hanging when it gave up"
        );
    }

    /// `post_with` speaks https (feature `tls`), trusting the given CA file
    /// and refusing a certificate it cannot verify.
    #[cfg(feature = "tls")]
    #[test]
    fn post_over_https_verifies_the_server() {
        /// Removes the directory, also when the test fails.
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "gstore_https_post_{}_{}",
            std::process::id(),
            crate::sysdb::clock::unix_millis()
        ));
        let _cleanup = Cleanup(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, CERT_PEM).unwrap();
        std::fs::write(&key, KEY_PEM).unwrap();
        let config = crate::server::load_tls_config(&cert, &key).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            // Two connections: the trusted exchange, then the refused one.
            for _ in 0..2 {
                let (sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let conn = rustls::ServerConnection::new(std::sync::Arc::clone(&config)).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, sock);
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !String::from_utf8_lossy(&req).ends_with("{\"x\":1}") {
                    match tls.read(&mut buf) {
                        Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                if !req.is_empty() {
                    let _ = tls.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 4\r\n\r\ndone");
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                }
                seen.push(String::from_utf8_lossy(&req).into_owned());
            }
            seen
        });
        let url = format!("https://localhost:{port}/secure");
        let opts = PostOptions {
            ca_file: Some(cert.clone()),
            ..PostOptions::default()
        };
        let reply = post_with(&url, "application/json", br#"{"x":1}"#, &opts).unwrap();
        assert_eq!((reply.status, reply.body.as_str()), (201, "done"));
        // An empty CA bundle: nothing to verify against.
        let empty = dir.join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        let opts = PostOptions {
            ca_file: Some(empty),
            ..PostOptions::default()
        };
        assert!(post_with(&url, "application/json", b"{}", &opts).is_err());
        // A bundle without the server's issuer: the handshake fails.
        let other = dir.join("other.pem");
        std::fs::write(&other, OTHER_CERT_PEM).unwrap();
        let opts = PostOptions {
            ca_file: Some(other),
            ..PostOptions::default()
        };
        assert!(post_with(&url, "application/json", br#"{"x":1}"#, &opts).is_err());
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("POST /secure HTTP/1.1\r\n"), "{seen:?}");
        assert!(
            seen[1].is_empty(),
            "nothing is sent to an unverified server"
        );
    }

    /// The CA bundle is read with the PEM reader of `rustls-pki-types`
    /// (which replaced the unmaintained `rustls-pemfile`): certificates are
    /// taken from among other sections, a bundle without one is refused
    /// with its path named, and malformed PEM is `InvalidData`.
    #[cfg(feature = "tls")]
    #[test]
    fn ca_bundle_pem_is_read_section_by_section() {
        /// Removes the directory, also when the test fails.
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "gstore_ca_bundle_pem_{}_{}",
            std::process::id(),
            crate::sysdb::clock::unix_millis()
        ));
        let _cleanup = Cleanup(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = |name: &str, text: &str| {
            let p = dir.join(name);
            std::fs::write(&p, text).unwrap();
            p
        };
        // No I/O happens before the handshake, so an in-memory stream will do.
        let open = |ca: &Path| {
            tls_client_stream(io::Cursor::new(Vec::<u8>::new()), "localhost", Some(ca)).map(|_| ())
        };

        // A private-key section before the certificate is skipped.
        open(&bundle("mixed.pem", &format!("{KEY_PEM}\n{CERT_PEM}"))).expect("the certificate");

        let no_cert = bundle("key-only.pem", KEY_PEM);
        let e = open(&no_cert).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(e.to_string().contains("no usable CA certificate"), "{e}");
        assert!(
            e.to_string().contains(&no_cert.display().to_string()),
            "{e}"
        );

        // Malformed PEM after a good certificate is reported, not skipped.
        let bad = "-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n";
        let e = open(&bundle("bad.pem", &format!("{CERT_PEM}\n{bad}"))).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(e.to_string().contains("InvalidCharacter"), "{e}");
        let e = open(&bundle("open.pem", "-----BEGIN CERTIFICATE-----\nAAAA\n")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(
            e.to_string()
                .contains("section end \"CERTIFICATE\" missing"),
            "{e}"
        );

        let e = open(&dir.join("missing.pem")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
    }

    #[test]
    fn host_local_addresses() {
        for local in [
            "127.0.0.1",
            "127.1.2.3",
            "0.0.0.0",
            "169.254.169.254",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            // review sec#13: unique-local addresses (an IPv6 cloud metadata
            // endpoint is fd00:ec2::254) are host-local too.
            "fd00::1",
            "100.100.100.200",
        ] {
            assert!(is_local_addr(&local.parse().unwrap()), "{local}");
        }
        for remote in ["10.0.0.1", "192.168.1.2", "8.8.8.8", "2001:db8::1"] {
            assert!(!is_local_addr(&remote.parse().unwrap()), "{remote}");
        }
    }

    /// `refuse_local` refuses a loopback target without connecting to it.
    #[test]
    fn refuse_local_refuses_loopback_targets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let opts = PostOptions {
            refuse_local: true,
            ..PostOptions::default()
        };
        for host in ["127.0.0.1", "localhost"] {
            let err = post_with(
                &format!("http://{host}:{port}/x"),
                "text/plain",
                b"x",
                &opts,
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        }
        assert!(listener.accept().is_err(), "nothing connected");
    }

    /// A refused connection is an error at once, not a wait for the
    /// deadline. review http#20: told apart by the error's kind — a refusal,
    /// not the deadline's `TimedOut` — instead of a 3 s wall-clock bound
    /// against a 2 s deadline.
    #[test]
    fn post_to_a_closed_port_fails_fast() {
        // Port 0, which nothing can listen on (round-5 review follow-up of
        // tests-a#7): a port bound and released here could be handed to a
        // server another test of this binary binds meanwhile, which would
        // then answer instead of refusing.
        let port = 0;
        let opts = PostOptions {
            limits: Limits {
                total: Duration::from_secs(60),
                ..Limits::default()
            },
            ..PostOptions::default()
        };
        let url = format!("http://127.0.0.1:{port}/");
        let err = post_with(&url, "text/plain", b"x", &opts).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused, "{err}");
    }
}
