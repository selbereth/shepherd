//! Allow-list patterns: exceptions to bans, matched against a page's domain.
//!
//! - `example.com` allows that site and every subdomain (same rule as a ban).
//! - `news.example.com` allows only that part of a banned `example.com`.
//! - `*` matches any run of characters: `*.example.com` allows the subdomains but not
//!   `example.com` itself, `*.edu` allows every `.edu` site, `example.*` allows any TLD.

/// Clean up what the admin typed (a URL is fine too) or say why it cannot be used.
pub fn normalize(input: &str) -> Result<String, &'static str> {
    let mut p = input.trim().to_lowercase();
    if let Some((_, rest)) = p.split_once("://") {
        p = rest.to_string();
    }
    let end = p.find(['/', '?', '#']).unwrap_or(p.len());
    p.truncate(end);
    let p = p.strip_prefix("www.").unwrap_or(&p).trim_matches('.');
    if p.is_empty() {
        return Err("domain required");
    }
    if !p
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '*'))
    {
        return Err("only letters, digits, '.', '-', '_' and '*' are allowed");
    }
    if !p.chars().any(|c| c.is_ascii_alphanumeric()) {
        return Err("a pattern needs at least one letter or digit, '*' alone would allow every site");
    }
    // "**" means the same as "*".
    let mut out = String::new();
    for c in p.chars() {
        if !(c == '*' && out.ends_with('*')) {
            out.push(c);
        }
    }
    Ok(out)
}

/// The domain and each parent of it, skipping the bare top-level label.
fn candidates(domain: &str) -> Vec<&str> {
    let mut all: Vec<&str> = std::iter::once(0)
        .chain(domain.match_indices('.').map(|(i, _)| i + 1))
        .map(|start| &domain[start..])
        .collect();
    if all.len() > 1 {
        all.pop();
    }
    all
}

fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// Does the pattern cover this domain (already lowercased, without "www.")?
pub fn matches(pattern: &str, domain: &str) -> bool {
    candidates(domain).into_iter().any(|c| {
        if pattern.contains('*') {
            glob(pattern.as_bytes(), c.as_bytes())
        } else {
            c == pattern
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_pattern_covers_subdomains() {
        assert!(matches("example.com", "example.com"));
        assert!(matches("example.com", "a.b.example.com"));
        assert!(!matches("example.com", "notexample.com"));
        assert!(!matches("sub.example.com", "example.com"));
        assert!(matches("sub.example.com", "x.sub.example.com"));
    }

    #[test]
    fn wildcards() {
        assert!(matches("*.example.com", "a.example.com"));
        assert!(matches("*.example.com", "b.a.example.com"));
        assert!(!matches("*.example.com", "example.com"));
        assert!(matches("*.edu", "mit.edu"));
        assert!(matches("*.edu", "cs.mit.edu"));
        assert!(!matches("*.edu", "edu.com"));
        assert!(matches("example.*", "example.co.uk"));
        assert!(matches("example.*", "sub.example.org"));
        assert!(matches("*tube*.com", "my-tube-site.com"));
        assert!(!matches("*tube*.com", "tube.org"));
    }

    #[test]
    fn normalize_cleans_input() {
        assert_eq!(normalize(" HTTPS://www.Example.com/a?b ").unwrap(), "example.com");
        assert_eq!(normalize("*.Example.com").unwrap(), "*.example.com");
        assert_eq!(normalize("a.**.com").unwrap(), "a.*.com");
        assert!(normalize("").is_err());
        assert!(normalize("*").is_err());
        assert!(normalize("*.*").is_err());
        assert!(normalize("a b.com").is_err());
    }
}
