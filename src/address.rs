//! Camera URLs.

use crate::auth::Login;
use crate::problem::Problem;

#[derive(Clone)]
pub struct Address {
    pub host: String,
    pub port: u16,
    /// Without the login, so it is safe to print.
    pub url: String,
    pub login: Option<Login>,
}

impl Address {
    /// Parses `rtsp://user:password@host:port/path?query`. The password may contain `@`, `:` or
    /// `#` unescaped, because that is how people write camera URLs.
    pub fn parse(text: &str) -> Result<Self, Problem> {
        let bad = |why: &str| Err(Problem::BadUrl(why.into()));
        let text = text.trim();
        let rest = match text.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("rtsp") => rest,
            Some((scheme, _)) if scheme.eq_ignore_ascii_case("rtsps") => {
                return Err(Problem::Unsupported("encrypted streams (rtsps://)".into()));
            }
            _ => return bad("it must start with rtsp://"),
        };
        if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return bad("it contains a space; write it as %20");
        }
        let (server, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        let (login, server) = match server.rsplit_once('@') {
            Some((login, server)) => (Some(login), server),
            None => (None, server),
        };
        // An IPv6 address has colons of its own, and is in brackets.
        let (host, port) = match server.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => (host, port.parse().ok()),
            _ => (server, Some(554)),
        };
        let Some(port) = port.filter(|port| *port > 0) else {
            return bad("the port is not a number from 1 to 65535");
        };
        if host.is_empty() {
            return bad("it has no host");
        }
        let login = login.map(|login| {
            let login = Login::parse(login);
            Login { user: decode(&login.user), password: decode(&login.password) }
        });
        Ok(Self {
            host: host.trim_matches(['[', ']']).into(),
            port,
            url: format!("rtsp://{host}:{port}{path}"),
            login,
        })
    }
}

/// Turns `%40` into `@` and so on.
fn decode(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let escaped = after.get(..2).filter(|_| *first == b'%').and_then(|hex| {
            let digit = |b: u8| char::from(b).to_digit(16);
            Some(digit(hex[0])? * 16 + digit(hex[1])?)
        });
        bytes.push(escaped.map_or(*first, |byte| byte as u8));
        rest = &after[if escaped.is_some() { 2 } else { 0 }..];
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Parts = (String, u16, String, Option<(String, String)>);

    fn parse(url: &str) -> Result<Parts, &'static str> {
        Address::parse(url)
            .map(|a| (a.host, a.port, a.url, a.login.map(|l| (l.user, l.password))))
            .map_err(|problem| problem.code())
    }

    #[test]
    fn urls_as_people_write_them() {
        let login = |user: &str, password: &str| Some((user.into(), password.into()));
        assert_eq!(
            parse("rtsp://admin:p@ss:1#@10.0.0.5/cam?channel=1&subtype=0"),
            Ok((
                "10.0.0.5".into(),
                554,
                "rtsp://10.0.0.5:554/cam?channel=1&subtype=0".into(),
                login("admin", "p@ss:1#"),
            ))
        );
        assert_eq!(parse("rtsp://u:a%40b%zz@h:8554/x").unwrap().3, login("u", "a@b%zz"));
        assert_eq!(parse("RTSP://h").unwrap().2, "rtsp://h:554");
        let ipv6 = parse("rtsp://[fe80::1]:8554/x").unwrap();
        assert_eq!((ipv6.0.as_str(), ipv6.1), ("fe80::1", 8554));
        assert_eq!(parse("rtsp://[::1]/x").unwrap().1, 554);
    }

    #[test]
    fn bad_urls() {
        for url in
            ["http://h/x", "h/x", "rtsp://h:port/x", "rtsp://h:0/", "rtsp:///x", "rtsp://h/a b"]
        {
            assert_eq!(parse(url), Err("bad_url"), "{url}");
        }
        assert_eq!(parse("rtsps://h/x"), Err("unsupported"));
    }
}
