//! The checks of a `CastUrl` call (REQ-WEB-001, trust boundary B1): the URL, the kind, the headers of REQ-WEB-030
//! and the options. The caller is the native host of sjurygg2go, but the URL and the headers come from a web page.

use std::collections::HashMap;
use std::fmt;

use hyper::Uri;
use hyper::header::{HeaderName, HeaderValue};
use sjurygg_core::device::sanitize_device_text;
use sjurygg_dbus::Error;
use zbus::OwnedVariant;

/// The longest URL and page URL (as sjurygg2go).
pub const MAX_URL: usize = 8 * 1024;
/// The longest value of one header (as sjurygg2go).
pub const MAX_HEADER_VALUE: usize = 16 * 1024;
/// The largest start position, in seconds (about 115 days).
pub const MAX_START: f64 = 1e7;
/// The headers that the caller can give (REQ-WEB-030), in lower case.
pub const HEADER_NAMES: [&str; 4] = ["cookie", "referer", "origin", "user-agent"];
/// The option keys of `CastUrl`. sjurygg2go sends these three (`cast.url` in its `host/src/proto.rs`).
pub const OPTION_KEYS: [&str; 3] = ["title", "page_url", "start"];

/// The "bad ports" of the Fetch standard (section "Port blocking"). A URL with one of them is
/// refused (REQ-WEB-011).
pub const BAD_PORTS: [u16; 83] = [
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
    102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427,
    465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990,
    993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667,
    6668, 6669, 6679, 6697, 10080,
];

/// What the URL points to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A direct media file.
    File,
    /// An HLS playlist.
    Hls,
}

/// A checked `http` or `https` URL without a fragment.
#[derive(Clone, PartialEq, Eq)]
pub struct WebUrl {
    pub uri: Uri,
    pub https: bool,
    /// The host as in the URL: a name in lower case, an IPv4 address, or an IPv6 address in brackets.
    pub host: String,
    pub port: u16,
}

/// The path and query can hold a signed token: a log line shows only the scheme, host and port.
impl fmt::Debug for WebUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.https { "https" } else { "http" };
        write!(f, "{scheme}://{}:{}/…", self.host, self.port)
    }
}

/// The headers of one cast (REQ-WEB-030). Only in memory; `Debug` shows the names, never a value.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Headers(pub Vec<(HeaderName, HeaderValue)>);

impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(n, _)| n.as_str()))
            .finish()
    }
}

/// A checked `CastUrl` call.
#[derive(Debug, Clone, PartialEq)]
pub struct WebItem {
    pub url: WebUrl,
    pub kind: Kind,
    pub headers: Headers,
    pub title: String,
    /// The `http` or `https` page URL. `None`: none given, or another scheme (a `file:` page). Then the page counts
    /// as public (REQ-WEB-020).
    pub page: Option<WebUrl>,
    /// Seconds. `None`: from the start (or live).
    pub start: Option<f64>,
    /// REQ-WEB-050: the YouTube video ID of `CastYouTube`, checked by [`crate::youtube::check`]. The item then plays
    /// in the YouTube app of the device, not through the relay.
    pub youtube: Option<String>,
}

/// `start` is finite ([`check`]), so equality is total.
impl Eq for WebItem {}

/// Checks the URL of a web video: at most [`MAX_URL`] bytes of printable ASCII, `http` or `https`, a host, no user
/// name or password, no port of [`BAD_PORTS`]. The fragment is dropped. The error is a fixed text: it never holds
/// the URL.
pub fn check_url(s: &str) -> Result<WebUrl, &'static str> {
    if s.len() > MAX_URL {
        return Err("the URL is longer than 8 KiB");
    }
    if !s.bytes().all(|b| b.is_ascii_graphic()) || s.contains('\\') {
        return Err("the URL has a character that is not printable ASCII, or a backslash");
    }
    let s = s.split('#').next().unwrap_or_default();
    let uri: Uri = s.parse().map_err(|_| "the URL does not parse")?;
    let https = match uri.scheme_str().map(str::to_ascii_lowercase).as_deref() {
        Some("https") => true,
        Some("http") => false,
        _ => return Err("the URL is not http or https"),
    };
    let authority = uri.authority().ok_or("the URL has no host")?;
    if authority.as_str().contains('@') {
        return Err("the URL has a user name or a password");
    }
    let host = authority.host().to_ascii_lowercase();
    if host.is_empty() || host == "[]" {
        return Err("the URL has no host");
    }
    let port = match authority.port_u16() {
        Some(p) => p,
        None if authority.as_str().ends_with(':') => return Err("the URL has an empty port"),
        None if https => 443,
        None => 80,
    };
    if BAD_PORTS.contains(&port) {
        return Err("the port of the URL is blocked (Fetch bad ports)");
    }
    Ok(WebUrl {
        uri,
        https,
        host,
        port,
    })
}

