//! Optional HTTP Basic authentication for the management API and WebUI.
//!
//! Enabled solely through the `ATOMDNS_WEB_USER` and `ATOMDNS_WEB_PASS`
//! environment variables. When neither is set, authentication is off; when
//! either is set, both must be valid non-empty strings or startup fails closed.

use std::env::VarError;
use std::fmt;
use std::sync::Arc;

pub(crate) const USER_ENV: &str = "ATOMDNS_WEB_USER";
pub(crate) const PASS_ENV: &str = "ATOMDNS_WEB_PASS";

/// Pre-encoded HTTP Basic credential checked against incoming `Authorization`
/// headers in constant time.
#[derive(Clone)]
pub(crate) struct WebAuth {
    /// Standard Base64 encoding of `<user>:<pass>`.
    token: Arc<String>,
    /// Per-process HMAC key + tag so comparison is constant-time and hides
    /// credential length without relying on deprecated helpers.
    verify_key: Arc<ring::hmac::Key>,
    verify_tag: ring::hmac::Tag,
}

impl fmt::Debug for WebAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebAuth")
            .field("configured", &true)
            .finish()
    }
}

impl WebAuth {
    /// Loads optional Basic credentials from `ATOMDNS_WEB_USER` and
    /// `ATOMDNS_WEB_PASS`.
    ///
    /// Returns `Ok(None)` when neither variable is present. Partial, empty, or
    /// malformed configurations return `Err` so the server never silently
    /// starts unauthenticated.
    pub(crate) fn from_env() -> Result<Option<Self>, String> {
        let user = read_env(USER_ENV)?;
        let pass = read_env(PASS_ENV)?;
        Self::from_pair(user, pass)
    }

    pub(crate) fn from_pair(
        user: Option<String>,
        pass: Option<String>,
    ) -> Result<Option<Self>, String> {
        match (user, pass) {
            (None, None) => Ok(None),
            (Some(_), None) | (None, Some(_)) => Err(format!(
                "both {USER_ENV} and {PASS_ENV} must be set to enable WebUI authentication"
            )),
            (Some(user), Some(pass)) => Self::new(&user, &pass).map(Some),
        }
    }

    pub(crate) fn new(user: &str, pass: &str) -> Result<Self, String> {
        if user.is_empty() || pass.is_empty() {
            return Err(format!("{USER_ENV} and {PASS_ENV} must not be empty"));
        }
        if user.contains(':') {
            return Err(format!("{USER_ENV} must not contain ':'"));
        }
        if user.contains(['\r', '\n']) || pass.contains(['\r', '\n']) {
            return Err(format!(
                "{USER_ENV} and {PASS_ENV} must not contain CR or LF"
            ));
        }
        let raw = format!("{user}:{pass}");
        let token = encode_base64(raw.as_bytes());
        let rng = ring::rand::SystemRandom::new();
        let verify_key = ring::hmac::Key::generate(ring::hmac::HMAC_SHA256, &rng)
            .map_err(|_| "failed to initialize WebUI authentication key".to_owned())?;
        let verify_tag = ring::hmac::sign(&verify_key, token.as_bytes());
        Ok(Self {
            token: Arc::new(token),
            verify_key: Arc::new(verify_key),
            verify_tag,
        })
    }

    /// Returns true when `header` is a valid HTTP Basic `Authorization` value
    /// matching the configured credentials.
    pub(crate) fn authorize(&self, header: Option<&str>) -> bool {
        let Some(header) = header else {
            return false;
        };
        let Some((scheme, rest)) = header
            .trim()
            .split_once(|ch: char| ch.is_ascii_whitespace())
        else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("basic") {
            return false;
        }
        let token = rest.trim();
        ring::hmac::verify(&self.verify_key, token.as_bytes(), self.verify_tag.as_ref()).is_ok()
    }

    /// The full `Authorization` header value (`Basic <base64>`) for internal
    /// loopback probes such as the update guard's health check.
    pub(crate) fn authorization_header(&self) -> String {
        format!("Basic {}", self.token)
    }
}

fn read_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(format!("{name} must be valid UTF-8")),
    }
}

/// Standard RFC 4648 Base64 encoding (with `=` padding).
fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        output.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        output.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            output.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_when_neither_variable_is_present() {
        assert!(WebAuth::from_pair(None, None).unwrap().is_none());
    }

    #[test]
    fn rejects_partial_empty_or_malformed_credentials() {
        assert!(WebAuth::from_pair(Some("admin".into()), None).is_err());
        assert!(WebAuth::from_pair(None, Some("secret".into())).is_err());
        assert!(WebAuth::from_pair(Some(String::new()), Some("secret".into())).is_err());
        assert!(WebAuth::from_pair(Some("admin".into()), Some(String::new())).is_err());
        assert!(WebAuth::from_pair(Some("a:b".into()), Some("secret".into())).is_err());
        assert!(WebAuth::from_pair(Some("admin\r\n".into()), Some("secret".into())).is_err());
        assert!(WebAuth::from_pair(Some("admin".into()), Some("sec\nret".into())).is_err());
    }

    #[test]
    fn encodes_and_verifies_basic_credentials_including_utf8_and_colons_in_password() {
        let auth = WebAuth::new("Aladdin", "open:sesame-密码").unwrap();
        let header = auth.authorization_header();
        assert!(header.starts_with("Basic "));
        assert!(auth.authorize(Some(&header)));
        assert!(auth.authorize(Some(&format!(
            "  basic   {}  ",
            header.strip_prefix("Basic ").unwrap()
        ))));
        assert!(!auth.authorize(None));
        assert!(!auth.authorize(Some("")));
        assert!(!auth.authorize(Some("Bearer something")));
        assert!(!auth.authorize(Some("Basic wrong")));
        assert!(!format!("{auth:?}").contains("Aladdin"));
        assert!(!format!("{auth:?}").contains("sesame"));
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(
            encode_base64(b"Aladdin:open sesame"),
            "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
    }
}
