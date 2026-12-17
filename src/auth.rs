//! RTSP logins, for both ends: Digest (RFC 2617) and Basic.

/// A user name and password. Not printable, so that it cannot leak.
#[derive(Clone, PartialEq)]
pub struct Login {
    pub user: String,
    pub password: String,
}

impl Login {
    /// From `user:password`.
    pub fn parse(text: &str) -> Self {
        let (user, password) = text.split_once(':').unwrap_or((text, ""));
        Self { user: user.into(), password: password.into() }
    }

    fn basic(&self) -> String {
        base64(format!("{}:{}", self.user, self.password).as_bytes())
    }

    /// What a Digest login must contain. `middle` goes between the two secret hashes.
    fn digest(&self, realm: &str, middle: &str, method: &str, url: &str) -> String {
        let secret = md5(&format!("{}:{realm}:{}", self.user, self.password));
        md5(&format!("{secret}:{middle}:{}", md5(&format!("{method}:{url}"))))
    }
}

/// How a server wants clients to log in.
#[derive(Clone, Debug, PartialEq)]
pub enum Challenge {
    Basic,
    Digest { realm: String, nonce: String, opaque: Option<String>, has_qop: bool },
}

impl Challenge {
    /// The safest supported one of a server's `WWW-Authenticate` headers, or what they ask for.
    pub fn choose<'a>(headers: impl Iterator<Item = &'a str> + Clone) -> Result<Self, String> {
        let digests = headers.clone().filter_map(|header| {
            let fields = fields(strip_scheme(header, "digest")?);
            let algorithm = find(&fields, "algorithm").unwrap_or("MD5");
            algorithm.eq_ignore_ascii_case("md5").then(|| Self::Digest {
                realm: find(&fields, "realm").unwrap_or_default().into(),
                nonce: find(&fields, "nonce").unwrap_or_default().into(),
                opaque: find(&fields, "opaque").map(Into::into),
                has_qop: find(&fields, "qop")
                    .is_some_and(|qop| qop.split(',').any(|way| way.trim() == "auth")),
            })
        });
        if let Some(digest) = digests.into_iter().next() {
            return Ok(digest);
        }
        let mut basics = headers.clone();
        if basics.any(|header| strip_scheme(header, "basic").is_some()) {
            return Ok(Self::Basic);
        }
        Err(headers.collect::<Vec<_>>().join(", "))
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Basic => "Basic",
            Self::Digest { .. } => "Digest",
        }
    }

    /// The `Authorization` header for a request. `count` is how often the nonce was used.
    pub fn answer(&self, login: &Login, method: &str, url: &str, count: u32) -> String {
        let Self::Digest { realm, nonce, opaque, has_qop } = self else {
            return format!("Basic {}", login.basic());
        };
        let client_nonce = format!("{:016x}", random());
        let (middle, extra) = match has_qop {
            true => (
                format!("{nonce}:{count:08x}:{client_nonce}:auth"),
                format!(", qop=auth, nc={count:08x}, cnonce=\"{client_nonce}\""),
            ),
            false => (nonce.clone(), String::new()),
        };
        let opaque = opaque.as_ref();
        let opaque = opaque.map_or(String::new(), |opaque| format!(", opaque=\"{opaque}\""));
        format!(
            "Digest username=\"{}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{url}\", \
             response=\"{}\"{extra}{opaque}",
            login.user,
            login.digest(realm, &middle, method, url),
        )
    }
}

/// For a server: whether a client's `Authorization` header is right.
pub fn is_allowed(login: &Login, header: &str, method: &str, url: &str, nonce: &str) -> bool {
    if let Some(basic) = strip_scheme(header, "basic") {
        return basic.trim() == login.basic();
    }
    let Some(digest) = strip_scheme(header, "digest") else {
        return false;
    };
    let fields = fields(digest);
    let field = |name| find(&fields, name).unwrap_or_default();
    let middle = match find(&fields, "qop") {
        Some(qop) => format!("{nonce}:{}:{}:{qop}", field("nc"), field("cnonce")),
        None => nonce.to_string(),
    };
    field("username") == login.user
        && field("nonce") == nonce
        && field("uri") == url
        && field("response") == login.digest(REALM, &middle, method, url)
}

const REALM: &str = "rtsp-tools";

/// For a server: the headers that ask for a login.
pub fn ask(nonce: &str) -> String {
    format!(
        "WWW-Authenticate: Digest realm=\"{REALM}\", nonce=\"{nonce}\", qop=\"auth\"\r\n\
         WWW-Authenticate: Basic realm=\"{REALM}\"\r\n"
    )
}