/// Checks the headers: only [`HEADER_NAMES`], each name once, each value at most [`MAX_HEADER_VALUE`] bytes and a
/// valid header value without control characters.
pub fn check_headers(headers: HashMap<String, String>) -> Result<Headers, Error> {
    let mut out: Vec<(HeaderName, HeaderValue)> = Vec::new();
    let mut names: Vec<_> = headers.into_iter().collect();
    names.sort();
    for (name, value) in names {
        let lower = name.to_ascii_lowercase();
        if !HEADER_NAMES.contains(&lower.as_str()) {
            return Err(Error::InvalidArgument(format!(
                "header {:?} is not one of {}",
                name.chars().take(64).collect::<String>(),
                HEADER_NAMES.join(", ")
            )));
        }
        // The value is never in an error: it can be a cookie.
        if value.len() > MAX_HEADER_VALUE || value.chars().any(char::is_control) {
            return Err(Error::InvalidArgument(format!(
                "header {lower} is longer than 16 KiB or has a control character"
            )));
        }
        let v = HeaderValue::from_str(&value)
            .map_err(|_| Error::InvalidArgument(format!("header {lower} is not a valid value")))?;
        let n = HeaderName::from_static(
            HEADER_NAMES
                .iter()
                .find(|h| **h == lower)
                .copied()
                .unwrap_or("cookie"),
        );
        if out.iter().any(|(o, _)| *o == n) {
            return Err(Error::InvalidArgument(format!(
                "header {lower} is there twice"
            )));
        }
        out.push((n, v));
    }
    Ok(Headers(out))
}

/// The whole call. A refused URL is [`Error::UrlRefused`]; a wrong kind, header or option is
/// [`Error::InvalidArgument`].
pub fn check(
    url: &str,
    kind: &str,
    headers: HashMap<String, String>,
    options: HashMap<String, OwnedVariant>,
) -> Result<WebItem, Error> {
    let url = check_url(url).map_err(|e| Error::UrlRefused(e.into()))?;
    let kind = match kind {
        "file" => Kind::File,
        "hls" => Kind::Hls,
        "dash" => {
            return Err(Error::UrlRefused(
                "DASH manifests are not supported yet (REQ-WEB-080)".into(),
            ));
        }
        k => {
            return Err(Error::InvalidArgument(format!(
                "kind {:?}: not file or hls",
                k.chars().take(32).collect::<String>()
            )));
        }
    };
    let headers = check_headers(headers)?;
    let (title, page, start) = check_options(options, &OPTION_KEYS)?;
    Ok(WebItem {
        url,
        kind,
        headers,
        title,
        page,
        start,
        youtube: None,
    })
}

