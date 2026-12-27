//! Minimal URI scheme parsing.
//!
//! We only need to split off the leading `scheme://` (or `scheme:`) so the
//! registry can dispatch. Anything fancier (auth, query, fragment) is the
//! driver's problem.

use oxideav_core::{Error, Result};

/// Split a URI into `(scheme, rest)`. Bare paths (no scheme) report scheme
/// `"file"` and `rest = uri`. Path-like inputs that happen to start with
/// `c:` on Windows are treated as bare paths (the second char is `:`, but
/// no `//` follows and the part before `:` is a single ASCII letter).
pub fn split(uri: &str) -> (&str, &str) {
    if let Some(idx) = uri.find(':') {
        let (scheme, rest) = uri.split_at(idx);
        let rest = &rest[1..]; // skip ':'

        // Reject single-letter scheme that looks like a Windows drive letter.
        if scheme.len() == 1 && scheme.chars().next().unwrap().is_ascii_alphabetic() {
            return ("file", uri);
        }

        // Scheme must be ASCII alphanumeric / `+` / `-` / `.`, starting with a letter.
        let valid = !scheme.is_empty()
            && scheme.chars().next().unwrap().is_ascii_alphabetic()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));

        if !valid {
            return ("file", uri);
        }

        // Strip leading `//` from rest if present.
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        return (scheme, rest);
    }
    ("file", uri)
}

/// Case-insensitive scheme comparison per RFC 3986 §3.1: scheme names
/// are case-insensitive and the canonical form is lowercase, so a
/// driver checking "was I invoked on my own scheme?" must accept
/// `FILE:`, `File:`, etc. The registry already normalises the scheme to
/// lowercase for dispatch; this helper keeps the driver-level re-check
/// consistent with that dispatch instead of rejecting URIs the registry
/// legitimately routed.
pub fn scheme_is(scheme: &str, want: &str) -> bool {
    scheme.eq_ignore_ascii_case(want)
}

/// Returns `true` if `uri` starts with an explicit `file:` or `file://`
/// scheme prefix (case-insensitive on the scheme letters). Used to gate
/// percent-decoding to URI-form inputs only — bare paths are passed
/// verbatim so a real file whose name contains `%` is still openable.
pub fn has_file_scheme(uri: &str) -> bool {
    let bytes = uri.as_bytes();
    if bytes.len() < 5 {
        return false;
    }
    bytes[..4].eq_ignore_ascii_case(b"file") && bytes[4] == b':'
}

/// How file paths are written on a system. What a `file:` URI means
/// as a path depends on it: `file:///C:/dir/a` is `C:/dir/a` where
/// paths start with a drive letter and `/C:/dir/a` everywhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStyle {
    /// `/` separates and every absolute path starts with one.
    Posix,
    /// Drive letters, `\\server\share`, and `\` beside `/`.
    Windows,
}

impl PathStyle {
    /// The style of the system this was compiled for.
    pub const HOST: PathStyle = if cfg!(windows) {
        PathStyle::Windows
    } else {
        PathStyle::Posix
    };
}

/// `true` when `s` starts with a drive: a letter, a colon, and then
/// the end or a separator.
fn starts_with_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b.get(2), None | Some(b'/' | b'\\'))
}

