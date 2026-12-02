//! Moving from the Python M3Usort: read its `config.py` for the setup wizard.
//!
//! - Single values (`name = "value"`) next to the lists that `pyimport` reads.
//! - Fields Python encrypted (`enc:…`): Fernet with the key
//!   `urlsafe_b64(sha256(SECRET_KEY))`, as in the Python `_get_fernet()`.
//! - Werkzeug password hashes (`scrypt:…`, `pbkdf2:sha256:…`), so the admin and
//!   playlist passwords carry over; `auth` converts them to Argon2 on first use.
//!
//! Only reads: the Python files are never changed.

use aes::Aes128;
use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

const ENC_PREFIX: &str = "enc:";

/// `name = "value"` at the start of a line (the format Python writes). Quoted
/// strings with escapes, or a bare value up to the end of the line.
pub fn scalar(src: &str, name: &str) -> Option<String> {
    for line_start in std::iter::once(0).chain(src.match_indices('\n').map(|(i, _)| i + 1)) {
        let rest = &src[line_start..];
        let Some(after) = rest.strip_prefix(name) else {
            continue;
        };
        let after_trim = after.trim_start_matches([' ', '\t']);
        let Some(value) = after_trim.strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start_matches([' ', '\t']);
        let start = src.len() - value.len();
        return match value.chars().next() {
            Some('"') | Some('\'') => crate::pyimport::string(src, start).map(|(s, _)| s),
            _ => Some(value.lines().next().unwrap_or("").trim().to_string()),
        };
    }
    None
}

pub fn is_encrypted(value: &str) -> bool {
    value.starts_with(ENC_PREFIX)
}

#[derive(Debug, PartialEq, Eq)]
pub enum FernetError {
    /// Not a Fernet token at all (damaged or not from M3Usort).
    Malformed,
    /// The SECRET_KEY doesn't match the one the value was encrypted with.
    WrongKey,
}

/// Decrypt one `enc:` value from config.py with the Python SECRET_KEY.
pub fn fernet_decrypt(value: &str, secret_key: &str) -> Result<String, FernetError> {
    let token = value.strip_prefix(ENC_PREFIX).unwrap_or(value).trim();
    let data = URL_SAFE
        .decode(token)
        .or_else(|_| URL_SAFE_NO_PAD.decode(token.trim_end_matches('=')))
        .map_err(|_| FernetError::Malformed)?;
    // version (1) | timestamp (8) | IV (16) | ciphertext (n*16) | HMAC (32)
    if data.len() < 1 + 8 + 16 + 16 + 32 || data[0] != 0x80 || (data.len() - 57) % 16 != 0 {
        return Err(FernetError::Malformed);
    }
    let key = Sha256::digest(secret_key.as_bytes());
    let (signing, encryption) = key.split_at(16);
    let (signed, tag) = data.split_at(data.len() - 32);
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(signing).expect("any key length");
    mac.update(signed);
    mac.verify_slice(tag).map_err(|_| FernetError::WrongKey)?;
    let iv = &data[9..25];
    let ciphertext = &data[25..data.len() - 32];
    let mut buf = ciphertext.to_vec();
    let plain = cbc::Decryptor::<Aes128>::new_from_slices(encryption, iv)
        .map_err(|_| FernetError::Malformed)?
        .decrypt_padded::<Pkcs7>(&mut buf)
        .map_err(|_| FernetError::Malformed)?;
    String::from_utf8(plain.to_vec()).map_err(|_| FernetError::Malformed)
}

/// Werkzeug hash (`scrypt:…` or `pbkdf2:…`) rather than our Argon2 PHC string.
pub fn is_werkzeug_hash(hash: &str) -> bool {
    hash.starts_with("scrypt:") || hash.starts_with("pbkdf2:")
}

