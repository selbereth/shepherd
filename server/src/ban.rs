//! Ban entries: a whole site (`example.com`), one subdomain (`news.example.com`) or a route
//! (`example.com/videos`, `example.com/watch?v=abc`).
//!
//! A site covers its subdomains. A route covers that path and everything under it, ignoring upper
//! and lower case. The extension's route rules (`background.js`) mean the same, so server and browser
//! agree.

/// Clean up what the admin typed (a full URL is fine) or say why it cannot be used.
pub fn normalize(input: &str) -> Result<String, &'static str> {
    let mut rest = input.trim();
    if let Some((_, after)) = rest.split_once("://") {
        rest = after;
    }
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    // "#/videos" is a page of a single-page app. Dropping it would ban far more than was asked.
    if fragment.starts_with(['/', '!']) {
        return Err("addresses that differ only after '#' cannot be banned; remove the '#' part to ban what is before it");
    }
    let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let host = authority.rsplit('@').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("").to_lowercase();
    // "*.example.com" means what "example.com" already does.
    let host = host.strip_prefix("*.").unwrap_or(&host);
    let host = host.strip_prefix("www.").unwrap_or(host).trim_matches('.');
    if host.is_empty() {
        return Err("domain required");
    }
    if host.contains('*') || path.contains('*') {
        return Err("'*' wildcards only work on the Allowed sites tab");
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err("the domain may only hold letters, digits, '.', '-' and '_'");
    }
    if !host.contains('.') {
        return Err("type a full domain, such as example.com");
    }

    let (route, query) = path.split_at(path.find('?').unwrap_or(path.len()));
    let query = if query == "?" { "" } else { query };
    // Encode what a browser would, so the entry matches the address it reports.
    let mut encoded = encode(route, b"\"<>`{}");
    encoded.push_str(&encode(query, b"\"'<>"));
    let mut path = canonical(&encoded);
    // "forum/?p=1" and "forum?p=1" are different pages; without a query the last '/' means nothing.
    if query.is_empty() {
        path.truncate(path.trim_end_matches('/').len());
    }
    if path.is_empty() {
        return Ok(host.to_string());
    }
    let slash = if path.starts_with('?') { "/" } else { "" };
    Ok(format!("{host}{slash}{path}"))
}

fn encode(text: &str, also: &[u8]) -> String {
    let mut out = String::new();
    for &b in text.as_bytes() {
        if b.is_ascii_graphic() && !also.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One spelling for a path and query: unreserved characters are not percent-encoded, other escapes
/// use capital hex digits, and the path has no repeated slashes.
fn canonical(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut in_query = false;
    let mut i = 0;
    while i < bytes.len() {
        let mut b = bytes[i];
        if b == b'%' {
            let hex = |at: usize| bytes.get(at).and_then(|&c| (c as char).to_digit(16));
            if let (Some(high), Some(low)) = (hex(i + 1), hex(i + 2)) {
                b = (high * 16 + low) as u8;
                if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                    out.push(b);
                } else {
                    out.extend_from_slice(format!("%{b:02X}").as_bytes());
                }
                i += 3;
                continue;
            }
        }
        in_query |= b == b'?';
        if in_query || b != b'/' || out.last() != Some(&b'/') {
            out.push(b);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The host of a normalized entry.
pub fn host(entry: &str) -> &str {
    entry.split('/').next().unwrap_or(entry)
}

pub fn is_route(entry: &str) -> bool {
    entry.contains('/')
}

/// Does the route entry cover this address? `domain` is the URL's host without "www.".
pub fn route_matches(entry: &str, domain: &str, url: &str) -> bool {
    let Some((host, wanted)) = entry.split_once('/') else {
        return false;
    };
    let on_host = domain
        .strip_suffix(host)
        .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'));
    if !on_host {
        return false;
    }
    let url = url.split('#').next().unwrap_or("");
    let after_scheme = url.split_once("://").map_or(url, |(_, r)| r);
    let Some(start) = after_scheme.find(['/', '?']) else {
        return false;
    };
    let path = canonical(&after_scheme[start..]);
    let path = path.strip_prefix('/').unwrap_or(&path).as_bytes();
    path.get(..wanted.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(wanted.as_bytes()))
        && path
            .get(wanted.len())
            .is_none_or(|&c| !(c.is_ascii_alphanumeric() || b"_-.%".contains(&c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_cleans_input() {
        let ok = |i: &str| normalize(i).unwrap();
        assert_eq!(ok(" HTTPS://www.Example.com:443/ "), "example.com");
        assert_eq!(ok("*.example.com"), "example.com");
        assert_eq!(ok("https://u:p@Example.com/Videos/#top"), "example.com/Videos");
        assert_eq!(ok("example.com/watch?v=Ab"), "example.com/watch?v=Ab");
        assert_eq!(ok("example.com?x=1"), "example.com/?x=1");
        assert_eq!(ok("example.com/a b"), "example.com/a%20b");
        for bad in ["", "com", "a b.com", "exa*ple.com", "example.com/*"] {
            assert!(normalize(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn normalize_encodes_like_a_browser() {
        let ok = |i: &str| normalize(i).unwrap();
        assert_eq!(ok("example.com./%76ideos"), "example.com/videos");
        assert_eq!(ok("example.com//a///b//"), "example.com/a/b");
        assert_eq!(ok("example.com/forum/?p=1"), "example.com/forum/?p=1");
        assert_eq!(ok("example.com/\"'<>`{}?\"'<>`{}"), "example.com/%22'%3C%3E%60%7B%7D?%22%27%3C%3E`{}");
        assert_eq!(ok("example.com/%c3%a9"), "example.com/%C3%A9");
        assert_eq!(ok("example.com/a#section/2"), "example.com/a");
        for bad in ["example.com/#/videos", "example.com/app#!/videos"] {
            assert!(normalize(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn routes_match_other_spellings() {
        let hit = |u: &str| route_matches("example.com/videos/new", "example.com", u);
        assert!(hit("https://example.com./videos/new"));
        assert!(hit("https://example.com/%76ideos/%4Eew"));
        assert!(hit("https://example.com//videos///new"));
        assert!(hit("https://example.com/VIDEOS/New"));
        assert!(!hit("https://example.com/videos%2Fnew"));
    }

    #[test]
    fn routes_match_themselves_and_below() {
        let hit = |d: &str, u: &str| route_matches("example.com/videos", d, u);
        assert!(hit("example.com", "https://example.com/videos"));
        assert!(hit("example.com", "https://www.example.com/videos/1?x#y"));
        assert!(hit("m.example.com", "http://m.example.com:81/videos?x=1"));
        assert!(!hit("example.com", "https://example.com/videos-old"));
        assert!(hit("example.com", "https://example.com/Videos"));
        assert!(!hit("example.com", "https://example.com/a/videos"));
        assert!(!hit("notexample.com", "https://notexample.com/videos"));
        let q = "example.com/watch?v=ab";
        assert!(route_matches(q, "example.com", "https://example.com/watch?v=ab&t=2"));
        assert!(!route_matches(q, "example.com", "https://example.com/watch?v=abc"));
    }
}