/// The path a `file`-driver input names on a system whose paths are
/// written in `style`.
///
/// A bare path (no `file:` prefix) is returned as it is — no
/// percent-decoding, so a literal `%` in a name works. A `file:` URI
/// has its path percent-decoded per RFC 3986 §2.1 and, under
/// [`PathStyle::Windows`], mapped the way RFC 8089 writes local and
/// network files:
///
/// | URI                             | path                    |
/// |---------------------------------|-------------------------|
/// | `file:///C:/dir/a`, `file:/C:/dir/a`, `file://localhost/C:/dir/a` | `C:/dir/a` |
/// | `file://C:/dir/a`, `file://C:\dir\a`, `file:C:/dir/a` | the text after the prefix |
/// | `file://server/share/a`         | `\\server\share\a`      |
/// | `file:////server/share/a`       | `//server/share/a`      |
/// | `file:///dir/a`                 | `/dir/a`                |
/// | `file:dir/a`                    | `dir/a`                 |
///
/// Under [`PathStyle::Posix`] the text after `file:` and an optional
/// `//` is the path.
pub fn local_path(uri_str: &str, style: PathStyle) -> Result<String> {
    if !has_file_scheme(uri_str) {
        return Ok(uri_str.to_string());
    }
    let after = &uri_str[5..];
    let (slashes, body) = match after.strip_prefix("//") {
        Some(body) => (true, body),
        None => (false, after),
    };
    if style == PathStyle::Posix {
        return percent_decode_path(body);
    }
    // `/C:/dir/a` is the URI spelling of `C:/dir/a`.
    let rooted = |path: &str| -> Result<String> {
        let path = percent_decode_path(path)?;
        Ok(match path.strip_prefix('/') {
            Some(rest) if starts_with_drive(rest) => rest.to_string(),
            _ => path,
        })
    };
    if !slashes || body.is_empty() || body.starts_with(['/', '\\']) {
        // No authority, or an empty one.
        return rooted(body);
    }
    let (authority, path) = body.split_at(body.find('/').unwrap_or(body.len()));
    // A path pasted after `file://` as it is (`file://C:\dir\a`): the
    // text up to the first `/` is no host. The drive is looked for in
    // the decoded text, as it is in every other spelling.
    let pasted = percent_decode_path(body)?;
    if starts_with_drive(&pasted) || authority.contains('\\') {
        return Ok(pasted);
    }
    if authority.eq_ignore_ascii_case("localhost") {
        return rooted(path);
    }
    // A file on another machine: `\\server\share\dir\a`.
    Ok(format!(
        "\\\\{}{}",
        percent_decode_path(authority)?,
        percent_decode_path(path)?.replace('/', "\\")
    ))
}

/// Percent-decode a URI path component per RFC 3986 §2.1: every `%HH`
/// triplet (two hexadecimal digits, either case) is replaced by the byte
/// `0xHH`; all other bytes pass through unchanged. Produces a `String`
/// because file paths on every supported host are byte strings whose
/// caller treats them as paths — invalid UTF-8 in the decoded output
/// surfaces here as an error (callers that need raw bytes can drop down
/// to [`percent_decode_bytes`]).
///
/// A `+` is **not** translated to space — that is a
/// `application/x-www-form-urlencoded` convention, not the RFC 3986
/// general-URI rule.
pub fn percent_decode_path(s: &str) -> Result<String> {
    let bytes = percent_decode_bytes(s)?;
    String::from_utf8(bytes).map_err(|e| {
        Error::invalid(format!(
            "percent-decoded path is not valid UTF-8: {}",
            e.utf8_error()
        ))
    })
}

