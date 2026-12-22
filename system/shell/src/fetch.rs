//! The `fetch` command: GET an `https` URL, and print the start of the
//! response (the network milestone).

use crate::squire::net::http::Response;

/// What fetches a URL: `http::get`, or something else in tests.
pub type Get = dyn FnMut(&str) -> Result<Response, String>;

/// The lines it prints, and how much of each.
const MAX_LINES: usize = 20;
const WIDTH: usize = 100;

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

/// `body` as lines of text for a terminal: at most `max_lines` lines of at
/// most `width` characters, with anything that is not printable ASCII
/// shown as `?` (tabs as spaces). And how many lines were left out.
fn text_lines(body: &[u8], max_lines: usize, width: usize) -> (Vec<String>, usize) {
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

    #[test]
    fn text_is_made_safe_for_a_terminal() {
        let (lines, more) = text_lines(b"a\tb\x1b[31m\r\nline 2\n\xff\nlast", 3, 6);
        assert_eq!(lines, ["a b?[3", "line 2", "?"]);
        assert_eq!(more, 1);
    }
}
