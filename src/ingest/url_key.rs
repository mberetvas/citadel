//! When two URLs name one stored Page: the one rule behind `citadel gaps` and
//! `citadel impact`. What a Sync stores as one Page is decided in [`super::web`], which
//! compares fewer spellings on purpose.

use url::Url;

/// The parts of a URL that decide which Page it names. There is no scheme in it, so `http`
/// equals `https` when both use their own default port or both name the same other port.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct UrlKey {
    host: String,
    port: Option<u16>,
    path: Vec<u8>,
    query: Option<Vec<u8>>,
}

impl UrlKey {
    /// `None` for anything but an `http(s)` URL with a host.
    pub fn parse(raw: &str) -> Option<Self> {
        let url = Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Self::of(&url)
    }

    /// The scheme, the fragment, userinfo and an empty query are left out, as are trailing
    /// `/`s and index names: all of them, so that `/a/index/` and `/a/index/index.html` stay
    /// one key. Path and query are held as [`percent_normalized`] bytes. `None` for a URL
    /// without a host.
    pub fn of(url: &Url) -> Option<Self> {
        Some(Self {
            host: url.host_str()?.to_string(),
            port: url.port(),
            path: without_index(&percent_normalized(url.path(), b"/?#%")).to_vec(),
            query: url
                .query()
                .filter(|q| !q.is_empty())
                .map(|q| percent_normalized(q, b"/?#%&=+")),
        })
    }

    /// This key for the document rather than one of its spellings: also without any `.md`.
    pub fn document(&self) -> Self {
        Self {
            path: document_path(&self.path).to_vec(),
            ..self.clone()
        }
    }

    /// This key without its query; `None` when it has none.
    pub fn without_query(&self) -> Option<Self> {
        self.query.as_ref()?;
        Some(Self {
            query: None,
            ..self.clone()
        })
    }

