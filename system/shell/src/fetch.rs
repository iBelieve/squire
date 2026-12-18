//! The `fetch` command: GET an `https` URL through egress, and print the
//! start of the response (the network milestone).

use crate::squire::net::egress;
use squire_http::{Response, Url, read_response, text_lines};

/// What fetches a URL: egress, or something else in tests.
pub type Get = dyn FnMut(&str) -> Result<Response, String>;

/// The most bytes of a body it keeps, and the lines it prints.
const MAX_BODY: usize = 64 * 1024;
const MAX_LINES: usize = 20;
const WIDTH: usize = 100;

/// GET `url` through egress.
pub fn get(url: &str) -> Result<Response, String> {
    let url = Url::parse(url)?;
    let connection = egress::connect(&url.host, url.port)?;
    connection.write(&url.request())?;
    read_response(|| connection.read(), MAX_BODY)
}

/// The lines `fetch URL` prints.
pub fn lines(url: &str, get: &mut Get) -> Vec<String> {
    let response = match get(url) {
        Ok(response) => response,
        Err(e) => return vec![format!("fetch: {e}")],
    };
    let mut out = vec![format!(
        "{} {} ({} bytes{})",
        response.status,
        response.reason,
        response.body.len(),
        if response.truncated { ", cut short" } else { "" }
    )];
    let (lines, more) = text_lines(&response.body, MAX_LINES, WIDTH);
    out.extend(lines);
    if more > 0 {
        out.push(format!("({more} more lines)"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_prints_the_status_and_the_start_of_the_body() {
        let mut get = |url: &str| {
            assert_eq!(url, "https://example.com/");
            Ok(Response {
                status: 200,
                reason: "OK".into(),
                headers: Vec::new(),
                body: (1..=25)
                    .map(|i| format!("line {i}\n"))
                    .collect::<String>()
                    .into_bytes(),
                truncated: false,
            })
        };
        let out = lines("https://example.com/", &mut get);
        assert_eq!(out[0], "200 OK (191 bytes)");
        assert_eq!(out[1], "line 1");
        assert_eq!(out.len(), 22);
        assert_eq!(out[21], "(5 more lines)");
        let mut refuse = |_: &str| Err("not-granted.test is not granted".to_string());
        assert_eq!(
            lines("https://not-granted.test/", &mut refuse),
            ["fetch: not-granted.test is not granted"]
        );
    }
}
