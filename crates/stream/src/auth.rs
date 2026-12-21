//! RTSP authentication: HTTP Basic and Digest (MD5), as cameras use them.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use md5::{Digest, Md5};

use crate::Credentials;

/// What the camera asked for in a `WWW-Authenticate` header.
#[derive(Debug)]
enum Challenge {
    Basic,
    Digest {
        realm: String,
        nonce: String,
        opaque: Option<String>,
        /// Whether the camera accepts `qop=auth`.
        qop_auth: bool,
    },
}

/// Answers a camera's challenge on every request that follows it.
#[derive(Debug)]
pub(crate) struct Authenticator {
    credentials: Credentials,
    challenge: Challenge,
    nonce_count: u32,
}

impl Authenticator {
    /// Picks the strongest scheme out of the `WWW-Authenticate` header values
    /// of a 401 response. Returns `None` when none is supported.
    pub(crate) fn from_challenges<'a>(
        credentials: Credentials,
        headers: impl IntoIterator<Item = &'a str>,
    ) -> Option<Self> {
        let mut basic = false;
        let mut digest = None;
        let mut offered_digest = false;
        for header in headers {
            let (scheme, rest) = header.trim().split_once(' ').unwrap_or((header.trim(), ""));
            if scheme.eq_ignore_ascii_case("digest") {
                offered_digest = true;
                digest = digest.or_else(|| parse_digest(rest));
            } else if scheme.eq_ignore_ascii_case("basic") {
                basic = true;
            }
        }
        // A camera that offers Digest in a form this cannot answer is not
        // given the password in the clear instead.
        let challenge = digest.or((basic && !offered_digest).then_some(Challenge::Basic))?;
        Some(Self {
            credentials,
            challenge,
            nonce_count: 0,
        })
    }

    /// The `Authorization` header value for a request.
    pub(crate) fn authorize(&mut self, method: &str, uri: &str) -> String {
        match &self.challenge {
            Challenge::Basic => {
                let user = format!(
                    "{}:{}",
                    self.credentials.username, self.credentials.password
                );
                format!("Basic {}", STANDARD.encode(user))
            }
            Challenge::Digest {
                realm,
                nonce,
                opaque,
                qop_auth,
            } => {
                let username = &self.credentials.username;
                let ha1 = md5_hex(&format!("{username}:{realm}:{}", self.credentials.password));
                let ha2 = md5_hex(&format!("{method}:{uri}"));
                let mut header = format!(
                    "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\"",
                    escape(username),
                    escape(realm),
                    escape(nonce),
                    escape(uri)
                );
                if *qop_auth {
                    self.nonce_count += 1;
                    let count = format!("{:08x}", self.nonce_count);
                    let cnonce = cnonce();
                    let response = md5_hex(&format!("{ha1}:{nonce}:{count}:{cnonce}:auth:{ha2}"));
                    header.push_str(&format!(
                        ", qop=auth, nc={count}, cnonce=\"{cnonce}\", response=\"{response}\""
                    ));
                } else {
                    let response = md5_hex(&format!("{ha1}:{nonce}:{ha2}"));
                    header.push_str(&format!(", response=\"{response}\""));
                }
                if let Some(opaque) = opaque {
                    header.push_str(&format!(", opaque=\"{}\"", escape(opaque)));
                }
                header.push_str(", algorithm=MD5");
                header
            }
        }
    }
}

/// Parses the parameters of a Digest challenge. Only MD5 is supported.
fn parse_digest(parameters: &str) -> Option<Challenge> {
    let parameters = parse_parameters(parameters);
    if let Some(algorithm) = parameters.get("algorithm")
        && !algorithm.eq_ignore_ascii_case("md5")
    {
        return None;
    }
    let qop_auth = parameters.get("qop").is_some_and(|qop| {
        qop.split(',')
            .any(|q| q.trim().eq_ignore_ascii_case("auth"))
    });
    if parameters.contains_key("qop") && !qop_auth {
        return None;
    }
    Some(Challenge::Digest {
        realm: parameters.get("realm")?.clone(),
        nonce: parameters.get("nonce")?.clone(),
        opaque: parameters.get("opaque").cloned(),
        qop_auth,
    })
}

