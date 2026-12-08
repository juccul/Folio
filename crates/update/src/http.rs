//! Minimal blocking HTTP/1.1 + HTTPS (rustls + native roots) client for update
//! metadata and resumable release downloads. Avoids pulling an async runtime
//! (tokio/hyper/h2/tower) into the desktop binary.
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use rustls_pki_types::ServerName;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    sync::{Arc, OnceLock},
    time::Duration,
};

const MAX_REDIRECTS: usize = 10;
const MAX_HEADER_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub(crate) struct Client {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    https_only: bool,
    user_agent: String,
    connect_timeout: Duration,
    default_timeout: Duration,
    tls: OnceLock<Result<Arc<ClientConfig>, String>>,
}

pub(crate) struct ClientBuilder {
    https_only: bool,
    user_agent: String,
    connect_timeout: Duration,
    timeout: Duration,
}

impl Client {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::builder().build().unwrap()
    }

    pub(crate) fn builder() -> ClientBuilder {
        ClientBuilder {
            https_only: false,
            user_agent: concat!("Folio/", env!("CARGO_PKG_VERSION")).into(),
            connect_timeout: Duration::from_secs(15),
            timeout: Duration::from_secs(30),
        }
    }

    pub(crate) fn get(&self, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder {
            client: self.clone(),
            url: url.into(),
            headers: Vec::new(),
            timeout: self.inner.default_timeout,
        }
    }

    fn tls_config(&self) -> Result<Arc<ClientConfig>, String> {
        self.inner
            .tls
            .get_or_init(build_tls_config)
            .clone()
    }
}

impl ClientBuilder {
    pub(crate) fn https_only(mut self, yes: bool) -> Self {
        self.https_only = yes;
        self
    }

    pub(crate) fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    pub(crate) fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub(crate) fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub(crate) fn build(self) -> Result<Client, String> {
        Ok(Client {
            inner: Arc::new(ClientInner {
                https_only: self.https_only,
                user_agent: self.user_agent,
                connect_timeout: self.connect_timeout,
                default_timeout: self.timeout,
                tls: OnceLock::new(),
            }),
        })
    }
}

fn build_tls_config() -> Result<Arc<ClientConfig>, String> {
    let loaded = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    let mut added = 0usize;
    for cert in loaded.certs {
        if roots.add(cert).is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        return Err(match loaded.errors.first() {
            Some(err) => format!("Could not load system TLS certificates: {err}"),
            None => "No system TLS root certificates were found".into(),
        });
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS configuration error: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

pub(crate) struct RequestBuilder {
    client: Client,
    url: String,
    headers: Vec<(String, String)>,
    timeout: Duration,
}

impl RequestBuilder {
    pub(crate) fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    pub(crate) fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub(crate) fn send(self) -> Result<Response, String> {
        for (name, value) in &self.headers {
            if has_crlf(name) || has_crlf(value) {
                return Err("Invalid HTTP header".into());
            }
        }
        let mut current_url = self.url;
        for _ in 0..=MAX_REDIRECTS {
            let parsed = ParsedUrl::parse(&current_url)?;
            if self.client.inner.https_only && !parsed.https {
                return Err("Refusing non-HTTPS update URL".into());
            }
            let response = send_once(&self.client, &parsed, &self.headers, self.timeout)?;
            if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                let Some(location) = response.header("location") else {
                    return Ok(response);
                };
                current_url = parsed.resolve_redirect(location)?;
                continue;
            }
            return Ok(response);
        }
        Err("Too many HTTP redirects".into())
    }
}

pub(crate) struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: BodyReader,
}

impl Response {
    pub(crate) fn status(&self) -> u16 {
        self.status
    }

    pub(crate) fn error_for_status(self) -> Result<Self, String> {
        if (200..300).contains(&self.status) {
            Ok(self)
        } else {
            Err(format!("HTTP status {}", self.status))
        }
    }

    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn content_length(&self) -> Option<u64> {
        self.header("content-length")
            .and_then(|v| v.trim().parse::<u64>().ok())
    }
}