/// Lower-level percent-decoder returning raw bytes. Same grammar as
/// [`percent_decode_path`] but without the trailing UTF-8 validation
/// step. Currently used internally; exposed for future drivers that
/// need to handle paths that may not be UTF-8.
pub fn percent_decode_bytes(s: &str) -> Result<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err(Error::invalid(format!(
                    "percent-encoding truncated at offset {i}"
                )));
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(|| {
                Error::invalid(format!(
                    "percent-encoding: non-hex digit {:?}",
                    bytes[i + 1] as char
                ))
            })?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(|| {
                Error::invalid(format!(
                    "percent-encoding: non-hex digit {:?}",
                    bytes[i + 2] as char
                ))
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_paths_are_paths_as_they_are() {
        for style in [PathStyle::Posix, PathStyle::Windows] {
            for path in [
                "/tmp/x.mp4",
                "rel/x.mp4",
                "Cargo.toml",
                "/tmp/100%-cpu.log",
                "/tmp/a%20b",
                r"C:\dir\a.m3u8",
                "C:/dir/a.m3u8",
                r"\\server\share\a.m3u8",
                r"\\?\C:\dir\a.m3u8",
                r"dir\a.m3u8",
                "stream",
                "",
            ] {
                assert_eq!(local_path(path, style).unwrap(), path, "{style:?}");
            }
        }
    }

    #[test]
    fn file_uris_on_posix() {
        for (uri, path) in [
            ("file:///tmp/x.mp4", "/tmp/x.mp4"),
            ("FILE:///tmp/x.mp4", "/tmp/x.mp4"),
            ("file:/tmp/x.mp4", "/tmp/x.mp4"),
            ("file:relative", "relative"),
            ("file://relative/x", "relative/x"),
            ("file:///tmp/foo%20bar.txt", "/tmp/foo bar.txt"),
            // A drive letter means nothing here.
            ("file:///C:/dir/a.m3u8", "/C:/dir/a.m3u8"),
            ("file://", ""),
            ("file:", ""),
        ] {
            assert_eq!(local_path(uri, PathStyle::Posix).unwrap(), path, "{uri}");
        }
        assert!(local_path("file:///tmp/%F", PathStyle::Posix).is_err());
    }

    #[test]
    fn file_uris_on_windows() {
        for (uri, path) in [
            // RFC 8089: a local file, with or without the empty host.
            ("file:///C:/dir/a.m3u8", "C:/dir/a.m3u8"),
            ("File:///c:/dir/stream", "c:/dir/stream"),
            ("file:/C:/dir/a.m3u8", "C:/dir/a.m3u8"),
            ("file://localhost/C:/dir/a.m3u8", "C:/dir/a.m3u8"),
            ("file://LOCALHOST/C:/dir/a.m3u8", "C:/dir/a.m3u8"),
            ("file:///C:/My%20Media/a%231.ts", "C:/My Media/a#1.ts"),
            ("file:///C:", "C:"),
            ("file:///C%3A/dir/a.ts", "C:/dir/a.ts"),
            // A path pasted after the prefix as it is.
            ("file://C:/dir/a.m3u8", "C:/dir/a.m3u8"),
            (r"file://C:\dir\a.m3u8", r"C:\dir\a.m3u8"),
            (r"file://C:\dir/sub/a.m3u8", r"C:\dir/sub/a.m3u8"),
            (r"file://\\?\C:\dir\a.m3u8", r"\\?\C:\dir\a.m3u8"),
            (r"file://\\server\share\a.m3u8", r"\\server\share\a.m3u8"),
            (r"file://dir\a.m3u8", r"dir\a.m3u8"),
            ("file:C:/dir/a.m3u8", "C:/dir/a.m3u8"),
            (r"file:C:\dir\a.m3u8", r"C:\dir\a.m3u8"),
            // A file on another machine.
            ("file://server/share/a.m3u8", r"\\server\share\a.m3u8"),
            (
                "file://server/share/d/My%20a.ts",
                r"\\server\share\d\My a.ts",
            ),
            ("file:////server/share/a.m3u8", "//server/share/a.m3u8"),
            // No drive: relative to the current one, or to the
            // current directory.
            ("file:///dir/a.m3u8", "/dir/a.m3u8"),
            ("file:/dir/a.m3u8", "/dir/a.m3u8"),
            ("file:dir/a.m3u8", "dir/a.m3u8"),
            ("file:stream", "stream"),
            // A name that only looks like a drive is a name.
            ("file:///C:x/a", "/C:x/a"),
            ("file:///CD:/a", "/CD:/a"),
            ("file://", ""),
            ("file:", ""),
        ] {
            assert_eq!(local_path(uri, PathStyle::Windows).unwrap(), path, "{uri}");
        }
        assert!(local_path("file:///C:/%F", PathStyle::Windows).is_err());
        assert!(local_path("file://server/%ZZ", PathStyle::Windows).is_err());
    }

    #[test]
    fn the_host_has_one_of_the_two_styles() {
        assert_eq!(PathStyle::HOST == PathStyle::Windows, cfg!(windows));
        assert_eq!(
            local_path("file:///tmp/x", PathStyle::HOST).unwrap(),
            "/tmp/x"
        );
    }

    #[test]
    fn bare_path() {
        assert_eq!(split("/tmp/x.mp4"), ("file", "/tmp/x.mp4"));
        assert_eq!(split("relative/x.mp4"), ("file", "relative/x.mp4"));
        assert_eq!(split("Cargo.toml"), ("file", "Cargo.toml"));
    }

    #[test]
    fn file_scheme() {
        assert_eq!(split("file:///tmp/x.mp4"), ("file", "/tmp/x.mp4"));
        assert_eq!(split("file:relative"), ("file", "relative"));
    }

    #[test]
    fn http_scheme() {
        assert_eq!(
            split("https://example.com/a.mp4"),
            ("https", "example.com/a.mp4")
        );
        assert_eq!(
            split("http://example.com:8080/a"),
            ("http", "example.com:8080/a")
        );
    }

    #[test]
    fn windows_drive_letter_is_bare_path() {
        assert_eq!(
            split("C:\\Users\\file.mp4"),
            ("file", "C:\\Users\\file.mp4")
        );
    }

    #[test]
    fn scheme_is_case_insensitive() {
        assert!(scheme_is("file", "file"));
        assert!(scheme_is("FILE", "file"));
        assert!(scheme_is("File", "file"));
        assert!(scheme_is("MEM", "mem"));
        assert!(scheme_is("Data", "data"));
        assert!(!scheme_is("files", "file"));
        assert!(!scheme_is("fil", "file"));
        assert!(!scheme_is("", "file"));
    }

    #[test]
    fn has_file_scheme_basic() {
        assert!(has_file_scheme("file:///tmp/x"));
        assert!(has_file_scheme("file:rel"));
        // Case-insensitive on the scheme letters per RFC 3986 §3.1.
        assert!(has_file_scheme("FILE:///tmp/x"));
        assert!(has_file_scheme("File:///tmp/x"));
        // Bare path: no scheme prefix.
        assert!(!has_file_scheme("/tmp/x"));
        assert!(!has_file_scheme("Cargo.toml"));
        // Different scheme.
        assert!(!has_file_scheme("mem://x"));
        assert!(!has_file_scheme("data:,abc"));
        // Too short to start with `file:`.
        assert!(!has_file_scheme(""));
        assert!(!has_file_scheme("file"));
    }

    #[test]
    fn percent_decode_no_escapes_passthrough() {
        assert_eq!(percent_decode_path("/tmp/x.mp4").unwrap(), "/tmp/x.mp4");
        assert_eq!(percent_decode_path("").unwrap(), "");
    }

    #[test]
    fn percent_decode_space() {
        // RFC 3986 §2.1 — `%20` is the canonical encoding of a space.
        assert_eq!(
            percent_decode_path("/tmp/foo%20bar.txt").unwrap(),
            "/tmp/foo bar.txt"
        );
    }

    #[test]
    fn percent_decode_mixed_case_hex() {
        // The two hex digits may be in either case per RFC 3986 §2.1.
        // `%2f` and `%2F` both decode to `/`.
        assert_eq!(percent_decode_path("%2f%2F").unwrap(), "//");
        // `%41` (uppercase hex) and `%61` (lowercase hex) round-trip to
        // ASCII `A` and `a`.
        assert_eq!(percent_decode_path("%41%61").unwrap(), "Aa");
        // Lowercase `%6a` should equal uppercase `%6A` (both → `j`).
        assert_eq!(
            percent_decode_path("%6a").unwrap(),
            percent_decode_path("%6A").unwrap()
        );
    }

    #[test]
    fn percent_decode_utf8_multibyte() {
        // A UTF-8 multibyte sequence — "Привет" (Russian "hi") encodes as
        // %D0%9F%D1%80%D0%B8%D0%B2%D0%B5%D1%82.
        assert_eq!(
            percent_decode_path("%D0%9F%D1%80%D0%B8%D0%B2%D0%B5%D1%82").unwrap(),
            "Привет"
        );
    }

    #[test]
    fn percent_decode_plus_is_not_space() {
        // `+` is the urlencoded-form convention, not the URI rule.
        assert_eq!(percent_decode_path("/tmp/a+b.txt").unwrap(), "/tmp/a+b.txt");
    }

    #[test]
    fn percent_decode_truncated_rejected() {
        assert!(percent_decode_path("/tmp/%F").is_err());
        assert!(percent_decode_path("%").is_err());
    }

    #[test]
    fn percent_decode_bad_hex_rejected() {
        assert!(percent_decode_path("%ZZ").is_err());
        assert!(percent_decode_path("%2G").is_err());
    }

    #[test]
    fn percent_decode_invalid_utf8_rejected() {
        // 0xFF is not valid UTF-8.
        assert!(percent_decode_path("%FF").is_err());
    }

    #[test]
    fn percent_decode_bytes_accepts_invalid_utf8() {
        // The byte-level decoder doesn't validate UTF-8.
        let v = percent_decode_bytes("%FF%00%7E").unwrap();
        assert_eq!(v, [0xff, 0x00, 0x7e]);
    }
}
