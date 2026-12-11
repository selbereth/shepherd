//! Score real pages with Shepherd's scorer and show which layer would catch each.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use shepherd::config::{Config, MAX_TEXT_CHARS};
use shepherd::scoring::{
    adult_rating, bad_host, explicit_hits, score_page, verdict_for, DENSITY_MIN_HITS,
    DENSITY_PER_1000_WORDS,
};

const USAGE: &str = "Score real pages with Shepherd's scorer and show which layer would catch each.

Run on a machine that can reach the sites:

    score_pages https://example.com/page saved_page.html ...

Takes URLs or saved .html files (use \"Save page as\" in the browser after passing any age gate,
which gives the same text the extension sees). Prints scores and counts only, never page text.";

/// Roughly what document.body.innerText gives the extension.
#[derive(Default)]
struct Visible {
    skip: usize,
    title: String,
    in_title: bool,
    rating: String,
    text: Vec<String>,
}

fn is_skipped(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "template")
}

/// Elements whose content is not parsed for tags.
fn is_raw(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "style" | "xmp" | "iframe" | "noembed" | "noframes" | "textarea" | "title"
    )
}

impl Visible {
    fn start(&mut self, tag: &str, attrs: &[(String, String)]) {
        // As with Python's dict(attrs), the last of repeated attributes wins.
        let attr = |name: &str| {
            attrs
                .iter()
                .rev()
                .find(|(n, _)| n == name)
                .map_or("", |(_, v)| v.as_str())
        };
        if is_skipped(tag) {
            self.skip += 1;
        } else if tag == "title" {
            self.in_title = true;
        } else if tag == "meta" && attr("name").to_lowercase() == "rating" {
            self.rating = attr("content").to_string();
        }
    }

    fn end(&mut self, tag: &str) {
        if is_skipped(tag) {
            self.skip = self.skip.saturating_sub(1);
        } else if tag == "title" {
            self.in_title = false;
        }
    }

    fn data(&mut self, data: &str) {
        if self.in_title {
            self.title.push_str(data);
        } else if self.skip == 0 && !data.trim().is_empty() {
            self.text.push(data.trim().to_string());
        }
    }

    /// Scan a whole document. An unfinished construct at the end is dropped.
    fn feed(&mut self, html: &str) {
        let mut rest = html;
        while let Some(at) = rest.find('<') {
            if at > 0 {
                self.data(&unescape(&rest[..at]));
            }
            rest = &rest[at..];
            match self.markup(rest) {
                Some(used) => rest = &rest[used..],
                None => return,
            }
        }
        // A trailing "&..." might be half an entity, so Python holds the text back.
        let unfinished = rest.rfind('&').is_some_and(|amp| {
            rest[amp..].chars().count() <= 34
                && !rest[amp..].contains(|c: char| c.is_whitespace() || c == ';')
        });
        if !rest.is_empty() && !unfinished {
            self.data(&unescape(rest));
        }
    }

    /// Handle what starts at the "<" opening `s`; returns the bytes used, or None if unfinished.
    fn markup(&mut self, s: &str) -> Option<usize> {
        if let Some(comment) = s.strip_prefix("<!--") {
            return comment.find("-->").map(|end| 4 + end + 3);
        }
        if s.starts_with("<!") || s.starts_with("<?") {
            return s.find('>').map(|end| end + 1);
        }
        if let Some(close) = s.strip_prefix("</") {
            let end = s.find('>')?;
            if close.starts_with(|c: char| c.is_ascii_alphabetic()) {
                let name: String = close
                    .chars()
                    .take_while(|&c| !c.is_ascii_whitespace() && c != '/' && c != '>')
                    .collect();
                self.end(&name.to_ascii_lowercase());
            }
            return Some(end + 1);
        }
        if !s[1..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            self.data("<");
            return Some(1);
        }
        let (name, attrs, used, self_closing) = start_tag(s)?;
        self.start(&name, &attrs);
        if self_closing {
            self.end(&name);
            return Some(used);
        }
        if !is_raw(&name) {
            return Some(used);
        }
        let content = &s[used..];
        let length = closing_tag(content, &name)?;
        if length > 0 {
            if matches!(name.as_str(), "title" | "textarea") {
                self.data(&unescape(&content[..length]));
            } else {
                self.data(&content[..length]);
            }
        }
        Some(used + length)
    }
}