/// The options `title`, `page_url` and `start`, when `keys` has them. Another key is [`Error::InvalidArgument`].
pub fn check_options(
    mut options: HashMap<String, OwnedVariant>,
    keys: &[&str],
) -> Result<(String, Option<WebUrl>, Option<f64>), Error> {
    if let Some(k) = options.keys().find(|k| !keys.contains(&k.as_str())) {
        return Err(Error::InvalidArgument(format!(
            "option {:?} is not one of {}",
            k.chars().take(64).collect::<String>(),
            keys.join(", ")
        )));
    }
    let text =
        |options: &mut HashMap<String, OwnedVariant>, key: &str| -> Result<Option<String>, Error> {
            options
                .remove(key)
                .map(|v| {
                    String::try_from(v)
                        .map_err(|_| Error::InvalidArgument(format!("option {key}: not a string")))
                })
                .transpose()
        };
    // The title comes from a web page, and goes to MPRIS, the receiver and the notifications: cleaned once here, as a
    // file name in `Cast`. Empty after that is as no title.
    let title = sanitize_device_text(&text(&mut options, "title")?.unwrap_or_default());
    // The page URL is only for REQ-WEB-020: a `file:` page is allowed, and counts as public.
    let page = match text(&mut options, "page_url")? {
        Some(p) if p.len() > MAX_URL || p.chars().any(char::is_control) => {
            return Err(Error::InvalidArgument(
                "option page_url is longer than 8 KiB or has a control character".into(),
            ));
        }
        Some(p) => check_url(&p).ok(),
        None => None,
    };
    let start = match options.remove("start") {
        None => None,
        Some(v) => match f64::try_from(v) {
            Ok(s) if s.is_finite() && (0.0..=MAX_START).contains(&s) => Some(s),
            _ => {
                return Err(Error::InvalidArgument(
                    "option start: not a number of seconds from 0 to 10000000".into(),
                ));
            }
        },
    };
    Ok((title, page, start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Variant;

    fn opts(v: &[(&str, Variant<'_>)]) -> HashMap<String, OwnedVariant> {
        v.iter()
            .map(|(k, v)| {
                (
                    (*k).to_owned(),
                    v.try_to_owned().unwrap_or_else(|_| OwnedVariant::from(0u8)),
                )
            })
            .collect()
    }

    fn hdr(v: &[(&str, &str)]) -> HashMap<String, String> {
        v.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// UT-WEB-001: the URL checks.
    #[test]
    fn ut_web_001_url() {
        let ok = |s: &str| check_url(s).map(|u| (u.https, u.host, u.port, u.uri.to_string()));
        assert_eq!(
            ok("https://Cdn.Example.com/v.mp4?sig=1#t=5"),
            Ok((
                true,
                "cdn.example.com".into(),
                443,
                "https://Cdn.Example.com/v.mp4?sig=1".into()
            ))
        );
        assert_eq!(
            ok("HTTP://a.b:8080/x").map(|u| (u.0, u.2)),
            Ok((false, 8080))
        );
        assert_eq!(
            ok("http://[2001:db8::1]/x").map(|u| u.1),
            Ok("[2001:db8::1]".into())
        );
        for bad in [
            "file:///etc/passwd",
            "ftp://a.b/x",
            "data:video/mp4,xx",
            "javascript:alert(1)",
            "//a.b/x",
            "/x",
            "http://",
            "http://user:pw@a.b/x",
            "http://user@a.b/x",
            "http://a.b:6000/x",
            "http://a.b:0/x",
            "https://a.b:25/x",
            "http://a.b:/x",
            "http://a.b/ x",
            "http://a.b/\u{7f}",
            "http://a.b/\\x",
            "http://bücher.de/x",
            "http://a.b/\u{202e}x",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
        assert!(check_url(&format!("http://a.b/{}", "x".repeat(MAX_URL))).is_err());
        // The error never holds the URL.
        let e = check(
            "ftp://a.b/secret-token",
            "file",
            HashMap::new(),
            HashMap::new(),
        )
        .err()
        .map(|e| format!("{e:?}"))
        .unwrap_or_default();
        assert!(
            e.contains("UrlRefused") && !e.contains("secret-token"),
            "{e}"
        );
        // Debug shows no path or query.
        let u = check_url("https://a.b/p?token=secret").map(|u| format!("{u:?}"));
        assert_eq!(u.as_deref(), Ok("https://a.b:443/…"));
    }

    /// UT-WEB-001: kind, headers and options.
    #[test]
    fn ut_web_001_call() {
        let url = "https://a.b/v.m3u8";
        let item = check(
            url,
            "hls",
            hdr(&[("Cookie", "id=secret"), ("referer", "https://p.b/")]),
            opts(&[
                ("title", Variant::from("Ep 1\n\u{7}")),
                ("page_url", Variant::from("https://p.b/watch")),
                ("start", Variant::from(12.5)),
            ]),
        );
        let Ok(item) = item else {
            panic!("{item:?}");
        };
        assert_eq!(item.kind, Kind::Hls);
        assert_eq!(item.title, "Ep 1");
        assert_eq!(item.start, Some(12.5));
        assert_eq!(item.page.map(|p| p.host), Some("p.b".into()));
        assert_eq!(format!("{:?}", item.headers), r#"["cookie", "referer"]"#);
        assert!(
            !format!(
                "{:?}",
                check(url, "file", hdr(&[("cookie", "id=secret")]), HashMap::new())
            )
            .contains("secret")
        );
        // A file: page counts as public; no page is also allowed.
        let page = |p: &str| {
            check(
                url,
                "file",
                HashMap::new(),
                opts(&[("page_url", Variant::from(p))]),
            )
            .map(|i| i.page)
        };
        assert!(matches!(page("file:///home/u/a.html"), Ok(None)));
        let none = check(url, "file", HashMap::new(), HashMap::new());
        assert!(matches!(
            none,
            Ok(WebItem {
                page: None,
                start: None,
                ..
            })
        ));
        let invalid = |kind: &str, h: HashMap<String, String>, o: HashMap<String, OwnedVariant>| {
            matches!(check(url, kind, h, o), Err(Error::InvalidArgument(_)))
        };
        assert!(matches!(
            check(url, "dash", HashMap::new(), HashMap::new()),
            Err(Error::UrlRefused(_))
        ));
        assert!(invalid("mp4", HashMap::new(), HashMap::new()));
        for h in [
            hdr(&[("Authorization", "x")]),
            hdr(&[("Host", "x")]),
            hdr(&[("cookie", "a\r\nX-Evil: 1")]),
            hdr(&[("cookie", "a\u{0}")]),
            hdr(&[("cookie", "a"), ("Cookie", "b")]),
            hdr(&[("cookie", &"x".repeat(MAX_HEADER_VALUE + 1))]),
            hdr(&[("user-agent", "a\u{7f}")]),
        ] {
            assert!(invalid("file", h.clone(), HashMap::new()), "{:?}", h.keys());
        }
        assert!(!invalid(
            "file",
            hdr(&[("cookie", &"x".repeat(MAX_HEADER_VALUE))]),
            HashMap::new()
        ));
        for o in [
            opts(&[("live", Variant::from(true))]),
            opts(&[("title", Variant::from(5u32))]),
            opts(&[("start", Variant::from(-1.0))]),
            opts(&[("start", Variant::from(f64::NAN))]),
            opts(&[("start", Variant::from(f64::INFINITY))]),
            opts(&[("start", Variant::from(1e8))]),
            opts(&[("start", Variant::from("5"))]),
            opts(&[(
                "page_url",
                Variant::from(format!("https://a.b/{}", "x".repeat(MAX_URL))),
            )]),
            opts(&[("page_url", Variant::from("https://a.b/\n"))]),
        ] {
            assert!(invalid("file", HashMap::new(), o.clone()), "{:?}", o.keys());
        }
        // The title: no bidi, zero-width, line or paragraph separator character, and at most 256 characters.
        let title = |t: &str| {
            check(
                url,
                "file",
                HashMap::new(),
                opts(&[("title", Variant::from(t))]),
            )
            .map(|i| i.title)
            .unwrap_or_else(|e| format!("{e:?}"))
        };
        assert_eq!(
            title("\u{202e}Ep\u{2066} 1\u{200b}\u{2028}\u{2029}電"),
            "Ep 1電"
        );
        assert_eq!(title("\u{202e}\u{200b}\n"), "");
        assert_eq!(title(&"é".repeat(266)), "é".repeat(256));
        // `CastYouTube` uses the same check: an empty title then becomes the video ID.
        let youtube = |t: &str| {
            crate::youtube::check("a_b-C123456", opts(&[("title", Variant::from(t))]))
                .map(|i| i.title)
                .unwrap_or_else(|e| format!("{e:?}"))
        };
        assert_eq!(youtube("\u{202e}\u{200b}"), "a_b-C123456");
        assert_eq!(youtube("a\u{202e}b"), "ab");
    }
}