fn strip_scheme<'a>(header: &'a str, scheme: &str) -> Option<&'a str> {
    let (name, rest) = header.trim().split_once(' ')?;
    name.eq_ignore_ascii_case(scheme).then_some(rest)
}

fn find<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    fields.iter().find(|f| f.0 == name).map(|f| f.1.as_str())
}

/// Splits `name="value", name=value`. Quoted values may contain commas.
fn fields(mut text: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    while let Some((name, rest)) = text.split_once('=') {
        let rest = rest.trim_start();
        let (value, after) = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
            None => rest.split_once(',').unwrap_or((rest, "")),
        };
        let name = name.trim_matches([' ', ',', '\t']).to_ascii_lowercase();
        fields.push((name, value.trim().into()));
        text = after;
    }
    fields
}

fn md5(text: &str) -> String {
    format!("{:x}", md5::compute(text))
}

const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64(data: &[u8]) -> String {
    let mut text = String::new();
    for chunk in data.chunks(3) {
        let bits = (0..3).fold(0, |n, i| n << 8 | usize::from(chunk.get(i).copied().unwrap_or(0)));
        for i in 0..4 {
            text.push(if i <= chunk.len() {
                LETTERS[bits >> (18 - 6 * i) & 63].into()
            } else {
                '='
            });
        }
    }
    text
}

/// Stops at anything that is not base64.
pub fn from_base64(text: &str) -> Vec<u8> {
    let values = text.trim().bytes().map_while(|letter| LETTERS.iter().position(|l| *l == letter));
    let (mut data, mut bits, mut count) = (Vec::new(), 0u32, 0);
    for value in values {
        bits = bits << 6 | value as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            data.push((bits >> count) as u8);
        }
    }
    data
}

/// Unpredictable enough for nonces and stream numbers, without a dependency: the standard library
/// seeds this from the system's secure random numbers.
pub fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_both_ways() {
        for (text, encoded) in
            [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg==")]
        {
            assert_eq!(base64(text.as_bytes()), encoded);
            assert_eq!(from_base64(encoded), text.as_bytes());
        }
    }

    #[test]
    fn digest_matches_the_standard_example() {
        // From RFC 2617, section 3.5.
        let login = Login::parse("Mufasa:Circle Of Life");
        let middle = "dcd98b7102dd2f0e8b11d0f600bfb0c093:00000001:0a4f113b:auth";
        let response = login.digest("testrealm@host.com", middle, "GET", "/dir/index.html");
        assert_eq!(response, "6629fae49393a05397450978507c4ef1");
    }

    #[test]
    fn the_safest_login_is_chosen() {
        let choose = |headers: &[&str]| {
            Challenge::choose(headers.iter().copied()).map(|challenge| challenge.name())
        };
        let digest = "Digest realm=\"a, b\", nonce=\"x\"";
        let sha = "Digest realm=\"a\", nonce=\"x\", algorithm=SHA-256";
        assert_eq!(choose(&["Basic realm=\"a\"", digest]), Ok("Digest"));
        assert_eq!(choose(&[sha, "basic realm=\"a\""]), Ok("Basic"));
        assert_eq!(choose(&[sha, digest]), Ok("Digest"));
        assert_eq!(choose(&[sha]), Err(sha.into()));
    }

    #[test]
    fn both_ends_agree() {
        let right = Login::parse("admin:p@ss:1#");
        let wrong = Login::parse("admin:other");
        let asked = ask("n1");
        let headers: Vec<&str> =
            asked.lines().filter_map(|line| line.strip_prefix("WWW-Authenticate: ")).collect();
        for headers in [&headers[..], &headers[1..]] {
            let challenge = Challenge::choose(headers.iter().copied()).unwrap();
            let allowed = |login, url, nonce| {
                let header = challenge.answer(login, "PLAY", "rtsp://h/x", 1);
                is_allowed(&right, &header, "PLAY", url, nonce)
            };
            assert!(allowed(&right, "rtsp://h/x", "n1"));
            assert!(!allowed(&wrong, "rtsp://h/x", "n1"));
            if challenge.name() == "Digest" {
                assert!(!allowed(&right, "rtsp://h/y", "n1"));
                assert!(!allowed(&right, "rtsp://h/x", "n2"));
            }
        }
        assert!(!is_allowed(&right, "", "PLAY", "x", "n1"));
        assert!(!is_allowed(&right, "Digest", "PLAY", "x", "n1"));
    }
}
