//! Hostname extraction that behaves like Python's `urlsplit(url).hostname`:
//! no punycode conversion and no IP address normalising.

use std::net::Ipv6Addr;

/// Non-ASCII characters whose NFKC form contains one of `/?#@:`.
const NFKC_DELIMITERS: [char; 19] = [
    '\u{2047}', '\u{2048}', '\u{2049}', '\u{2100}', '\u{2101}', '\u{2105}', '\u{2106}', '\u{2a74}',
    '\u{fe13}', '\u{fe16}', '\u{fe55}', '\u{fe56}', '\u{fe5f}', '\u{fe6b}', '\u{ff03}', '\u{ff0f}',
    '\u{ff1a}', '\u{ff1f}', '\u{ff20}',
];

/// The lowercased hostname, or "" when there is none or the URL is malformed.
pub fn hostname(url: &str) -> String {
    parse(url).unwrap_or_default()
}

/// `hostname` lowercased, minus one leading "www.".
pub fn domain_of(url: &str) -> String {
    let host = hostname(url).to_lowercase();
    match host.strip_prefix("www.") {
        Some(rest) => rest.to_string(),
        None => host,
    }
}

fn parse(url: &str) -> Option<String> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();
    if let Some((scheme, after)) = rest.split_once(':') {
        if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            rest = after;
        }
    }
    let rest = rest.strip_prefix("//")?;
    let netloc = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if netloc.contains(NFKC_DELIMITERS) {
        return None;
    }
    let (open, close) = (netloc.contains('['), netloc.contains(']'));
    if open != close {
        return None;
    }
    let hostport = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let host = match hostport.split_once('[') {
        Some((before, bracketed)) => {
            let (host, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !before.is_empty() || !(port.is_empty() || port.starts_with(':')) {
                return None;
            }
            host
        }
        None => hostport.split_once(':').map_or(hostport, |(h, _)| h),
    };
    if open && !valid_bracketed(host) {
        return None;
    }
    Some(match host.split_once('%') {
        Some((h, zone)) => format!("{}%{zone}", h.to_lowercase()),
        None => host.to_lowercase(),
    })
}

/// What may appear between brackets: an IPv6 address (optionally scoped) or IPvFuture.
fn valid_bracketed(host: &str) -> bool {
    if let Some(future) = host.strip_prefix('v') {
        return future.split_once('.').is_some_and(|(version, tail)| {
            !version.is_empty()
                && version.chars().all(|c| c.is_ascii_hexdigit())
                && !tail.is_empty()
        });
    }
    let address = match host.split_once('%') {
        Some((_, zone)) if zone.is_empty() || zone.contains('%') => return false,
        Some((address, _)) => address,
        None => host,
    };
    address.parse::<Ipv6Addr>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values come from Python 3.13: `urlsplit(url).hostname or ""`, "" on ValueError.
    #[test]
    fn hostname_matches_python() {
        let cases = [
            ("https://Example.COM/a", "example.com"),
            ("https://www.sub.bad.test:8080/x?y#z", "www.sub.bad.test"),
            ("http://user:pw@host.com@evil.com/", "evil.com"),
            ("example.com/path", ""),
            ("//proto.relative/x", "proto.relative"),
            ("mailto:a@b.com", ""),
            ("file:///etc/hosts", ""),
            ("", ""),
            ("http://", ""),
            ("http://:80/", ""),
            ("  \u{1}https://lead.com", "lead.com"),
            ("ht\u{9}tps://ta\u{a}b.com/", "tab.com"),
            ("https://trail.com ", "trail.com "),
            ("https://b\u{fc}cher.example/", "b\u{fc}cher.example"),
            (
                "https://\u{391}\u{392}\u{3a3}.gr/",
                "\u{3b1}\u{3b2}\u{3c3}.gr",
            ),
            ("http://[::1]:80/", "::1"),
            ("http://[FE80::1%tESt]/", "fe80::1%tESt"),
            ("http://[bad", ""),
            ("http://bad]/", ""),
            ("http://[1.2.3.4]/", ""),
            ("http://[v1.Abc]/", "v1.abc"),
            ("http://a[::1]/", ""),
            ("http://[::1]a/", ""),
            ("http://0x7f.1/", "0x7f.1"),
            ("http://a.com\\@b.com/", "b.com"),
            ("http://a.com?x=/y", "a.com"),
            ("http://a.com#@b", "a.com"),
            ("1http://a.com", ""),
            ("ht_tp://a.com", ""),
            ("http:/a.com", ""),
            ("http://ex%41mple.com/", "ex%41mple.com"),
            ("http://a\u{ff0e}com/", "a\u{ff0e}com"),
            ("http://a\u{ff0f}b.com/", ""),
            ("http://www.www.x.com/", "www.www.x.com"),
            ("HTTP://WWW.X.COM./", "www.x.com."),
        ];
        for (url, expected) in cases {
            assert_eq!(hostname(url), expected, "{url:?}");
        }
    }

    #[test]
    fn domain_drops_one_www() {
        assert_eq!(domain_of("https://WWW.www.X.com/"), "www.x.com");
        assert_eq!(domain_of("not a url"), "");
    }
}