/// Splits `key=value, key="quoted, value"` pairs, with lowercase keys.
fn parse_parameters(input: &str) -> HashMap<String, String> {
    let mut parameters = HashMap::new();
    let mut rest = input.trim_start_matches([' ', ',']);
    while let Some((key, after)) = rest.split_once('=') {
        let key = key.trim().to_ascii_lowercase();
        let after = after.trim_start();
        let (value, remainder) = if let Some(quoted) = after.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = quoted.char_indices();
            let mut end = quoted.len();
            while let Some((index, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            value.push(escaped);
                        }
                    }
                    '"' => {
                        end = index + 1;
                        break;
                    }
                    _ => value.push(c),
                }
            }
            (value, &quoted[end..])
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim().to_owned(), &after[end..])
        };
        parameters.insert(key, value);
        rest = remainder.trim_start_matches([' ', ',']);
    }
    parameters
}

fn md5_hex(input: &str) -> String {
    Md5::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A client nonce. Digest only needs it to differ between requests.
fn cnonce() -> String {
    format!("{:016x}", RandomState::new().build_hasher().finish())
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials() -> Credentials {
        Credentials {
            username: "Mufasa".into(),
            password: "Circle Of Life".into(),
        }
    }

    #[test]
    fn digest_matches_the_rfc_2617_example_without_qop() {
        // RFC 2069 section 2.4's example, adapted to the RTSP method.
        let mut auth = Authenticator::from_challenges(
            credentials(),
            [r#"Digest realm="testrealm@host.com", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093""#],
        )
        .unwrap();
        let header = auth.authorize("DESCRIBE", "rtsp://host/stream");
        let ha1 = md5_hex("Mufasa:testrealm@host.com:Circle Of Life");
        let ha2 = md5_hex("DESCRIBE:rtsp://host/stream");
        let response = md5_hex(&format!("{ha1}:dcd98b7102dd2f0e8b11d0f600bfb0c093:{ha2}"));
        assert!(header.contains(&format!("response=\"{response}\"")));
        assert!(!header.contains("qop="));
    }

    #[test]
    fn digest_with_qop_counts_requests() {
        let mut auth = Authenticator::from_challenges(
            credentials(),
            [r#"Digest realm="r", nonce="n", qop="auth,auth-int", opaque="o""#],
        )
        .unwrap();
        let first = auth.authorize("OPTIONS", "rtsp://host/");
        let second = auth.authorize("OPTIONS", "rtsp://host/");
        assert!(first.contains("qop=auth, nc=00000001"));
        assert!(second.contains("nc=00000002"));
        assert!(first.contains("opaque=\"o\""));
    }

    #[test]
    fn digest_is_preferred_over_basic() {
        let mut auth = Authenticator::from_challenges(
            credentials(),
            [r#"Basic realm="r""#, r#"Digest realm="r", nonce="n""#],
        )
        .unwrap();
        assert!(
            auth.authorize("OPTIONS", "rtsp://host/")
                .starts_with("Digest ")
        );
    }

    #[test]
    fn basic_encodes_the_credentials() {
        let mut auth =
            Authenticator::from_challenges(credentials(), [r#"Basic realm="r""#]).unwrap();
        assert_eq!(
            auth.authorize("OPTIONS", "rtsp://host/"),
            "Basic TXVmYXNhOkNpcmNsZSBPZiBMaWZl"
        );
    }

    #[test]
    fn unsupported_challenges_are_refused() {
        assert!(
            Authenticator::from_challenges(
                credentials(),
                [
                    r#"Digest realm="r", nonce="n", algorithm=SHA-256"#,
                    "Bearer"
                ],
            )
            .is_none()
        );
    }

    #[test]
    fn basic_is_not_a_fallback_for_a_digest_it_cannot_answer() {
        assert!(
            Authenticator::from_challenges(
                credentials(),
                [
                    r#"Digest realm="r", nonce="n", algorithm=SHA-256"#,
                    r#"Basic realm="r""#
                ],
            )
            .is_none()
        );
    }

    #[test]
    fn quoted_values_may_hold_commas() {
        let parameters = parse_parameters(r#"realm="a, b", nonce="x", stale=TRUE"#);
        assert_eq!(parameters["realm"], "a, b");
        assert_eq!(parameters["stale"], "TRUE");
    }
}
