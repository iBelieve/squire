//! Mozilla's root certificates, from the `webpki-roots` crate.

use crate::Authority;

/// Those whose name is `subject`.
pub fn named(subject: &[u8]) -> Vec<Authority> {
    webpki_roots::TLS_SERVER_ROOTS
        .iter()
        .filter(|root| root.subject.as_ref() == subject)
        .map(|root| Authority {
            subject: root.subject.to_vec(),
            key: root.subject_public_key_info.to_vec(),
            constraints: root.name_constraints.as_ref().map(|names| names.to_vec()),
        })
        .collect()
}
