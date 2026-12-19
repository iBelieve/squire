//! A tiny HTTP/1.1 client: GET and POST over a byte stream, for the
//! shell's `fetch` command and `apps/fetch` (the network milestone), and
//! `apps/contacts` (the taint and grants milestone). The stream is a TLS
//! connection from egress; this crate knows nothing of it, so it is tested
//! on the host.

/// An `https` URL, taken apart.
#[derive(Debug, PartialEq, Eq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    /// From the first `/`, with the query; `/` if there is none.
    pub path: String,
}

impl Url {
    /// `url` taken apart. Only `https` URLs: egress speaks nothing else.
    pub fn parse(url: &str) -> Result<Url, String> {
        let rest = url
            .strip_prefix("https://")
            .ok_or_else(|| format!("{url}: only https:// URLs"))?;
        let rest = rest.split('#').next().unwrap_or_default();
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_string()),
        };
        if authority.contains('@') {
            return Err(format!("{url}: no user names in URLs"));
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| format!("{url}: a bad port"))?),
            None => (authority, 443),
        };
        if host.is_empty() {
            return Err(format!("{url}: no host"));
        }
        if path.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(format!("{url}: spaces or control characters in the path"));
        }
        Ok(Url {
            host: host.to_ascii_lowercase(),
            port,
            path,
        })
    }

    /// The GET request for it. The connection closes after the response.
    pub fn request(&self) -> Vec<u8> {
        format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Squire\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            self.path,
            self.authority()
        )
        .into_bytes()
    }

    /// A POST request for it, of `body`, whose type is `content_type` (a
    /// media type, which must have no line breaks). The connection closes
    /// after the response.
    pub fn post(&self, content_type: &str, body: &[u8]) -> Result<Vec<u8>, String> {
        if content_type.bytes().any(|b| b < b' ' || b == 0x7f) {
            return Err("a content type has no control characters".into());
        }
        let mut request = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Squire\r\nAccept: */*\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.path,
            self.authority(),
            body.len()
        )
        .into_bytes();
        request.extend_from_slice(body);
        Ok(request)
    }

    /// The host, and the port if it is not 443.
    fn authority(&self) -> String {
        match self.port {
            443 => self.host.clone(),
            port => format!("{}:{port}", self.host),
        }
    }
}

/// A response.
#[derive(Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Whether the body was longer than the caller wanted, and cut there.
    pub truncated: bool,
}

impl Response {
    /// The first header called `name` (lower case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The most bytes of headers a response may have.
const MAX_HEADERS: usize = 64 * 1024;

/// Read a response from `read`, which returns the next bytes of the stream
/// (None at its end), keeping at most `max_body` bytes of the body.
pub fn read_response(
    mut read: impl FnMut() -> Result<Option<Vec<u8>>, String>,
    max_body: usize,
) -> Result<Response, String> {
    let mut buffer = Vec::new();
    let header_end = loop {
        if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buffer.len() > MAX_HEADERS {
            return Err("the response's headers are too long".into());
        }
        match read()? {
            Some(bytes) => buffer.extend_from_slice(&bytes),
            None => return Err("the connection closed before the response's headers ended".into()),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut rest = buffer.split_off(header_end + 4);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let (version, status, reason) = (parts.next(), parts.next(), parts.next().unwrap_or_default());
    if !version.is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err(format!("not an HTTP response: {status_line:?}"));
    }
    let status = status
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("a bad status line: {status_line:?}"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let mut response = Response {
        status,
        // The server's words: printable ASCII only, so a terminal can show
        // them safely.
        reason: reason
            .chars()
            .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
            .collect(),
        headers,
        body: Vec::new(),
        truncated: false,
    };
    let chunked = response
        .header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let length = match response.header("content-length") {
        Some(length) if !chunked => Some(
            length
                .parse::<usize>()
                .map_err(|_| format!("a bad Content-Length: {length:?}"))?,
        ),
        _ => None,
    };
    let mut body = Vec::new();
    // Whether the body is all there.
    let complete = |body: &[u8]| -> Result<bool, String> {
        Ok(if chunked {
            dechunk(body)?.1
        } else {
            length.is_some_and(|length| body.len() >= length)
        })
    };
    body.append(&mut rest);
    let mut ended = false;
    let mut truncated = false;
    while !complete(&body)? && body.len() <= max_body + MAX_HEADERS {
        match read()? {
            Some(bytes) => body.extend_from_slice(&bytes),
            None => {
                ended = true;
                break;
            }
        }
    }
    let body = if chunked {
        match dechunk(&body)? {
            (body, true) => body,
            // Cut short at the caller's limit: the chunks so far.
            (decoded, false) if body.len() > max_body => {
                truncated = true;
                decoded
            }
            (_, false) => return Err("the connection closed in the middle of the body".into()),
        }
    } else {
        if let Some(length) = length
            && body.len() < length
            && ended
        {
            return Err("the connection closed in the middle of the body".into());
        }
        body
    };
    response.truncated = truncated || body.len() > max_body || !complete_or_known(chunked, length, ended);
    response.body = body;
    response.body.truncate(max_body);
    Ok(response)
}

/// Whether a body with no length and no chunks was read to its end.
fn complete_or_known(chunked: bool, length: Option<usize>, ended: bool) -> bool {
    chunked || length.is_some() || ended
}

/// The body in `bytes`, chunked (RFC 9112, section 7.1): the chunks that
/// are all there, and whether the body is complete.
fn dechunk(mut bytes: &[u8]) -> Result<(Vec<u8>, bool), String> {
    let mut body = Vec::new();
    loop {
        let Some(line_end) = bytes.windows(2).position(|w| w == b"\r\n") else {
            return Ok((body, false));
        };
        let line = std::str::from_utf8(&bytes[..line_end]).map_err(|_| "a bad chunk size")?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| format!("a bad chunk size: {size:?}"))?;
        bytes = &bytes[line_end + 2..];
        if size == 0 {
            return Ok((body, true));
        }
        let Some(with_end) = size.checked_add(2) else {
            return Err(format!("a chunk too big: {size}"));
        };
        if bytes.len() < with_end {
            return Ok((body, false));
        }
        body.extend_from_slice(&bytes[..size]);
        bytes = &bytes[size + 2..];
    }
}

/// `body` as lines of text for a terminal: at most `max_lines` lines of at
/// most `width` characters, with anything that is not printable ASCII
/// shown as `?` (tabs as spaces). And how many lines were left out.
pub fn text_lines(body: &[u8], max_lines: usize, width: usize) -> (Vec<String>, usize) {
    let text = String::from_utf8_lossy(body);
    let all: Vec<&str> = text.lines().collect();
    let lines = all
        .iter()
        .take(max_lines)
        .map(|line| {
            line.chars()
                .map(|c| match c {
                    '\t' => ' ',
                    ' '..='~' => c,
                    _ => '?',
                })
                .take(width)
                .collect()
        })
        .collect();
    (lines, all.len().saturating_sub(max_lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_come_apart() {
        assert_eq!(
            Url::parse("https://Example.com").unwrap(),
            Url {
                host: "example.com".into(),
                port: 443,
                path: "/".into()
            }
        );
        let url = Url::parse("https://squire.test:8443/a/b?c=d#frag").unwrap();
        assert_eq!(
            (url.host.as_str(), url.port, url.path.as_str()),
            ("squire.test", 8443, "/a/b?c=d")
        );
        assert_eq!(Url::parse("https://h?q").unwrap().path, "/?q");
        for bad in [
            "http://example.com",
            "example.com",
            "https://",
            "https://u@h/",
            "https://h:x/",
            "https://h/a b",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn requests_name_the_host() {
        let request = Url::parse("https://squire.test:8443/hello").unwrap().request();
        assert_eq!(
            String::from_utf8(request).unwrap(),
            "GET /hello HTTP/1.1\r\nHost: squire.test:8443\r\nUser-Agent: Squire\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        let request = Url::parse("https://example.com/").unwrap().request();
        assert!(
            String::from_utf8(request)
                .unwrap()
                .contains("Host: example.com\r\n")
        );
    }

    #[test]
    fn posts_carry_their_body_and_its_length() {
        let url = Url::parse("https://squire.test:8443/contacts").unwrap();
        let request = url.post("text/plain", b"Ada <ada@example.com>\n").unwrap();
        assert_eq!(
            String::from_utf8(request).unwrap(),
            "POST /contacts HTTP/1.1\r\nHost: squire.test:8443\r\nUser-Agent: Squire\r\nAccept: */*\r\n\
             Content-Type: text/plain\r\nContent-Length: 22\r\nConnection: close\r\n\r\n\
             Ada <ada@example.com>\n"
        );
        assert!(url.post("text/plain\r\nX: y", b"").is_err());
    }

    /// A reader that hands out `chunks` one at a time, then the end.
    fn reader(chunks: &[&str]) -> impl FnMut() -> Result<Option<Vec<u8>>, String> {
        let mut chunks: Vec<Vec<u8>> = chunks.iter().rev().map(|c| c.as_bytes().to_vec()).collect();
        move || Ok(chunks.pop())
    }

    #[test]
    fn a_response_with_a_length_stops_there() {
        let mut read = reader(&[
            "HTTP/1.1 200 OK\r\nContent-Le",
            "ngth: 5\r\nX-A: b\r\n\r\nhel",
            "lo",
        ]);
        let response = read_response(&mut read, 1000).unwrap();
        assert_eq!((response.status, response.reason.as_str()), (200, "OK"));
        assert_eq!(response.header("x-a"), Some("b"));
        assert_eq!(response.body, b"hello");
        assert!(!response.truncated);
        // It did not wait for the end of the stream.
        assert_eq!(read().unwrap(), None);
    }

    #[test]
    fn chunked_bodies_are_put_together() {
        let response = read_response(
            reader(&[
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel",
                "lo\r\n6;x=y\r\n world\r\n0\r\n\r\n",
            ]),
            1000,
        )
        .unwrap();
        assert_eq!(response.body, b"hello world");
    }

    #[test]
    fn bodies_without_a_length_end_with_the_stream() {
        let response = read_response(reader(&["HTTP/1.0 404 Not Found\r\n\r\nnope", "!"]), 1000).unwrap();
        assert_eq!((response.status, response.body.as_slice()), (404, &b"nope!"[..]));
    }

    #[test]
    fn long_bodies_are_cut() {
        let response = read_response(
            reader(&["HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789"]),
            4,
        )
        .unwrap();
        assert_eq!(response.body, b"0123");
        assert!(response.truncated);
    }

    #[test]
    fn long_chunked_bodies_are_cut_after_decoding() {
        let chunk = format!("10\r\n{}\r\n", "x".repeat(16));
        let mut chunks = vec!["HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_string()];
        chunks.extend(std::iter::repeat_n(chunk, 1000));
        let chunks: Vec<&str> = chunks.iter().map(String::as_str).collect();
        let response = read_response(reader(&chunks), 100).unwrap();
        assert_eq!(response.body, "x".repeat(100).as_bytes());
        assert!(response.truncated);
    }

    #[test]
    fn huge_chunk_sizes_are_errors() {
        let size = format!("{:x}", usize::MAX - 1);
        let first = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{size}\r\nX");
        assert!(read_response(reader(&[&first]), 100).is_err());
    }

    #[test]
    fn reasons_are_made_safe_for_a_terminal() {
        let response = read_response(
            reader(&["HTTP/1.1 200 \x1b]0;hi\x07\u{e9}\r\nContent-Length: 0\r\n\r\n"]),
            10,
        )
        .unwrap();
        assert_eq!(response.reason, "?]0;hi??");
    }

    #[test]
    fn broken_responses_are_errors() {
        assert!(read_response(reader(&["SSH-2.0\r\n\r\n"]), 10).is_err());
        assert!(read_response(reader(&["HTTP/1.1 200 OK\r\n"]), 10).is_err());
        assert!(
            read_response(
                reader(&["HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort"]),
                100
            )
            .is_err()
        );
        assert!(
            read_response(
                reader(&["HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab"]),
                100
            )
            .is_err()
        );
    }

    #[test]
    fn text_is_made_safe_for_a_terminal() {
        let (lines, more) = text_lines(b"a\tb\x1b[31m\r\nline 2\n\xff\nlast", 3, 6);
        assert_eq!(lines, ["a b?[3", "line 2", "?"]);
        assert_eq!(more, 1);
    }
}