/// Position of the "</name" that ends a raw element.
fn closing_tag(content: &str, name: &str) -> Option<usize> {
    content.match_indices("</").map(|(i, _)| i).find(|&i| {
        let after = &content.as_bytes()[i + 2..];
        after.len() > name.len()
            && after[..name.len()].eq_ignore_ascii_case(name.as_bytes())
            && (after[name.len()].is_ascii_whitespace() || b"/>".contains(&after[name.len()]))
    })
}

type StartTag = (String, Vec<(String, String)>, usize, bool);

/// Parse "<name attr=value ...>": name, attributes, bytes used, whether it ends in "/>".
fn start_tag(s: &str) -> Option<StartTag> {
    let b = s.as_bytes();
    let space = |i: usize| b.get(i).is_some_and(u8::is_ascii_whitespace);
    let ends_word = |i: usize| space(i) || matches!(b.get(i), None | Some(b'/' | b'>'));
    let mut i = 1;
    while !ends_word(i) {
        i += 1;
    }
    let name = s[1..i].to_ascii_lowercase();
    let mut attrs = Vec::new();
    loop {
        while space(i) || b.get(i) == Some(&b'/') {
            i += 1;
        }
        match b.get(i)? {
            b'>' => return Some((name, attrs, i + 1, b[i - 1] == b'/')),
            _ => {
                let from = i;
                i += 1;
                while !ends_word(i) && b[i] != b'=' {
                    i += 1;
                }
                let key = s[from..i].to_ascii_lowercase();
                let mut j = i;
                while space(j) {
                    j += 1;
                }
                let mut value = "";
                if b.get(j) == Some(&b'=') {
                    j += 1;
                    while space(j) {
                        j += 1;
                    }
                    match *b.get(j)? {
                        quote @ (b'"' | b'\'') => {
                            let len = s[j + 1..].find(char::from(quote))?;
                            value = &s[j + 1..j + 1 + len];
                            i = j + len + 2;
                        }
                        _ => {
                            i = j;
                            while i < b.len() && !space(i) && b[i] != b'>' {
                                i += 1;
                            }
                            value = &s[j..i];
                        }
                    }
                }
                attrs.push((key, unescape(value)));
            }
        }
    }
}

/// Decode numeric and common named character references; others are left as written.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut parts = s.split('&');
    out.push_str(parts.next().unwrap_or(""));
    for part in parts {
        match reference(part) {
            Some((c, used)) => {
                out.push(c);
                out.push_str(&part[used..]);
            }
            None => {
                out.push('&');
                out.push_str(part);
            }
        }
    }
    out
}

/// The character referred to by the text after "&", and how many bytes it took.
fn reference(s: &str) -> Option<(char, usize)> {
    if let Some(number) = s.strip_prefix('#') {
        let (digits, radix, prefix) = match number.strip_prefix(['x', 'X']) {
            Some(hex) => (hex, 16, 2),
            None => (number, 10, 1),
        };
        let len = digits
            .find(|c: char| !c.is_digit(radix))
            .unwrap_or(digits.len());
        if len == 0 {
            return None;
        }
        let c = u32::from_str_radix(&digits[..len], radix)
            .ok()
            .and_then(char::from_u32)
            .filter(|&c| c != '\0')
            .unwrap_or('\u{fffd}');
        let semicolon = usize::from(digits[len..].starts_with(';'));
        return Some((c, prefix + len + semicolon));
    }
    // (name, character, whether the ";" may be left out)
    const NAMED: [(&str, char, bool); 18] = [
        ("amp", '&', true),
        ("lt", '<', true),
        ("gt", '>', true),
        ("quot", '"', true),
        ("nbsp", '\u{a0}', true),
        ("copy", '\u{a9}', true),
        ("reg", '\u{ae}', true),
        ("apos", '\'', false),
        ("trade", '\u{2122}', false),
        ("hellip", '\u{2026}', false),
        ("mdash", '\u{2014}', false),
        ("ndash", '\u{2013}', false),
        ("lsquo", '\u{2018}', false),
        ("rsquo", '\u{2019}', false),
        ("ldquo", '\u{201c}', false),
        ("rdquo", '\u{201d}', false),
        ("bull", '\u{2022}', false),
        ("middot", '\u{b7}', false),
    ];
    NAMED.iter().find_map(|&(name, c, bare)| {
        let after = s.strip_prefix(name)?;
        if after.starts_with(';') {
            Some((c, name.len() + 1))
        } else {
            bare.then_some((c, name.len()))
        }
    })
}

