//! Minimal HTTP/1.1 over `std::net::TcpStream`.
//!
//! Servers on Tailscale are plain HTTP, so no TLS or HTTP-client crate is
//! needed. Handles Content-Length and chunked bodies and follows redirects
//! for GET requests.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn query(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

struct Url {
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<Url, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("Only http:// URLs are supported, got {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (
            h.to_owned(),
            p.parse().map_err(|_| format!("Bad port in {url}"))?,
        ),
        _ => (authority.to_owned(), 80),
    };
    if host.is_empty() {
        return Err(format!("Empty host in {url}"));
    }
    Ok(Url {
        host,
        port,
        path: path.to_owned(),
    })
}

fn read_headers(stream: &mut TcpStream) -> Result<(u16, Vec<(String, String)>), String> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        if buf.len() > 64 * 1024 {
            return Err("HTTP headers too large".into());
        }
        let n = stream
            .read(&mut byte)
            .map_err(|e| format!("Reading HTTP headers: {e}"))?;
        if n == 0 {
            return Err("Connection closed before HTTP headers".into());
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("Bad HTTP status line: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_lowercase(), v.trim().to_owned()));
        }
    }
    Ok((status, headers))
}

fn read_exact(stream: &mut TcpStream, buf: &mut [u8]) -> Result<(), String> {
    stream
        .read_exact(buf)
        .map_err(|e| format!("Reading HTTP body: {e}"))
}

fn read_chunked(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        // Read one line: <hex-size>[;extensions]\r\n
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = stream
                .read(&mut byte)
                .map_err(|e| format!("Reading chunk size: {e}"))?;
            if n == 0 {
                return Err("Connection closed inside chunked body".into());
            }
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        let size_text: String = String::from_utf8_lossy(&line)
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .to_owned();
        let size = usize::from_str_radix(&size_text, 16)
            .map_err(|_| format!("Bad chunk size: {size_text}"))?;
        if size == 0 {
            // Trailer part: consume lines until a blank line.
            loop {
                let mut trailer = Vec::new();
                loop {
                    let n = stream
                        .read(&mut byte)
                        .map_err(|e| format!("Reading chunk trailers: {e}"))?;
                    if n == 0 {
                        return Ok(body);
                    }
                    if byte[0] == b'\n' {
                        break;
                    }
                    trailer.push(byte[0]);
                }
                if trailer.iter().filter(|&&b| b != b'\r').count() == 0 {
                    return Ok(body);
                }
            }
        }
        let mut chunk = vec![0; size];
        read_exact(stream, &mut chunk)?;
        body.extend_from_slice(&chunk);
        read_exact(stream, &mut [0; 2])?; // trailing CRLF
    }
}

fn request_once(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<Response, String> {
    let parsed = parse_url(url)?;
    let addr = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .map_err(|e| format!("Resolving {}:{}: {e}", parsed.host, parsed.port))?
        .next()
        .ok_or_else(|| format!("No address for {}:{}", parsed.host, parsed.port))?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("Connecting to {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| format!("Setting read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| format!("Setting write timeout: {e}"))?;
    let mut request = format!(
        "{method} {} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: NaVIdrome/0.1.0\r\nAccept: */*\r\nConnection: close\r\n",
        parsed.path, parsed.host, parsed.port
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("Sending HTTP request: {e}"))?;
    if let Some(body) = body {
        stream
            .write_all(body)
            .map_err(|e| format!("Sending HTTP body: {e}"))?;
    }
    let (status, headers) = read_headers(&mut stream)?;
    let body = if headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked(&mut stream)?
    } else if let Some(len) = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
    {
        let mut buf = vec![0; len];
        read_exact(&mut stream, &mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .map_err(|e| format!("Reading HTTP body: {e}"))?;
        buf
    };
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// One request, following redirects for GET only (POST/PUT bodies are
/// re-sent only by the caller if it wants them to be).
pub fn request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<Response, String> {
    let mut current = url.to_owned();
    for _ in 0..5 {
        let response = request_once(method, &current, headers, body, timeout)?;
        if method != "GET" {
            return Ok(response);
        }
        if !(300..400).contains(&response.status) {
            return Ok(response);
        }
        let Some(location) = response.header("location").map(str::to_owned) else {
            return Ok(response);
        };
        current = if location.starts_with("http://") {
            location
        } else if location.starts_with('/') {
            let parsed = parse_url(&current)?;
            format!("http://{}:{}{}", parsed.host, parsed.port, location)
        } else {
            return Err(format!("Unsupported redirect location: {location}"));
        };
    }
    Err("Too many HTTP redirects".into())
}

pub fn get(url: &str, timeout: Duration) -> Result<Response, String> {
    request("GET", url, &[], None, timeout)
}

pub fn get_with(
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
) -> Result<Response, String> {
    request("GET", url, headers, None, timeout)
}

pub fn send(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<Response, String> {
    request(method, url, headers, body, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn serve_once(payload: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            stream.write_all(payload.as_bytes()).unwrap();
        });
        format!("http://127.0.0.1:{port}/rest/ping.view")
    }

    #[test]
    fn content_length_body() {
        let url = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
        let response = get(&url, Duration::from_secs(2)).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"hello");
    }

    #[test]
    fn chunked_body() {
        let url = serve_once(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
        );
        let response = get(&url, Duration::from_secs(2)).unwrap();
        assert_eq!(response.body, b"hello world");
    }

    #[test]
    fn query_encoding() {
        assert_eq!(
            query(&[("u".into(), "demo".into()), ("s".into(), "a b/c".into()),]),
            "u=demo&s=a%20b%2Fc"
        );
    }

    #[test]
    fn https_is_rejected_clearly() {
        assert!(get("https://example.com/", Duration::from_secs(1)).is_err());
    }
}
