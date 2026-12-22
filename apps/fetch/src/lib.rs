//! fetch: GET an `https` URL through egress and print the response (the
//! network milestone).
//!
//! A console app: all it can reach of the network is egress
//! (`squire:net/egress`, `system/net.sq`), which init's graph links it to, and
//! through egress only the hosts that egress instance was granted. It
//! never sees an address, a socket or a key.
//!
//!     run fetch https://example.com/

wit_bindgen::generate!({
    inline: "
        package squire:fetch;

        world fetch {
          include squire:console/app@0.1.0;
          import squire:net/egress@0.1.0;
        }
    ",
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/gen/squire-random.wit",
        "../../wit/gen/squire-net.wit",
    ],
    world: "squire:fetch/fetch",
    generate_all,
    // `run` is async in WIT; fetch waits only through egress, whose
    // functions are not async.
    sync: ["export:run"],
});

use squire::console::console::print;
use squire::net::egress;
use squire_http::{Url, read_response, text_lines};

/// The most bytes of a body it keeps, and the lines it prints.
const MAX_BODY: usize = 64 * 1024;
const MAX_LINES: usize = 40;
const WIDTH: usize = 120;

struct Fetch;

impl Guest for Fetch {
    fn run(args: Vec<String>) -> Result<(), String> {
        let [_, url] = args.as_slice() else {
            return Err("usage: fetch URL".into());
        };
        let url = Url::parse(url)?;
        let connection = egress::connect(&url.host, url.port)?;
        connection.write(&url.request())?;
        let response = read_response(|| connection.read(), MAX_BODY)?;
        print(&format!(
            "{} {} ({} bytes{})",
            response.status,
            response.reason,
            response.body.len(),
            if response.truncated { ", cut short" } else { "" }
        ));
        let (lines, more) = text_lines(&response.body, MAX_LINES, WIDTH);
        for line in lines {
            print(&line);
        }
        if more > 0 {
            print(&format!("({more} more lines)"));
        }
        Ok(())
    }
}

export!(Fetch);
