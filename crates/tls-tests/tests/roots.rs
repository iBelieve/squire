//! Mozilla's roots, which egress has in `components/egress/roots.der`: those of
//! the `webpki-roots` crate. After an update of that,
//! `SQUIRE_UPDATE_ROOTS=1 cargo test -p squire-tls-tests --test roots` writes the
//! file again.

use std::path::Path;

/// A value in DER.
fn value(tag: u8, contents: &[u8]) -> Vec<u8> {
    let mut der = vec![tag];
    match contents.len() {
        size @ 0..0x80 => der.push(size as u8),
        size @ 0x80..0x100 => der.extend([0x81, size as u8]),
        size => {
            der.push(0x82);
            der.extend(u16::try_from(size).unwrap().to_be_bytes());
        }
    }
    der.extend(contents);
    der
}

#[test]
fn egress_has_mozilla_s_roots() {
    const SEQUENCE: u8 = 0x30;
    const LIMITS: u8 = 0xa0;
    let mut wanted = Vec::new();
    for root in webpki_roots::TLS_SERVER_ROOTS {
        let mut parts = value(SEQUENCE, &root.subject);
        parts.extend(value(SEQUENCE, &root.subject_public_key_info));
        if let Some(names) = &root.name_constraints {
            parts.extend(value(LIMITS, names));
        }
        wanted.extend(value(SEQUENCE, &parts));
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../components/egress/roots.der");
    if std::env::var_os("SQUIRE_UPDATE_ROOTS").is_some() {
        std::fs::write(&path, &wanted).unwrap();
    }
    assert!(
        std::fs::read(&path).unwrap() == wanted,
        "roots.der is not what webpki-roots has: update it with SQUIRE_UPDATE_ROOTS=1"
    );
}