/// Check a password against a Werkzeug hash, as `check_password_hash` does.
/// Unknown variants never match.
pub fn werkzeug_verify(password: &str, hash: &str) -> bool {
    let mut parts = hash.splitn(3, '$');
    let (Some(method), Some(salt), Some(expected_hex)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Ok(expected) = hex::decode(expected_hex) else {
        return false;
    };
    let args: Vec<&str> = method.split(':').collect();
    let got = match args.as_slice() {
        // scrypt:N:r:p — hashlib.scrypt(..., dklen=64)
        ["scrypt", n, r, p] => {
            let (Ok(n), Ok(r), Ok(p)) = (n.parse::<u64>(), r.parse::<u32>(), p.parse::<u32>())
            else {
                return false;
            };
            if !n.is_power_of_two() || n < 2 || expected.len() != 64 {
                return false;
            }
            let Ok(params) = scrypt::Params::new(n.trailing_zeros() as u8, r, p) else {
                return false;
            };
            let mut out = [0u8; 64];
            if scrypt::scrypt(password.as_bytes(), salt.as_bytes(), &params, &mut out).is_err() {
                return false;
            }
            out.to_vec()
        }
        // pbkdf2:sha256:iterations — hashlib.pbkdf2_hmac, dklen = digest size
        ["pbkdf2", "sha256", iterations] => {
            let Ok(iterations) = iterations.parse::<u32>() else {
                return false;
            };
            if iterations == 0 || expected.len() != 32 {
                return false;
            }
            let mut out = [0u8; 32];
            pbkdf2::pbkdf2_hmac::<Sha256>(
                password.as_bytes(),
                salt.as_bytes(),
                iterations,
                &mut out,
            );
            out.to_vec()
        }
        _ => return false,
    };
    got.len() == expected.len()
        && got
            .iter()
            .zip(&expected)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// Provider server, username and password from the Python `url`
/// (`http://host:port/get.php?username=…&password=…&type=m3u_plus…`).
pub fn split_provider_url(url: &str) -> Option<(String, String, String)> {
    let u = url::Url::parse(url.trim()).ok()?;
    let mut user = None;
    let mut pass = None;
    for (k, v) in u.query_pairs() {
        match k.as_ref() {
            "username" => user = Some(v.into_owned()),
            "password" => pass = Some(v.into_owned()),
            _ => {}
        }
    }
    let host = u.host_str()?;
    let server = match u.port() {
        Some(p) => format!("{}://{host}:{p}", u.scheme()),
        None => format!("{}://{host}", u.scheme()),
    };
    Some((server, user?, pass?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made with the real Python libraries (cryptography's Fernet, Werkzeug 3):
    /// tests/data/python_vectors.json and python_config.py.
    fn vectors() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/data/python_vectors.json")).unwrap()
    }

    #[test]
    fn fernet_matches_python() {
        let v = vectors();
        let secret = v["secret"].as_str().unwrap();
        for (enc, plain) in [
            ("url_enc", "url_plain"),
            ("jelly_enc", "jelly_plain"),
            ("tmdb_enc", "tmdb_plain"),
            ("smb_enc", "smb_plain"),
        ] {
            assert_eq!(
                fernet_decrypt(v[enc].as_str().unwrap(), secret).unwrap(),
                v[plain].as_str().unwrap()
            );
        }
        assert_eq!(
            fernet_decrypt(v["url_enc"].as_str().unwrap(), "ChangeMe!"),
            Err(FernetError::WrongKey)
        );
        assert_eq!(
            fernet_decrypt("enc:not-a-token", secret),
            Err(FernetError::Malformed)
        );
    }

    #[test]
    fn werkzeug_matches_python() {
        let v = vectors();
        let s = |k: &str| v[k].as_str().unwrap().to_string();
        assert!(is_werkzeug_hash(&s("admin_scrypt")));
        assert!(werkzeug_verify("AdminPass1!", &s("admin_scrypt")));
        assert!(!werkzeug_verify("adminpass1!", &s("admin_scrypt")));
        assert!(werkzeug_verify("Playlist2", &s("playlist_scrypt")));
        assert!(werkzeug_verify("AdminPass1!", &s("admin_pbkdf2")));
        assert!(!werkzeug_verify("wrong", &s("admin_pbkdf2")));
        assert!(werkzeug_verify("wachtwoord-é€", &s("unicode_scrypt")));
        assert!(!werkzeug_verify("x", "md5$abc$def"));
        assert!(!werkzeug_verify("x", "scrypt:3:8:1$a$00"));
    }

    #[test]
    fn reads_scalars_and_url() {
        let src = include_str!("../tests/data/python_config.py");
        assert_eq!(scalar(src, "output").as_deref(), Some("sorted.m3u"));
        assert_eq!(scalar(src, "scan_interval").as_deref(), Some("2"));
        assert_eq!(scalar(src, "smb_path").as_deref(), Some(""));
        assert_eq!(scalar(src, "nope"), None);
        // "url" must not match "jellyfin_url" (only at a line start).
        let url = scalar(src, "url").unwrap();
        assert!(is_encrypted(&url));
        assert_eq!(
            scalar("x = 5\nport_number = 5050\n", "port_number").as_deref(),
            Some("5050")
        );
        let plain = fernet_decrypt(&url, vectors()["secret"].as_str().unwrap()).unwrap();
        let (server, user, pass) = split_provider_url(&plain).unwrap();
        assert_eq!(server, "http://127.0.0.1:5098");
        assert_eq!(user, "user1");
        assert_eq!(pass, "p@ss&w0rd");
    }
}