    /// The path as compared.
    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The path as text for a report: the same for every spelling of it, with what cannot
    /// stand in a URL escaped.
    pub fn path_text(&self) -> String {
        let mut out = String::with_capacity(self.path.len());
        let mut bytes = self.path.iter().peekable();
        while let Some(&byte) = bytes.next() {
            if byte == b'%' && bytes.next_if(|&&next| next == 0).is_some() {
                // The marker of a `%` that starts no escape: escaped, so that it cannot join
                // what follows into one.
                out.push_str("%25");
            } else if byte.is_ascii_graphic() && !b"\"<>`{}^\\".contains(&byte) {
                out.push(char::from(byte));
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    }
}

/// A path or query as the bytes it stands for, so that two spellings compare equal. An
/// escape of a byte in `reserved` stays an escape, with upper-case digits: written out,
/// that character could mean something else. A `%` that starts no escape is marked `%\0`,
/// so that it never equals an escape, whatever the bytes after it decode to.
fn percent_normalized(part: &str, reserved: &[u8]) -> Vec<u8> {
    let bytes = part.as_bytes();
    let digit = |at: usize| bytes.get(at).and_then(|&b| char::from(b).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let Some((high, low)) = digit(at).zip(digit(at + 1)) else {
            out.extend(*b"%\0");
            continue;
        };
        let decoded = (high * 16 + low) as u8;
        if reserved.contains(&decoded) {
            out.push(b'%');
            out.extend(bytes[at..at + 2].to_ascii_uppercase());
        } else {
            out.push(decoded);
        }
        at += 2;
    }
    out
}

/// `path` without its trailing `/`s and index names.
fn without_index(path: &[u8]) -> &[u8] {
    let mut path = without_slashes(path);
    while let Some(shorter) = ["/index.html", "/index.htm", "/index"]
        .iter()
        .find_map(|index| path.strip_suffix(index.as_bytes()))
    {
        path = without_slashes(shorter);
    }
    path
}

fn without_slashes(mut path: &[u8]) -> &[u8] {
    while let Some(shorter) = path.strip_suffix(b"/") {
        path = shorter;
    }
    path
}

/// `path` without its trailing `/`s, index names and `.md`, until none is left: a Sync
/// stores a Markdown twin at its HTML page's URL, so every such spelling is one document.
fn document_path(mut path: &[u8]) -> &[u8] {
    loop {
        path = without_index(path);
        let Some(shorter) = path.strip_suffix(b".md") else {
            return path;
        };
        path = shorter;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_names_and_trailing_slashes_are_all_left_out_of_a_url() {
        let key = |url: &str| UrlKey::parse(url).expect(url);
        let docs = key("https://ex.com/docs");
        for url in [
            "https://ex.com/docs/index",
            "https://ex.com/docs/index/",
            "https://ex.com/docs/index.htm/",
            "https://ex.com/docs/index/index.html",
            "https://ex.com/docs//index.html",
        ] {
            assert_eq!(key(url), docs, "{url}");
        }
        assert_eq!(key("http://user:secret@ex.com/docs"), docs);
        assert_ne!(key("https://ex.com/docs/myindex"), docs);
        assert_eq!(UrlKey::parse("ftp://ex.com/docs"), None);
    }

    #[test]
    fn percent_escapes_are_compared_by_the_byte_they_stand_for() {
        let key = |tail: &str| UrlKey::parse(&format!("https://ex.com/{tail}")).expect(tail);
        for (a, b) in [
            ("it's", "it%27s"),
            ("a|b", "a%7Cb"),
            ("a~b", "a%7Eb"),
            ("é", "%c3%a9"),
            ("a&b=c+d", "a%26b%3Dc%2Bd"),
            ("a%2fb%3f%23%25", "a%2Fb%3F%23%25"),
            ("p?q=a|b", "p?q=a%7Cb"),
            ("p?%71=%2f%26%3d%2b", "p?q=%2F%26%3D%2B"),
            ("%69ndex.html", ""),
            ("a%zz%4", "%61%zz%4"),
            ("a//", "a"),
        ] {
            assert_eq!(key(a), key(b), "{a} {b}");
        }
        for (a, b) in [
            ("a%2Fb", "a/b"),
            ("a%3Fb", "a?b"),
            ("a%23b", "a"),
            ("a%2541", "a%41"),
            // A decoded `%` would spell the escape that follows it.
            ("a%252F", "a%2F"),
            ("p?q=%252F", "p?q=%2F"),
            ("a%25%00", "a%"),
            ("p?q=%2F", "p?q=/"),
            ("p?q=a?b", "p?q=a%3Fb"),
            ("p?q=a%26b", "p?q=a&b"),
            ("p?q=a%3Db", "p?q=a=b"),
            ("p?q=a%2Bb", "p?q=a+b"),
            ("p?q=%23", "p?q="),
            ("p?q=%2541", "p?q=%41"),
            // A `%` that starts no escape stays apart from an escaped one, also when
            // decoding what follows it would spell an escape.
            ("a%", "a%25"),
            ("%%32%35", "%25"),
            // Bytes that are not UTF-8 stay the bytes they are.
            ("%ff", "%fe"),
            ("%ff", "%EF%BF%BD"),
        ] {
            assert_ne!(key(a), key(b), "{a} {b}");
        }
    }

    #[test]
    fn a_path_is_shown_the_same_for_every_spelling() {
        for (path, text) in [
            ("a%7Cb", "/a|b"),
            ("a|b", "/a|b"),
            ("caf%c3%a9", "/caf%C3%A9"),
            ("é b", "/%C3%A9%20b"),
            ("a%2fb%25", "/a%2Fb%25"),
            ("100%", "/100%25"),
            ("%4%31", "/%2541"),
            ("a%00%1b", "/a%00%1B"),
            ("a.md/index.html", "/a"),
        ] {
            let key = UrlKey::parse(&format!("https://ex.com/{path}")).expect(path);
            assert_eq!(key.document().path_text(), text, "{path}");
        }
    }
}