impl Read for Response {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.body.read(buf)
    }
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

enum BodyReader {
    Fixed {
        reader: BufReader<Transport>,
        remaining: u64,
    },
    Chunked(ChunkedReader),
    UntilEof(BufReader<Transport>),
}

impl Read for BodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Fixed { reader, remaining } => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let max = (*remaining).min(buf.len() as u64) as usize;
                let n = reader.read(&mut buf[..max])?;
                *remaining -= n as u64;
                Ok(n)
            }
            Self::Chunked(chunked) => chunked.read(buf),
            Self::UntilEof(reader) => reader.read(buf),
        }
    }
}

struct ChunkedReader {
    reader: BufReader<Transport>,
    remaining_in_chunk: usize,
    done: bool,
}

impl Read for ChunkedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        while self.remaining_in_chunk == 0 {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Unexpected EOF in chunked HTTP response",
                ));
            }
            let size_hex = line
                .trim_end_matches(['\r', '\n'])
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            let chunk_size = usize::from_str_radix(size_hex, 16).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "Invalid HTTP chunk size")
            })?;
            if chunk_size == 0 {
                // Consume trailing headers up to the terminating blank line.
                loop {
                    line.clear();
                    let m = self.reader.read_line(&mut line)?;
                    if m == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining_in_chunk = chunk_size;
        }
        let max = self.remaining_in_chunk.min(buf.len());
        let n = self.reader.read(&mut buf[..max])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Truncated HTTP chunk",
            ));
        }
        self.remaining_in_chunk -= n;
        if self.remaining_in_chunk == 0 {
            // Consume the CRLF terminating this chunk.
            let mut crlf = [0u8; 2];
            self.reader.read_exact(&mut crlf)?;
            if crlf != *b"\r\n" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid HTTP chunk terminator",
                ));
            }
        }
        Ok(n)
    }
}

struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    target: String,
}

impl ParsedUrl {
    fn parse(raw: &str) -> Result<Self, String> {
        if has_crlf(raw) {
            return Err("Invalid URL".into());
        }
        let (https, rest) = if let Some(r) = raw.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = raw.strip_prefix("http://") {
            (false, r)
        } else {
            return Err("Unsupported URL scheme".into());
        };
        let rest = rest.split('#').next().unwrap_or(rest);
        let (authority, path_and_query) = match rest.find(['/', '?']) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err("Invalid URL authority".into());
        }
        let default_port = if https { 443 } else { 80 };
        let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
            let end = after_bracket
                .find(']')
                .ok_or_else(|| "Invalid IPv6 host in URL".to_owned())?;
            let host = &after_bracket[..end];
            let tail = &after_bracket[end + 1..];
            let port = if let Some(p) = tail.strip_prefix(':') {
                p.parse::<u16>().map_err(|_| "Invalid port in URL".to_owned())?
            } else if tail.is_empty() {
                default_port
            } else {
                return Err("Invalid IPv6 authority in URL".into());
            };
            (host.to_owned(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            let port = p
                .parse::<u16>()
                .map_err(|_| "Invalid port in URL".to_owned())?;
            (h.to_owned(), port)
        } else {
            (authority.to_owned(), default_port)
        };
        if host.is_empty() {
            return Err("Empty host in URL".into());
        }
        let target = if path_and_query.starts_with('?') {
            format!("/{path_and_query}")
        } else if path_and_query.is_empty() {
            "/".into()
        } else {
            path_and_query.to_owned()
        };
        Ok(Self {
            https,
            host,
            port,
            target,
        })
    }

