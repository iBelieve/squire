//! contacts: the user's contacts, which it can show and store, but not
//! send anywhere the user did not grant (the taint and grants milestone).
//!
//! A console app in the `squire:contacts/app` world (`wit/contacts.wit`).
//! The store gives it the folder `Contacts` that the user granted it
//! (`squire:storage/granted`); each contact is a file there, named after
//! the contact, holding `Name <address>`. The folder is labeled
//! `user:contacts`, so the files made in it are too, and reading them
//! taints the app: from then on egress refuses to send for it, unless the
//! user granted that label to the host.
//!
//!     run contacts add NAME ADDRESS   store a contact
//!     run contacts list               show them
//!     run contacts send URL           POST them all to an https:// URL

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/virtio.wit",
        "../../wit/random.wit",
        "../../wit/block.wit",
        "../../wit/taint.wit",
        "../../wit/storage.wit",
        "../../wit/net.wit",
        "../../wit/contacts.wit",
    ],
    world: "squire:contacts/app",
    generate_all,
    // `run` is async in WIT; contacts waits only through the store and
    // egress, whose functions are not async.
    sync: ["export:run"],
});

use squire::console::console::print;
use squire::net::egress;
use squire::storage::files::{Folder, Kind};
use squire::storage::granted;
use squire_http::{Url, read_response};

/// The folder it asks the store for.
const FOLDER: &str = "Contacts";

/// The most bytes of a reply it reads.
const MAX_REPLY: usize = 4096;

struct Contacts;

impl Guest for Contacts {
    fn run(args: Vec<String>) -> Result<(), String> {
        let args: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
        match args.as_slice() {
            ["add", name, address] => add(name, address),
            ["list"] => list(),
            ["send", url] => send(url),
            _ => Err("usage: contacts add NAME ADDRESS | list | send URL".into()),
        }
    }
}

export!(Contacts);

fn folder() -> Result<Folder, String> {
    granted::open(FOLDER)
}

/// Store a contact. Writing reads nothing, so it taints nothing.
fn add(name: &str, address: &str) -> Result<(), String> {
    if name.contains('/') || address.contains(['\n', '\r']) {
        return Err("a name has no / and an address no line breaks".into());
    }
    let file = folder()?.open_file(name, true)?;
    file.write(format!("{name} <{address}>").as_bytes())?;
    print(&format!("stored {name}"));
    Ok(())
}

/// Every contact, one per line. Reading them taints it.
fn all() -> Result<Vec<String>, String> {
    let folder = folder()?;
    let mut lines = Vec::new();
    for entry in folder.entries()? {
        if let Kind::File(_) = entry.kind {
            let data = folder.open_file(&entry.name, false)?.read()?;
            lines.push(String::from_utf8_lossy(&data).into_owned());
        }
    }
    Ok(lines)
}

fn list() -> Result<(), String> {
    let lines = all()?;
    for line in &lines {
        print(line);
    }
    print(&format!("{} contacts", lines.len()));
    Ok(())
}

/// POST every contact to `url`, through egress.
fn send(url: &str) -> Result<(), String> {
    let url = Url::parse(url)?;
    let mut body = all()?.join("\n");
    body.push('\n');
    let connection = egress::connect(&url.host, url.port)?;
    connection.write(&url.post("text/plain", body.as_bytes())?)?;
    let reply = read_response(|| connection.read(), MAX_REPLY)?;
    if !(200..300).contains(&reply.status) {
        return Err(format!("{} answered {} {}", url.host, reply.status, reply.reason));
    }
    print(&format!("sent {} bytes of contacts to {}", body.len(), url.host));
    Ok(())
}