/// Decode UTF-8, dropping invalid bytes.
fn decode(data: &[u8]) -> String {
    data.utf8_chunks().map(|c| c.valid()).collect()
}

fn load(src: &str) -> anyhow::Result<(String, String)> {
    let path = Path::new(src);
    if path.is_file() {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let html = decode(&std::fs::read(path)?)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        return Ok((format!("https://saved.example/{name}"), html));
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(30))
        .try_proxy_from_env(true)
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) Chrome/120 Safari/537.36")
        .build();
    let mut data = Vec::new();
    agent
        .get(src)
        .call()?
        .into_reader()
        .take(5_000_000)
        .read_to_end(&mut data)?;
    Ok((src.to_string(), decode(&data)))
}

fn report(cfg: &Config, src: &str, url: &str, html: &str) {
    let mut page = Visible::default();
    page.feed(html);
    let text: String = page.text.join(" ").chars().take(MAX_TEXT_CHARS).collect();
    let hay = format!("{url}\n{}\n{text}", page.title).to_lowercase();
    let hits = explicit_hits(&hay);
    let words = hay
        .split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .filter(|w| !w.is_empty())
        .count()
        .max(1);
    let density = hits as f64 / words as f64 * 1000.0;
    let density_block = hits >= DENSITY_MIN_HITS && density >= DENSITY_PER_1000_WORDS;
    // Score with the host neutralised so only content signals count.
    let content_only = score_page("https://neutral.example/", &page.title, &text, &page.rating);
    let full = score_page(url, &page.title, &text, &page.rating);
    let host = if url.contains("//") {
        url.split('/').nth(2).unwrap_or("")
    } else {
        ""
    };
    let label: String = page.rating.chars().take(50).collect();
    let verdict = |score| verdict_for(score, cfg.warn_score, cfg.block_score);
    println!("{src}");
    println!(
        "  words={words}  explicit-term hits={hits}  density={density:.1}/1000 words \
         (needs >= {DENSITY_MIN_HITS} hits and >= {DENSITY_PER_1000_WORDS})"
    );
    println!(
        "  density rule alone: {}",
        if density_block { "BLOCK" } else { "no block" }
    );
    println!(
        "  rating label: {}  -> {}",
        if label.is_empty() { "(none)" } else { &label },
        if adult_rating(&page.rating) {
            "adult label"
        } else {
            "not adult"
        }
    );
    println!(
        "  hostname rule: {}",
        if bad_host(host) { "match" } else { "no match" }
    );
    println!(
        "  content-only score={} -> {}; all layers score={} -> {}\n",
        content_only.score,
        verdict(content_only.score),
        full.score,
        verdict(full.score)
    );
}

fn main() -> anyhow::Result<()> {
    let sources: Vec<String> = std::env::args().skip(1).collect();
    if sources.is_empty() {
        eprintln!("{USAGE}");
        std::process::exit(1);
    }
    let cfg = Config::from_env()?;
    for src in &sources {
        match load(src) {
            Ok((url, html)) => report(&cfg, src, &url, &html),
            Err(e) => println!("{src}\n  could not load: {e}\n"),
        }
    }
    Ok(())
}