    fn host_header(&self) -> String {
        let default_port = if self.https { 443 } else { 80 };
        let needs_brackets = self.host.contains(':');
        if self.port == default_port {
            if needs_brackets {
                format!("[{}]", self.host)
            } else {
                self.host.clone()
            }
        } else if needs_brackets {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn resolve_redirect(&self, location: &str) -> Result<String, String> {
        let location = location.trim();
        if location.starts_with("https://") || location.starts_with("http://") {
            return Ok(location.to_owned());
        }
        let scheme = if self.https { "https" } else { "http" };
        if let Some(rest) = location.strip_prefix("//") {
            return Ok(format!("{scheme}://{rest}"));
        }
        let host = self.host_header();
        if location.starts_with('/') {
            return Ok(format!("{scheme}://{host}{location}"));
        }
        let base_path = self.target.split('?').next().unwrap_or("/");
        let dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        Ok(format!("{scheme}://{host}{dir}{location}"))
    }
}

fn has_crlf(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("Could not resolve {host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("No network address found for {host}"));
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(format!(
        "Could not connect to {host}:{port}: {}",
        last_err.unwrap()
    ))
}

fn send_once(
    client: &Client,
    url: &ParsedUrl,
    headers: &[(String, String)],
    timeout: Duration,
) -> Result<Response, String> {
    let tcp = connect_tcp(&url.host, url.port, client.inner.connect_timeout)?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let _ = tcp.set_nodelay(true);

    let mut transport = if url.https {
        let config = client.tls_config()?;
        let server_name = ServerName::try_from(url.host.clone())
            .map_err(|_| format!("Invalid TLS host name: {}", url.host))?;
        let conn = ClientConnection::new(config, server_name)
            .map_err(|e| format!("TLS handshake setup failed: {e}"))?;
        Transport::Tls(Box::new(StreamOwned::new(conn, tcp)))
    } else {
        Transport::Plain(tcp)
    };

    let mut req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nConnection: close\r\n",
        url.target,
        url.host_header(),
        client.inner.user_agent
    );
    for (name, value) in headers {
        req.push_str(name);
        req.push_str(": ");
        req.push_str(value);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    transport
        .write_all(req.as_bytes())
        .and_then(|_| transport.flush())
        .map_err(|e| format!("Could not send HTTP request: {e}"))?;

    let mut reader = BufReader::new(transport);
    let mut header_bytes = 0usize;
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .map_err(|e| format!("Could not read HTTP response: {e}"))?;
    if n == 0 {
        return Err("Empty HTTP response".into());
    }
    header_bytes += n;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err("Unsupported HTTP response version".into());
    }
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "Invalid HTTP status code".to_owned())?;

    let mut resp_headers = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("Could not read HTTP headers: {e}"))?;
        if n == 0 {
            return Err("Truncated HTTP response headers".into());
        }
        header_bytes += n;
        if header_bytes > MAX_HEADER_BYTES {
            return Err("HTTP response headers are too large".into());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            resp_headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }

    let chunked = resp_headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let content_length = resp_headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<u64>().ok());

    let body = if chunked {
        BodyReader::Chunked(ChunkedReader {
            reader,
            remaining_in_chunk: 0,
            done: false,
        })
    } else if let Some(len) = content_length {
        BodyReader::Fixed {
            reader,
            remaining: len,
        }
    } else {
        BodyReader::UntilEof(reader)
    };

    Ok(Response {
        status,
        headers: resp_headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn rejects_non_https_when_https_only_including_redirects() {
        let client = Client::builder().https_only(true).build().unwrap();
        assert!(client.get("http://127.0.0.1/test").send().is_err());

        let parsed = ParsedUrl::parse("https://example.com/a/b").unwrap();
        assert_eq!(
            parsed.resolve_redirect("/other").unwrap(),
            "https://example.com/other"
        );
        assert_eq!(
            parsed.resolve_redirect("rel?x=1").unwrap(),
            "https://example.com/a/rel?x=1"
        );
    }

    #[test]
    fn follows_redirects_and_decodes_chunked_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for hop in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = Vec::new();
                let mut b = [0u8; 1];
                while !req.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut b).unwrap();
                    req.push(b[0]);
                }
                if hop == 0 {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let resp = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
                    stream.write_all(resp).unwrap();
                }
            }
        });
        let mut resp = Client::new()
            .get(format!("http://{addr}/start"))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        let mut out = String::new();
        resp.read_to_string(&mut out).unwrap();
        assert_eq!(out, "hello world");
        server.join().unwrap();
    }
}
