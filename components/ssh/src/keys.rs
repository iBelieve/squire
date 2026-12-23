//! Who may log in, and who the server is: the configuration, a line each.
//!
//! ```text
//! host-key 9d61b19d...                     the server's key: 32 bytes in hex
//! ssh-ed25519 AAAAC3NzaC1... me@laptop     a key that may log in
//! ```
//!
//! The second is a line of an OpenSSH `authorized_keys` or `.pub` file.
//! Lines of such a file for other kinds of keys, or with options, let nobody
//! in, and say so in the log.

use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};
use sunset::SignKey;

const ED25519: &str = "ssh-ed25519";

pub struct Config {
    pub host: SignKey,
    pub users: Vec<UserKey>,
    /// Why some lines let nobody in.
    pub skipped: Vec<String>,
}

/// A key that may log in.
#[derive(Clone, Debug, PartialEq)]
pub struct UserKey {
    pub key: [u8; 32],
    /// What the line calls it.
    pub name: String,
}

pub fn parse(text: &str) -> Result<Config, String> {
    let mut host = None;
    let mut users = Vec::new();
    let mut skipped = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(hex) = line.strip_prefix("host-key ") {
            // The error does not quote it: it is a secret.
            let seed = from_hex(hex.trim()).ok_or(format!("line {}: a host key is 64 hex digits", i + 1))?;
            if host.replace(seed).is_some() {
                return Err(format!("line {}: a second host key", i + 1));
            }
            continue;
        }
        match user_key(line) {
            Ok(user) => users.push(user),
            Err(why) => skipped.push(format!("line {}: {why}", i + 1)),
        }
    }
    let host = host.ok_or("there is no host-key line")?;
    Ok(Config {
        host: SignKey::Ed25519(SigningKey::from_bytes(&host)),
        users,
        skipped,
    })
}

/// The key on a line of an `authorized_keys` file.
fn user_key(line: &str) -> Result<UserKey, String> {
    let (kind, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if kind != ED25519 {
        return Err(format!(
            "it does not start with {ED25519}, the only kind of key that can log in"
        ));
    }
    let rest = rest.trim_start();
    let (base64, name) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let blob = from_base64(base64).ok_or("the key is not base64")?;
    let key = blob
        .strip_prefix(&blob_start()[..])
        .and_then(|key| key.try_into().ok())
        .ok_or("the key is not a whole ed25519 key")?;
    let name = match name.trim() {
        "" => fingerprint(&key),
        name => name.chars().filter(|c| !c.is_control()).take(64).collect(),
    };
    Ok(UserKey { key, name })
}

/// What an ed25519 key's blob starts with: its kind, and the key's length.
fn blob_start() -> Vec<u8> {
    let mut blob = Vec::new();
    blob.extend((ED25519.len() as u32).to_be_bytes());
    blob.extend(ED25519.as_bytes());
    blob.extend(32u32.to_be_bytes());
    blob
}

/// A key's fingerprint, as OpenSSH shows it.
pub fn fingerprint(key: &[u8; 32]) -> String {
    let mut blob = blob_start();
    blob.extend(key);
    format!("SHA256:{}", to_base64(&Sha256::digest(&blob)))
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    let digits: Vec<u8> = text
        .chars()
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect::<Option<_>>()?;
    let bytes: Vec<u8> = digits.chunks(2).map(|d| d[0] << 4 | d[d.len() - 1]).collect();
    (digits.len() == 64).then(|| bytes.try_into().ok())?
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn from_base64(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let (mut bits, mut count) = (0u32, 0);
    for c in text.trim_end_matches('=').bytes() {
        bits = bits << 6 | BASE64.iter().position(|&b| b == c)? as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(bytes)
}

/// Without the `=` at the end, as in a fingerprint.
fn to_base64(bytes: &[u8]) -> String {
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let at = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let bits = at(0) << 16 | at(1) << 8 | at(2);
        for i in 0..=chunk.len() {
            text.push(BASE64[(bits >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "host-key 000102030405060708090a0b0c0d0e0f101112131415161718191A1B1C1D1E1F\n";
    /// Made with `ssh-keygen -t ed25519`, which gave the fingerprint too.
    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDLWxEZjeBDD88+BI079cDcocDwEsy9ed2s31qYIzdol";
    const FINGERPRINT: &str = "SHA256:70md6z62W3QpHSlXez6lUoQ4NOY8Xh4qJvL6k5qNRA4";

    fn skipped(line: &str) -> String {
        let config = parse(&format!("{HOST}{line}\n")).unwrap();
        assert_eq!(config.users, []);
        config.skipped.join("; ")
    }

    #[test]
    fn keys_of_openssh_s_files_may_log_in() {
        let config = parse(&format!("# keys\n{HOST}\n{KEY} me@laptop two\n{KEY}\n")).unwrap();
        assert_eq!(config.skipped, [""; 0]);
        let [named, plain] = config.users.as_slice() else {
            panic!("{:?}", config.users)
        };
        assert_eq!(named.name, "me@laptop two");
        assert_eq!(plain.name, FINGERPRINT);
        assert_eq!(fingerprint(&named.key), FINGERPRINT);
        let SignKey::Ed25519(host) = &config.host else {
            panic!()
        };
        assert_eq!(host.to_bytes(), std::array::from_fn(|i| i as u8));
    }

    #[test]
    fn other_lines_let_nobody_in() {
        let kind = "line 2: it does not start with ssh-ed25519, the only kind of key that can log in";
        assert_eq!(skipped("ssh-rsa AAAA me"), kind);
        // Options limit what a key may do, so it is not let in without them.
        assert_eq!(skipped(&format!("restrict {KEY}")), kind);
        assert_eq!(
            skipped("ssh-ed25519"),
            "line 2: the key is not a whole ed25519 key"
        );
        assert_eq!(skipped("ssh-ed25519 !!"), "line 2: the key is not base64");
        let cut = &KEY[..KEY.len() - 4];
        assert_eq!(skipped(cut), "line 2: the key is not a whole ed25519 key");
    }

    #[test]
    fn there_is_one_host_key() {
        let error = |text: &str| parse(text).err().unwrap();
        assert_eq!(error(KEY), "there is no host-key line");
        assert_eq!(error(&format!("{HOST}{HOST}")), "line 2: a second host key");
        for bad in ["host-key 12", "host-key zz", &HOST[..HOST.len() - 2]] {
            assert_eq!(error(bad), "line 1: a host key is 64 hex digits");
        }
    }
}
