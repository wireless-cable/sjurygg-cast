//! The relay of a web video (REQ-WEB-010): the receiver gets only the token URL of the daemon, and the daemon
//! fetches each request through [`Fetcher`]. A direct file passes through with its `Range`. An HLS playlist is
//! fetched, checked and rewritten: each URI in it becomes a name `u<n>` under the same token, and the daemon keeps
//! the absolute URL of each name. `ffmpeg` never sees a web URL.
//!
//! A body is a playlist when its first characters are `#EXTM3U`, also in UTF-16 or UTF-32 with a byte order
//! mark, whatever its type and its name say: the receiver never gets a playlist that the relay did not rewrite.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use hyper::body::Incoming;

use crate::webfetch::{Fetcher, join};
use crate::weburl::{Kind, WebItem, WebUrl, check_url};

/// The name of the top playlist of an HLS item: `/t/<token>/p`. The rewritten URIs are relative names next to it.
pub const PLAYLIST: &str = "p";
/// The largest playlist, in bytes.
const MAX_PLAYLIST: usize = 2 * 1024 * 1024;
/// The most time to get a whole playlist.
const PLAYLIST_TIME: Duration = Duration::from_secs(20);
/// The most time between two parts of a body from the web server.
const IDLE: Duration = Duration::from_secs(30);
/// The bytes that the relay reads before it decides if a body is a playlist.
const SNIFF: usize = 64;
/// The most names of one item, and the most bytes of their URLs. A live playlist adds names; each
/// URL gets at most four names (see [`Names`]).
const MAX_NAMES: usize = 200_000;
const MAX_NAME_BYTES: usize = 16 * 1024 * 1024;
/// The most lines of one playlist.
const MAX_LINES: usize = 50_000;
/// Bytes in one playlist line: a URL of [`MAX_URL`](crate::weburl::MAX_URL) and a margin (a signed
/// segment URL can have 8 KiB). Attributes in one attribute list: the cap that stops work that grows with the
/// square of a line. A playlist never needs more.
const MAX_LINE: usize = crate::weburl::MAX_URL + 1024;
const MAX_ATTRS: usize = 64;
/// The response headers that pass from the web server to the receiver. No other header passes: no `Set-Cookie`.
/// The relay sets the type itself.
const PASS: [header::HeaderName; 3] = [
    header::CONTENT_LENGTH,
    header::CONTENT_RANGE,
    header::ACCEPT_RANGES,
];

/// One web item of a session.
pub struct Relay {
    item: Arc<WebItem>,
    fetcher: Arc<Fetcher>,
    /// REQ-WEB-020, from the page URL, once for the item: the right of the item URL to a private address.
    private: bool,
    /// Shared with the playlist rewrite, which runs in `spawn_blocking`.
    names: Arc<Mutex<Names>>,
    /// The last failure of the relay for the item, as a text for the user. No host and no URL.
    last_fail: LastFail,
}

/// The text of the last failure of a [`Relay`]: a session reads it for the item error (sjurygg2go: the receiver
/// only says "Internal"). A later answer that is not a failure clears it.
pub type LastFail = Arc<Mutex<Option<String>>>;

/// A response extension: the status code of the web server for a [`Fail`].
#[derive(Clone, Copy)]
struct Upstream(u16);

/// Each checked URL is kept once for its use as a playlist and once for all other uses: a variant or a rendition
/// always has a `.m3u8` name, also when the URL was a key or a segment before. It is also kept once for each right to a
/// private address (REQ-WEB-020): a name has the right of the playlists that it is in, and another playlist cannot
/// change it. The key of the index has a clone of the `Uri`, which shares the bytes, `true` for a playlist, and the
/// right.
#[derive(Default)]
struct Names {
    /// Each URL with the ending of its name, from the first use of its kind, and its right to a private address.
    urls: Vec<(WebUrl, Ext, bool)>,
    index: HashMap<(hyper::Uri, bool, bool), usize>,
    bytes: usize,
}

/// The start of a body, the rest of it, and whether it is a playlist.
struct Sniffed {
    start: Vec<u8>,
    rest: Option<Incoming>,
    playlist: bool,
}

const MAGIC: &[u8] = b"#EXTM3U";

/// The start of `b` after the bytes that a player can skip: bytes up to 0x20, byte order marks (U+FEFF) and
/// Unicode white space (`char::is_whitespace`, for example U+00A0 and U+3000). Players trim this prefix (Shaka
/// `trim()`, ExoPlayer `isWhitespace`).
fn skip_start(mut b: &[u8]) -> &[u8] {
    loop {
        let n = match b {
            [c, ..] if *c <= 0x20 => 1,
            // Only the first character: at most 4 bytes.
            _ => match b[..b.len().min(4)]
                .utf8_chunks()
                .next()
                .and_then(|c| c.valid().chars().next())
            {
                Some(c) if c == '\u{feff}' || c.is_whitespace() => c.len_utf8(),
                _ => return b,
            },
        };
        b = &b[n..];
    }
}

/// The text of `b` in UTF-8 when it starts with a UTF-16 byte order mark: a player that reads a playlist as web text
/// decodes it. NUL characters go, so this reads UTF-32 too.
fn wide_text(b: &[u8]) -> Option<String> {
    let unit = match b {
        [0xFF, 0xFE, ..] => u16::from_le_bytes,
        [0xFE, 0xFF, ..] => u16::from_be_bytes,
        _ => return None,
    };
    let units = b[2..].as_chunks().0.iter().map(|c| unit(*c));
    Some(
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .filter(|&c| c != '\0')
            .collect(),
    )
}

/// Is `start` the start of a playlist? `None`: more bytes are necessary. `ended`: the body has no more bytes.
/// A UTF-16 byte order mark alone does not make a playlist: MPEG audio, a key, an encrypted segment and a range of a
/// file can start with the same two bytes.
fn decide(start: &[u8], ended: bool) -> Option<bool> {
    let r = skip_start(start);
    // The first byte of a mark.
    if !ended && matches!(r, [0xFF | 0xFE]) {
        return None;
    }
    let wide = wide_text(r);
    let r = wide.as_ref().map_or(r, |t| skip_start(t.as_bytes()));
    // The start of a character that the next bytes complete: it can be white space or a BOM.
    if !ended
        && std::str::from_utf8(r).is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none())
    {
        return None;
    }
    if r.len() >= MAGIC.len() {
        Some(r.starts_with(MAGIC))
    } else if !MAGIC.starts_with(r) || ended {
        // Not a playlist, or a body too short for one.
        Some(false)
    } else {
        None
    }
}

/// Bytes that [`part_type`] reads.
const TYPE_BYTES: usize = 8;

/// The type of a part of an HLS stream that is not a playlist, from its first bytes: MPEG-TS, an MP4 box, ADTS
/// or ID3 (packed audio), else (a key) `application/octet-stream`.
fn part_type(b: &[u8]) -> &'static str {
    match b {
        [0x47, ..] => "video/mp2t",
        [_, _, _, _, b'f', b't', b'y', b'p', ..]
        | [_, _, _, _, b's', b't', b'y', b'p', ..]
        | [_, _, _, _, b'm', b'o', b'o', b'f', ..]
        | [_, _, _, _, b's', b'i', b'd', b'x', ..] => "video/mp4",
        // ADTS: sync 0xFFF and layer 00 (MP3 has another layer). An ID3 tag starts a packed audio segment of HLS.
        [0xFF, b1, ..] if b1 & 0xF6 == 0xF0 => "audio/aac",
        [b'I', b'D', b'3', ..] => "audio/aac",
        _ => "application/octet-stream",
    }
}

/// Reads until [`decide`] knows, and a body that is not a playlist has [`TYPE_BYTES`] bytes or ends. When the
/// first [`SNIFF`] bytes do not decide, the body counts as a playlist: the playlist check then refuses it. Blank bytes
/// with a NUL are media (silence, padding): NUL is not white space for a player, so it does not skip them.
async fn sniff(mut body: Incoming) -> Result<Sniffed, &'static str> {
    let mut start = Vec::new();
    loop {
        if let Some(playlist) = decide(&start, false).filter(|&p| p || start.len() >= TYPE_BYTES) {
            return Ok(Sniffed {
                start,
                rest: Some(body),
                playlist,
            });
        }
        if start.len() >= SNIFF {
            let media = start.contains(&0) && start.iter().all(|&b| b <= 0x20);
            return Ok(Sniffed {
                start,
                rest: Some(body),
                playlist: !media,
            });
        }
        match next_data(&mut body).await? {
            Some(d) => start.extend_from_slice(&d),
            None => {
                let playlist = decide(&start, true).unwrap_or(true);
                return Ok(Sniffed {
                    start,
                    rest: None,
                    playlist,
                });
            }
        }
    }
}

/// The next data of `body`, with the idle limit. `Ok(None)`: the end.
async fn next_data(body: &mut Incoming) -> Result<Option<Bytes>, &'static str> {
    loop {
        match tokio::time::timeout(IDLE, body.frame()).await {
            Err(_) => return Err("the web server sent no data for 30 s"),
            Ok(None) => return Ok(None),
            Ok(Some(Err(_))) => return Err("the body broke off"),
            Ok(Some(Ok(f))) => {
                if let Ok(d) = f.into_data() {
                    return Ok(Some(d));
                }
            }
        }
    }
}

/// The body for the receiver: the start, then the rest with the idle limit. An empty start sends no frame.
fn stream(s: Sniffed) -> Body {
    let first = futures_util::stream::iter(
        (!s.start.is_empty()).then(|| Ok::<_, std::io::Error>(Bytes::from(s.start))),
    );
    let rest = futures_util::stream::unfold(s.rest, |b| async move {
        let mut b = b?;
        match next_data(&mut b).await {
            Ok(Some(d)) => Some((Ok(d), Some(b))),
            Ok(None) => None,
            Err(e) => Some((Err(std::io::Error::other(e)), None)),
        }
    });
    Body::from_stream(futures_util::StreamExt::chain(first, rest))
}

/// One plain byte range: `bytes=a-b`, `bytes=a-` or `bytes=-b`.
fn plain_range(r: &str) -> bool {
    let digits = |d: &str| d.len() <= 19 && d.bytes().all(|b| b.is_ascii_digit());
    r.strip_prefix("bytes=")
        .and_then(|v| v.split_once('-'))
        .is_some_and(|(a, b)| digits(a) && digits(b) && !(a.is_empty() && b.is_empty()))
}

/// A response extension: the body is a playlist of the relay, which is not data of the video (REQ-CST-008: a live
/// web server that stopped sends playlists, but no segments).
#[derive(Clone, Copy)]
pub struct NotVideoData;

/// The ending of a name: a player guesses the format of a part from it (Shaka: from the ending or the type).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ext {
    /// A key: no ending.
    Key,
    /// A variant or rendition playlist.
    M3u8,
    /// The init section of `EXT-X-MAP`.
    Mp4,
    /// A segment of a media playlist with `EXT-X-MAP` (fMP4).
    M4s,
    /// A segment: MPEG-TS, or audio by the ending of its path.
    Ts,
    Aac,
    Ac3,
    Ec3,
    Mp3,
}

impl Ext {
    const ALL: [Ext; 9] = [
        Ext::Key,
        Ext::M3u8,
        Ext::Mp4,
        Ext::M4s,
        Ext::Ts,
        Ext::Aac,
        Ext::Ac3,
        Ext::Ec3,
        Ext::Mp3,
    ];

    fn suffix(self) -> &'static str {
        match self {
            Ext::Key => "",
            Ext::M3u8 => ".m3u8",
            Ext::Mp4 => ".mp4",
            Ext::M4s => ".m4s",
            Ext::Ts => ".ts",
            Ext::Aac => ".aac",
            Ext::Ac3 => ".ac3",
            Ext::Ec3 => ".ec3",
            Ext::Mp3 => ".mp3",
        }
    }

    /// A segment: `.m4s` in a playlist with `EXT-X-MAP`, an audio ending when the path has it, else `.ts`.
    fn segment(u: &WebUrl, map: bool) -> Ext {
        if map {
            return Ext::M4s;
        }
        let path = u.uri.path().to_ascii_lowercase();
        [Ext::Aac, Ext::Ac3, Ext::Ec3, Ext::Mp3]
            .into_iter()
            .find(|e| path.ends_with(e.suffix()))
            .unwrap_or(Ext::Ts)
    }
}

/// A name `u<n><ending>`: its index and its ending.
fn index(name: &str) -> Option<(usize, Ext)> {
    let (base, ext) = match name.split_once('.') {
        Some((b, e)) => (
            b,
            Ext::ALL
                .into_iter()
                .find(|x| x.suffix().get(1..) == Some(e))?,
        ),
        None => (name, Ext::Key),
    };
    let d = base.strip_prefix('u')?;
    let ok =
        !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) && (d == "0" || !d.starts_with('0'));
    ok.then(|| d.parse().ok()).flatten().map(|i| (i, ext))
}

impl Relay {
    pub fn new(item: Arc<WebItem>, fetcher: Arc<Fetcher>) -> Self {
        let private = fetcher.page_is_private(item.page.as_ref());
        Relay {
            item,
            fetcher,
            private,
            names: Arc::default(),
            last_fail: Arc::default(),
        }
    }

    /// The last failure of the relay, shared: it stays readable after [`Relay`] goes to the HTTP server.
    pub fn last_fail(&self) -> LastFail {
        self.last_fail.clone()
    }

    /// The MIME type for the LOAD: HLS, or a guess from the extension of the path for a direct file. A file
    /// never gets a playlist type.
    pub fn mime(&self) -> String {
        match self.item.kind {
            Kind::Hls => "application/x-mpegURL".into(),
            Kind::File => mime_guess::from_path(self.item.url.uri.path())
                .first()
                .filter(|m| matches!(m.type_().as_str(), "video" | "audio"))
                .filter(|m| !m.essence_str().contains("mpegurl"))
                .map_or_else(|| "video/mp4".into(), |m| m.essence_str().to_owned()),
        }
    }

    /// The suffix of the published URL: none for a file, `/p` for HLS.
    pub fn suffix(&self) -> &'static str {
        match self.item.kind {
            Kind::Hls => "/p",
            Kind::File => "",
        }
    }

    /// The URL of a name, and its right to a private address.
    fn url_of(&self, name: Option<&str>) -> Option<(WebUrl, bool)> {
        match (self.item.kind, name) {
            (Kind::File, None) | (Kind::Hls, Some(PLAYLIST)) => {
                Some((self.item.url.clone(), self.private))
            }
            (Kind::Hls, Some(n)) => {
                let (i, ext) = index(n)?;
                let names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
                // Only the ending of the name in the playlist.
                names
                    .urls
                    .get(i)
                    .filter(|(_, e, _)| *e == ext)
                    .map(|(u, _, private)| (u.clone(), *private))
            }
            _ => None,
        }
    }

    #[cfg(test)]
    fn name_of(&self, url: WebUrl) -> Option<String> {
        name_in(&self.names, url, Ext::Key, self.private)
    }

    /// Answers one request of the receiver. `name`: the part after the token.
    pub async fn serve(&self, name: Option<&str>, req: &HeaderMap) -> Response {
        let res = self.answer(name, req).await;
        let text = res.extensions().get::<Fail>().map(|&Fail(r)| {
            match res.extensions().get::<Upstream>() {
                Some(&Upstream(c @ (401 | 403))) => {
                    format!("the web server refused the video, code {c}")
                }
                Some(&Upstream(c)) => format!("the web server sent error code {c}"),
                None => format!("the web video failed: {r}"),
            }
        });
        // A 404 of a name that is not in the playlist is a request of the receiver, not a failure of the web server.
        if text.is_some() || res.status().is_success() {
            *self
                .last_fail
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = text;
        }
        res
    }

    async fn answer(&self, name: Option<&str>, req: &HeaderMap) -> Response {
        let Some((url, private)) = self.url_of(name) else {
            return plain(StatusCode::NOT_FOUND);
        };
        // Only one plain byte range passes; the receiver gives no other header to the web server.
        let range = req
            .get(header::RANGE)
            .filter(|r| r.to_str().is_ok_and(plain_range));
        let (res, at, private) = match self.fetcher.get(&self.item, &url, range, private).await {
            Ok(r) => r,
            Err(e) => {
                tracing::info!("web relay: the fetch failed: {}", e.reason());
                return fail(StatusCode::BAD_GATEWAY, e.reason());
            }
        };
        let code = res.status();
        if !(code.is_success() || code == StatusCode::RANGE_NOT_SATISFIABLE) {
            tracing::info!("web relay: the web server answered {code}");
            let mut res = fail(
                if code == StatusCode::FORBIDDEN || code == StatusCode::UNAUTHORIZED {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::BAD_GATEWAY
                },
                "the web server sent an error code",
            );
            res.extensions_mut().insert(Upstream(code.as_u16()));
            return res;
        }
        let (parts, body) = res.into_parts();
        let body = match tokio::time::timeout(PLAYLIST_TIME, sniff(body)).await {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                tracing::info!("web relay: {e}");
                return fail(StatusCode::BAD_GATEWAY, e);
            }
            Err(_) => {
                const E: &str = "the start of the body took longer than 20 s";
                tracing::info!("web relay: {E}");
                return fail(StatusCode::BAD_GATEWAY, E);
            }
        };
        if body.playlist {
            if self.item.kind == Kind::Hls && code == StatusCode::OK {
                return self.playlist(body, &at, private).await;
            }
            const E: &str = "a playlist where a file or a part of one was asked for";
            tracing::info!("web relay: {E}");
            return fail(StatusCode::BAD_GATEWAY, E);
        }
        // Each name that the relay gave a `.m3u8` ending gets a rewritten playlist, never the body as it is.
        if name == Some(PLAYLIST) || name.is_some_and(|n| n.ends_with(Ext::M3u8.suffix())) {
            const E: &str = "the HLS URL did not give a playlist";
            tracing::info!("web relay: {E}");
            return fail(StatusCode::BAD_GATEWAY, E);
        }
        let mut out = Response::builder().status(code);
        for h in &PASS {
            if let Some(v) = parts.headers.get(h) {
                out = out.header(h, v);
            }
        }
        let ty = match self.item.kind {
            Kind::File => self.mime(),
            // A part of an HLS stream that is not a playlist: a segment or a key. Its type from its first bytes,
            // not from the web server (a site can say image/jpeg for each part).
            Kind::Hls => part_type(&body.start).into(),
        };
        if let Ok(v) = HeaderValue::from_str(&ty) {
            out = out.header(header::CONTENT_TYPE, v);
        }
        out.body(stream(body))
            .unwrap_or_else(|_| fail(StatusCode::BAD_GATEWAY, "the answer did not build"))
    }

    /// `at`: the URL that gave the playlist. `private`: the right of its URIs to a private address.
    async fn playlist(&self, mut body: Sniffed, at: &WebUrl, private: bool) -> Response {
        let all = tokio::time::timeout(PLAYLIST_TIME, async {
            let mut all = std::mem::take(&mut body.start);
            if let Some(mut rest) = body.rest.take() {
                while let Some(d) = next_data(&mut rest).await? {
                    all.extend_from_slice(&d);
                    if all.len() > MAX_PLAYLIST {
                        return Err("the playlist is longer than 2 MiB");
                    }
                }
            }
            Ok(all)
        })
        .await
        .unwrap_or(Err("the playlist took longer than 20 s"));
        // The rewrite of up to 2 MiB takes up to about 1 s; not on an async worker.
        let (item, names, at) = (self.item.clone(), self.names.clone(), at.clone());
        let out = tokio::task::spawn_blocking(move || {
            let all = all?;
            let b = skip_start(&all);
            if !b.starts_with(MAGIC) {
                return Err("the body does not start with #EXTM3U");
            }
            let text = std::str::from_utf8(b).map_err(|_| "the playlist is not UTF-8")?;
            rewrite_in(&item, &names, text, &at, private)
        })
        .await
        .unwrap_or(Err("the playlist rewrite failed"));
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                tracing::info!("web relay: {e}");
                return fail(StatusCode::BAD_GATEWAY, e);
            }
        };
        let mut res = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/x-mpegURL")
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::CONTENT_LENGTH, out.len())
            .body(Body::from(out))
            .unwrap_or_else(|_| fail(StatusCode::BAD_GATEWAY, "the answer did not build"));
        res.extensions_mut().insert(NotVideoData);
        res
    }

    /// A new playlist from the parsed values only (a deny list kept leaking). The lines end
    /// at each `\n` and each `\r`. Each URI line becomes a name; a URI that fails the URL check becomes `x`,
    /// which answers 404. Only the tags of [`TAGS`] stay, with only their listed attributes; a comment line and
    /// any other tag go. An error: a control character, `EXT-X-DEFINE`, a value or an attribute list that is not
    /// strict, more than [`MAX_LINES`] lines, too many names, or a `//` in the new playlist.
    #[cfg(test)]
    fn rewrite(&self, text: &str, at: &WebUrl) -> Result<String, &'static str> {
        rewrite_in(&self.item, &self.names, text, at, self.private)
    }
}

fn name_in(names: &Mutex<Names>, url: WebUrl, ext: Ext, private: bool) -> Option<String> {
    let mut n = names.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (url.uri.clone(), ext == Ext::M3u8, private);
    if let Some(&i) = n.index.get(&key) {
        return Some(format!("u{i}{}", n.urls[i].1.suffix()));
    }
    let len = url.uri.to_string().len() + url.host.len();
    if n.urls.len() >= MAX_NAMES || n.bytes + len > MAX_NAME_BYTES {
        return None;
    }
    let i = n.urls.len();
    n.bytes += len;
    n.index.insert(key, i);
    n.urls.push((url, ext, private));
    Some(format!("u{i}{}", ext.suffix()))
}

/// [`Relay::rewrite`], for `spawn_blocking`.
fn rewrite_in(
    item: &WebItem,
    names: &Mutex<Names>,
    text: &str,
    at: &WebUrl,
    private: bool,
) -> Result<String, &'static str> {
    let mut out = String::with_capacity(text.len());
    let lines = || text.split(['\n', '\r']).filter(|l| !l.trim().is_empty());
    // A media playlist with EXT-X-MAP has fMP4 segments.
    let map = lines().any(|l| l.trim().starts_with("#EXT-X-MAP:"));
    // `None`: a segment; its ending comes from its URL.
    let name = |uri: &str, ext: Option<Ext>| -> Result<String, &'static str> {
        match check_url(&join(at, uri)) {
            // An https item has https URIs only.
            Ok(u) if item.url.https && !u.https => Ok("x".into()),
            Ok(u) => {
                let ext = ext.unwrap_or_else(|| Ext::segment(&u, map));
                name_in(names, u, ext, private).ok_or("the playlist has too many URIs")
            }
            Err(_) => Ok("x".into()),
        }
    };
    // The next URI line after EXT-X-STREAM-INF is a variant playlist, also with other tags between them.
    let mut variant = false;
    let lines = lines();
    for (n, line) in lines.enumerate() {
        if n >= MAX_LINES {
            return Err("the playlist has more than 50 000 lines");
        }
        if line.len() > MAX_LINE {
            return Err("a playlist line is longer than 9 KiB");
        }
        if line
            .chars()
            .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}')
        {
            return Err("a playlist line has a control character");
        }
        let l = line.trim();
        if let Some(t) = l.strip_prefix('#') {
            if let Some(t) = tag(t, &name)? {
                variant |= t.starts_with("#EXT-X-STREAM-INF:");
                out.push_str(&t);
                out.push('\n');
            }
        } else {
            out.push_str(&name(l, variant.then_some(Ext::M3u8))?);
            out.push('\n');
            variant = false;
        }
    }
    // Belt and braces: the new playlist has no URL.
    if out.contains("//") {
        return Err("the new playlist has //");
    }
    Ok(out)
}

/// The value of a kept tag.
enum Value {
    /// No value.
    None,
    /// Digits.
    Int,
    /// `VOD` or `EVENT`; another type drops the tag.
    Kind,
    /// `<n>[@<o>]`.
    Range,
    /// `<duration>,[<title>]`: only the duration stays.
    Inf,
    /// An attribute list: the attribute names that stay, each with its kind.
    Attrs(&'static [(&'static str, Attr)]),
}

/// The kind of a kept attribute. A quoted value must have only the characters of [`plain_value`].
#[derive(Clone, Copy, PartialEq)]
enum Attr {
    /// A quoted URI: it becomes a name.
    Uri,
    /// Needed to play: a value that is not plain gives 502.
    Need,
    /// Not needed to play: a value that is not plain drops the attribute.
    Opt,
    /// `TYPE` of `EXT-X-MEDIA`: `AUDIO`, `VIDEO` or `CLOSED-CAPTIONS`. `SUBTITLES` drops the tag (a web item has
    /// no subtitle tracks), another value gives 502.
    Type,
    /// `NAME`: text for the user. Each character that is not plain becomes `_`.
    Name,
    /// `VIDEO-RANGE`: `SDR`, `HLG` or `PQ`, else the attribute goes.
    VideoRange,
}

/// The tags that stay: the minimum for a Cast or FCast receiver to play a VOD or live HLS stream (ARCHITECTURE
/// `webrelay`).
const TAGS: [(&str, Value); 16] = [
    ("EXTM3U", Value::None),
    ("EXT-X-VERSION", Value::Int),
    ("EXT-X-TARGETDURATION", Value::Int),
    ("EXT-X-MEDIA-SEQUENCE", Value::Int),
    ("EXT-X-DISCONTINUITY-SEQUENCE", Value::Int),
    ("EXT-X-PLAYLIST-TYPE", Value::Kind),
    ("EXT-X-ENDLIST", Value::None),
    ("EXT-X-INDEPENDENT-SEGMENTS", Value::None),
    ("EXT-X-DISCONTINUITY", Value::None),
    ("EXT-X-GAP", Value::None),
    ("EXTINF", Value::Inf),
    ("EXT-X-BYTERANGE", Value::Range),
    (
        "EXT-X-KEY",
        Value::Attrs(&[
            ("METHOD", Attr::Need),
            ("URI", Attr::Uri),
            ("IV", Attr::Need),
            ("KEYFORMAT", Attr::Need),
            ("KEYFORMATVERSIONS", Attr::Opt),
        ]),
    ),
    (
        "EXT-X-MAP",
        Value::Attrs(&[("URI", Attr::Uri), ("BYTERANGE", Attr::Need)]),
    ),
    (
        "EXT-X-MEDIA",
        Value::Attrs(&[
            ("TYPE", Attr::Type),
            ("URI", Attr::Uri),
            ("GROUP-ID", Attr::Need),
            ("LANGUAGE", Attr::Opt),
            ("NAME", Attr::Name),
            ("DEFAULT", Attr::Opt),
            ("AUTOSELECT", Attr::Opt),
            ("FORCED", Attr::Opt),
            ("CHANNELS", Attr::Opt),
            ("INSTREAM-ID", Attr::Opt),
        ]),
    ),
    // No SUBTITLES: a web item has no subtitle tracks, and the SUBTITLES renditions go.
    (
        "EXT-X-STREAM-INF",
        Value::Attrs(&[
            ("BANDWIDTH", Attr::Need),
            ("AVERAGE-BANDWIDTH", Attr::Opt),
            ("CODECS", Attr::Opt),
            ("RESOLUTION", Attr::Opt),
            ("FRAME-RATE", Attr::Opt),
            ("AUDIO", Attr::Need),
            ("VIDEO", Attr::Need),
            ("CLOSED-CAPTIONS", Attr::Opt),
            ("VIDEO-RANGE", Attr::VideoRange),
        ]),
    ),
];

/// A quoted value that a player cannot read as a tag or a URL: Unicode letters and digits, space and
/// `. , - _ @ ( ) +`.
fn plain_value(v: &str) -> bool {
    v.chars().all(plain_char)
}

fn plain_char(c: char) -> bool {
    c.is_alphanumeric() || " .,-_@()+".contains(c)
}

type Namer<'a> = &'a dyn Fn(&str) -> Result<String, &'static str>;

fn digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
}

type ExtNamer<'a> = &'a dyn Fn(&str, Option<Ext>) -> Result<String, &'static str>;

/// A line after its `#`, written new: `None` when it goes (a comment, a tag that is not in [`TAGS`]).
fn tag(l: &str, name: ExtNamer) -> Result<Option<String>, &'static str> {
    const BAD: &str = "a tag value that is not strict";
    let (tag, value) = l.split_once(':').unwrap_or((l, ""));
    if tag == "EXT-X-DEFINE" {
        return Err("the playlist has EXT-X-DEFINE");
    }
    let Some((_, kind)) = TAGS.iter().find(|(t, _)| *t == tag) else {
        return Ok(None);
    };
    let has = l.len() > tag.len();
    let v = match kind {
        Value::None if !has => String::new(),
        Value::Int if digits(value) => value.to_owned(),
        Value::Kind if matches!(value, "VOD" | "EVENT") => value.to_owned(),
        // Another type (for example LIVE) is not in the standard: the tag goes.
        Value::Kind => return Ok(None),
        Value::Range
            if {
                let (n, o) = value.split_once('@').unwrap_or((value, "0"));
                digits(n) && digits(o)
            } =>
        {
            value.to_owned()
        }
        Value::Inf => {
            let d = value.split_once(',').map_or(value, |(d, _)| d);
            let (i, f) = d.split_once('.').unwrap_or((d, "0"));
            if !(digits(i) && digits(f)) {
                return Err(BAD);
            }
            format!("{d},")
        }
        // The URI of a key has no ending, of EXT-X-MAP `.mp4`, of a rendition `.m3u8`.
        Value::Attrs(allow) => match attrs(value, allow, &|u| {
            let ext = match tag {
                "EXT-X-MAP" => Ext::Mp4,
                "EXT-X-MEDIA" => Ext::M3u8,
                _ => Ext::Key,
            };
            name(u, Some(ext))
        })? {
            Some(a) => a,
            None => return Ok(None),
        },
        _ => return Err(BAD),
    };
    Ok(Some(if has {
        format!("#{tag}:{v}")
    } else {
        format!("#{tag}")
    }))
}

/// A strict attribute list: `NAME=VALUE` split at `,`, where `NAME` is `[A-Z0-9-]+` (spaces around it go) and
/// `VALUE` is a quoted string without `"`, or `[A-Za-z0-9._-]+`. Only the attributes in `allow` stay, by their
/// [`Attr`] kind; a URI (quoted) becomes a name, after the whole list is read. `None`: the tag goes. At most
/// [`MAX_ATTRS`] attributes.
fn attrs(s: &str, allow: &[(&str, Attr)], name: Namer) -> Result<Option<String>, &'static str> {
    const BAD: &str = "an attribute list that is not strict";
    // The attribute name, its value, and if the value is a URI.
    let mut out: Vec<(&str, String, bool)> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    let mut rest = s;
    loop {
        if seen.len() >= MAX_ATTRS {
            return Err("an attribute list has more than 64 attributes");
        }
        let (n, r) = rest.split_once('=').ok_or(BAD)?;
        let n = n.trim_matches(' ');
        let name_ok = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-';
        if n.is_empty() || !n.bytes().all(name_ok) || seen.contains(&n) {
            return Err(BAD);
        }
        seen.push(n);
        let (v, quoted, after) = if let Some(q) = r.strip_prefix('"') {
            let end = q.find('"').ok_or(BAD)?;
            (&q[..end], true, &q[end + 1..])
        } else {
            let end = r.find(',').unwrap_or(r.len());
            let v = &r[..end];
            let token = |b: u8| b.is_ascii_alphanumeric() || b".-_".contains(&b);
            if v.is_empty() || !v.bytes().all(token) {
                return Err(BAD);
            }
            (v, false, &r[end..])
        };
        let q = |v: &str| format!("\"{v}\"");
        match allow.iter().find(|(a, _)| *a == n).map(|(_, k)| *k) {
            Some(Attr::Uri) if !quoted => return Err("a URI attribute without quotes"),
            Some(Attr::Uri) => out.push((n, v.to_owned(), true)),
            Some(Attr::Type) if !quoted && v == "SUBTITLES" => return Ok(None),
            Some(Attr::Type) if !quoted && matches!(v, "AUDIO" | "VIDEO" | "CLOSED-CAPTIONS") => {
                out.push((n, v.to_owned(), false));
            }
            Some(Attr::Type) => return Err("an EXT-X-MEDIA TYPE that is not known"),
            Some(Attr::Name) if quoted => {
                let text: String = v
                    .chars()
                    .map(|c| if plain_char(c) { c } else { '_' })
                    .collect();
                out.push((n, q(&text), false));
            }
            Some(Attr::VideoRange) if !quoted && matches!(v, "SDR" | "HLG" | "PQ") => {
                out.push((n, v.to_owned(), false));
            }
            Some(Attr::Need) if quoted && !plain_value(v) => {
                return Err("a needed attribute has a value that is not plain");
            }
            Some(Attr::Need | Attr::Opt) if quoted && plain_value(v) => {
                out.push((n, q(v), false));
            }
            Some(Attr::Need | Attr::Opt | Attr::Name) if !quoted => {
                out.push((n, v.to_owned(), false));
            }
            _ => {}
        }
        if after.is_empty() {
            let mut list = Vec::with_capacity(out.len());
            for (n, v, uri) in out {
                list.push(if uri {
                    format!("{n}={}", q(&name(&v)?))
                } else {
                    format!("{n}={v}")
                });
            }
            return Ok(Some(list.join(",")));
        }
        rest = after.strip_prefix(',').ok_or(BAD)?;
    }
}

/// A response extension: the reason of a 502 (or 403) of the relay, for the debug log. Fixed text, never a URL.
#[derive(Clone, Copy)]
pub struct Fail(pub &'static str);

fn fail(code: StatusCode, reason: &'static str) -> Response {
    let mut res = plain(code);
    res.extensions_mut().insert(Fail(reason));
    res
}

/// A name after the token that the relay can answer: [`PLAYLIST`] or a strict `u<n><ending>`.
pub fn known_name(name: &str) -> bool {
    name == PLAYLIST || index(name).is_some()
}

fn plain(code: StatusCode) -> Response {
    Response::builder()
        .status(code)
        .body(Body::empty())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webfetch::Class;
    use crate::webfetch::tests::Server;
    use std::collections::HashMap;
    use tokio_rustls::rustls::RootCertStore;

    type R = Result<(), Box<dyn std::error::Error>>;

    async fn body(r: Response) -> Result<String, Box<dyn std::error::Error>> {
        Ok(String::from_utf8(
            r.into_body().collect().await?.to_bytes().to_vec(),
        )?)
    }

    /// A web server with a master playlist, a media playlist, a key and a segment. It sends a cookie, which must
    /// not reach the receiver.
    async fn site() -> std::io::Result<Server> {
        Server::start_full(
            None,
            Box::new(|path, head| {
                let range = head
                    .lines()
                    .find_map(|l| l.strip_prefix("range: ").or(l.strip_prefix("Range: ")))
                    .map(str::to_owned);
                match (path, range) {
                    ("/m.m3u8", _) => (
                        200,
                        "Set-Cookie: s=1\r\n".into(),
                        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv/x.m3u8?k=1\n".to_vec(),
                    ),
                    ("/v/x.m3u8?k=1", _) => (
                        200,
                        "Content-Type: application/vnd.apple.mpegurl\r\n".into(),
                        b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/key\"\n#EXTINF:4,\ns0.ts\n#EXTINF:4,\nftp://h/s1.ts\n#EXT-X-ENDLIST\n"
                            .to_vec(),
                    ),
                    ("/v/s0.ts", Some(r)) if r == "bytes=2-" => (
                        206,
                        "Content-Range: bytes 2-3/4\r\nSet-Cookie: s=1\r\n".into(),
                        b"cd".to_vec(),
                    ),
                    ("/v/s0.ts", _) => (200, "Set-Cookie: s=1\r\n".into(), b"abcd".to_vec()),
                    _ => (404, String::new(), Vec::new()),
                }
            }),
        )
        .await
    }

    async fn relay(url: &str, kind: &str, public: &[std::net::SocketAddr]) -> Relay {
        let item = crate::weburl::check(url, kind, HashMap::new(), HashMap::new())
            .unwrap_or_else(|e| panic!("{e:?}"));
        let fixed: Vec<_> = public.iter().map(|a| (*a, Class::Public)).collect();
        let f = crate::webfetch::tests::fetcher(RootCertStore::empty(), &[], &fixed);
        Relay::new(Arc::new(item), Arc::new(f))
    }

    /// UT-WEB-010: each URI of a playlist becomes a name under the token; a bad URI becomes `x`. The segment
    /// passes with its Range, and no cookie of the web server passes.
    #[tokio::test]
    async fn ut_web_010_playlists_are_rewritten() -> R {
        let s = site().await?;
        let r = relay(&format!("http://{}/m.m3u8", s.addr), "hls", &[s.addr]).await;
        assert_eq!(r.suffix(), "/p");
        let top = r.serve(Some(PLAYLIST), &HeaderMap::new()).await;
        assert_eq!(top.status(), StatusCode::OK);
        assert!(top.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(
            body(top).await?,
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nu0.m3u8\n"
        );
        let media = body(r.serve(Some("u0.m3u8"), &HeaderMap::new()).await).await?;
        assert_eq!(
            media,
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"u1\"\n#EXTINF:4,\nu2.ts\n#EXTINF:4,\nx\n#EXT-X-ENDLIST\n"
        );
        let mut h = HeaderMap::new();
        h.insert(header::RANGE, HeaderValue::from_static("bytes=2-"));
        h.insert(header::COOKIE, HeaderValue::from_static("c=receiver"));
        let seg = r.serve(Some("u2.ts"), &h).await;
        assert_eq!(seg.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            seg.headers()
                .get(header::CONTENT_RANGE)
                .map(|v| v.as_bytes()),
            Some(&b"bytes 2-3/4"[..])
        );
        assert!(seg.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(body(seg).await?, "cd");
        // Only the Range of the receiver reached the web server.
        assert!(s.heads().iter().all(|h| !h.contains("c=receiver")));
        // The key URL has a name; it answers 404 on this server: the relay gives 502.
        assert_eq!(
            r.serve(Some("u1"), &HeaderMap::new()).await.status(),
            StatusCode::BAD_GATEWAY
        );
        for n in ["x", "u9", "p/../x", "s0.ts"] {
            assert_eq!(
                r.serve(Some(n), &HeaderMap::new()).await.status(),
                StatusCode::NOT_FOUND,
                "{n}"
            );
        }
        assert_eq!(
            r.serve(None, &HeaderMap::new()).await.status(),
            StatusCode::NOT_FOUND
        );
        Ok(())
    }

    /// Field report (a): the playlists on host A, the segments on host B (direct, and through a redirect of A).
    /// A request without Range gets 200 with the type from the bytes and the length; a Range passes.
    #[tokio::test]
    async fn segments_on_another_host() -> R {
        let ts = [&[0x47u8][..], &[0u8; 187]].concat();
        let ts2 = ts.clone();
        let b = Server::start_full(
            None,
            Box::new(move |path, head| {
                let range = head
                    .to_ascii_lowercase()
                    .contains("\r\nrange: bytes=0-1\r\n");
                match (path, range) {
                    ("/seg/s0.ts" | "/seg/s1.ts", false) => (
                        200,
                        "Content-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\n".into(),
                        ts2.clone(),
                    ),
                    ("/seg/s0.ts", true) => (
                        206,
                        "Content-Range: bytes 0-1/188\r\nAccept-Ranges: bytes\r\n".into(),
                        ts2[..2].to_vec(),
                    ),
                    _ => (404, String::new(), Vec::new()),
                }
            }),
        )
        .await?;
        let bb = b.addr;
        let a = Server::start_full(
            None,
            Box::new(move |path, _| match path {
                "/i/m.m3u8" => (
                    200,
                    String::new(),
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv/x.m3u8\n".to_vec(),
                ),
                "/i/v/x.m3u8" => (
                    200,
                    String::new(),
                    format!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nhttp://{bb}/seg/s0.ts\n#EXTINF:4,\n../../r/s1.ts\n#EXT-X-ENDLIST\n"
                    )
                    .into_bytes(),
                ),
                "/r/s1.ts" => (302, format!("Location: http://{bb}/seg/s1.ts\r\n"), Vec::new()),
                _ => (404, String::new(), Vec::new()),
            }),
        )
        .await?;
        let r = relay(
            &format!("http://{}/i/m.m3u8", a.addr),
            "hls",
            &[a.addr, b.addr],
        )
        .await;
        assert_eq!(
            body(r.serve(Some(PLAYLIST), &HeaderMap::new()).await).await?,
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nu0.m3u8\n"
        );
        assert_eq!(
            body(r.serve(Some("u0.m3u8"), &HeaderMap::new()).await).await?,
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nu1.ts\n#EXTINF:4,\nu2.ts\n#EXT-X-ENDLIST\n"
        );
        for n in ["u1.ts", "u2.ts"] {
            let seg = r.serve(Some(n), &HeaderMap::new()).await;
            assert_eq!(seg.status(), StatusCode::OK, "{n}");
            let h = seg.headers();
            assert_eq!(
                h.get(header::CONTENT_TYPE).map(|v| v.as_bytes()),
                Some(&b"video/mp2t"[..]),
                "{n}"
            );
            assert_eq!(
                h.get(header::CONTENT_LENGTH).map(|v| v.as_bytes()),
                Some(&b"188"[..]),
                "{n}"
            );
            assert!(h.get(header::CONTENT_RANGE).is_none(), "{n}");
            assert_eq!(body(seg).await?.len(), 188, "{n}");
        }
        let mut h = HeaderMap::new();
        h.insert(header::RANGE, HeaderValue::from_static("bytes=0-1"));
        let seg = r.serve(Some("u1.ts"), &h).await;
        assert_eq!(seg.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            seg.headers()
                .get(header::CONTENT_TYPE)
                .map(|v| v.as_bytes()),
            Some(&b"video/mp2t"[..])
        );
        Ok(())
    }

    /// Field report (ARD/MDR): the media playlist of a real site, with commas in the segment paths, segments on a
    /// third host, `EXTINF` 2.000 then 8.000 and `TARGETDURATION` 9. The relay keeps the commas in the URL that it
    /// asks for, and the segment passes with and without a Range.
    #[tokio::test]
    async fn mdr_playlist_with_commas() -> R {
        let ts = [&[0x47u8][..], &[0u8; 187]].concat();
        let ts2 = ts.clone();
        let b = Server::start_full(
            None,
            Box::new(move |path, head| {
                let range = head.to_ascii_lowercase().contains("\r\nrange: bytes=0-99\r\n");
                match (path.ends_with(",.mp4.csmil/segment-1-f3-v1-a1.ts"), range) {
                    (true, false) => (200, "Content-Type: video/MP2T\r\nAccept-Ranges: bytes\r\n".into(), ts2.clone()),
                    (true, true) => (
                        206,
                        "Content-Type: video/MP2T\r\nContent-Range: bytes 0-99/188\r\nAccept-Ranges: bytes\r\n".into(),
                        ts2[..100].to_vec(),
                    ),
                    _ => (404, String::new(), Vec::new()),
                }
            }),
        )
        .await?;
        let text = include_str!("testdata/mdr-f3.m3u8").replace(
            "https://mdrvod-pckgr.akamaized.net",
            &format!("http://{}", b.addr),
        );
        let a = Server::start_full(
            None,
            Box::new(move |_, _| {
                (
                    200,
                    "Content-Type: application/x-mpegURL\r\n".into(),
                    text.clone().into_bytes(),
                )
            }),
        )
        .await?;
        let r = relay(
            &format!(
                "http://{}/i/,/vod/x.,avc360,avc1080,.mp4.csmil/index-f3-v1-a1.m3u8",
                a.addr
            ),
            "hls",
            &[a.addr, b.addr],
        )
        .await;
        let out = body(r.serve(Some(PLAYLIST), &HeaderMap::new()).await).await?;
        assert!(
            out.starts_with(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-TARGETDURATION:9\n#EXTINF:2.000,\nu0.ts\n"
            ),
            "{out}"
        );
        assert!(
            out.ends_with("#EXTINF:6.080,\nu17.ts\n#EXT-X-ENDLIST\n"),
            "{out}"
        );
        let mut h = HeaderMap::new();
        h.insert(header::RANGE, HeaderValue::from_static("bytes=0-99"));
        for (hm, code, len) in [
            (HeaderMap::new(), StatusCode::OK, 188),
            (h, StatusCode::PARTIAL_CONTENT, 100),
        ] {
            let seg = r.serve(Some("u0.ts"), &hm).await;
            assert_eq!(seg.status(), code);
            assert_eq!(
                seg.headers()
                    .get(header::CONTENT_TYPE)
                    .map(|v| v.as_bytes()),
                Some(&b"video/mp2t"[..])
            );
            assert_eq!(body(seg).await?.len(), len);
        }
        let want = "GET /i/,/vod.unified.mdr.de/mdr/video/weltweit/2026/12/08/mdrde-b927a82a-b885-45ea-a8d1-598cb59a7459.,avc360,avc1080,avc720,avc540,avc270,.mp4.csmil/segment-1-f3-v1-a1.ts HTTP/1.1";
        let heads = b.heads();
        assert_eq!(heads.len(), 2);
        assert!(heads.iter().all(|h| h.starts_with(want)), "{heads:?}");
        Ok(())
    }

    /// UT-WEB-010: a file item passes through with its Range, with the MIME type of its extension.
    #[tokio::test]
    async fn ut_web_010_file_passes_with_range() -> R {
        let s = site().await?;
        let r = relay(&format!("http://{}/v/s0.ts", s.addr), "file", &[s.addr]).await;
        assert_eq!(r.suffix(), "");
        assert_eq!(
            r.serve(Some("u0"), &HeaderMap::new()).await.status(),
            StatusCode::NOT_FOUND
        );
        let mut h = HeaderMap::new();
        h.insert(header::RANGE, HeaderValue::from_static("bytes=2-"));
        let res = r.serve(None, &h).await;
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            res.headers().get(header::CONTENT_TYPE),
            HeaderValue::from_str(&r.mime()).ok().as_ref()
        );
        assert_eq!(body(res).await?, "cd");
        // A Range that is not a plain byte range does not pass: the whole file comes.
        for bad in [
            "bytes=2-;x",
            "bytes=2-,3-",
            "bytes=-",
            "bytes=a-",
            "bytes= 2-",
            "items=2-",
        ] {
            h.insert(header::RANGE, HeaderValue::from_static(bad));
            assert_eq!(r.serve(None, &h).await.status(), StatusCode::OK, "{bad}");
            let last = s
                .heads()
                .last()
                .cloned()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(!last.contains("range:"), "{bad} reached the web server");
        }
        for good in ["bytes=2-3", "bytes=-2"] {
            h.insert(header::RANGE, HeaderValue::from_static(good));
            let _ = r.serve(None, &h).await;
            let last = s
                .heads()
                .last()
                .cloned()
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(last.contains(&format!("range: {good}")), "{good}: {last}");
        }
        Ok(())
    }

    /// UT-WEB-011 through the relay: a server on a refused address (here loopback, not in the test list) gives
    /// 502, and nothing reaches it.
    #[tokio::test]
    async fn ut_web_011_relay_refuses_loopback() -> R {
        let s = site().await?;
        let r = relay(&format!("http://{}/m.m3u8", s.addr), "hls", &[]).await;
        let res = r.serve(Some(PLAYLIST), &HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
        // The reason of the debug log: fixed text, no address.
        let reason = res.extensions().get::<Fail>().map(|f| f.0);
        assert!(
            reason.is_some_and(|r| !r.is_empty() && !r.contains("127.0.0.1")),
            "{reason:?}"
        );
        assert!(s.heads().is_empty());
        Ok(())
    }

    /// A name is `u` and digits, without a sign or a leading zero, and one of the endings.
    #[test]
    fn names_are_strict() {
        assert_eq!(index("u0"), Some((0, Ext::Key)));
        assert_eq!(index("u17"), Some((17, Ext::Key)));
        for e in Ext::ALL {
            assert_eq!(index(&format!("u3{}", e.suffix())), Some((3, e)));
        }
        for n in [
            "u", "u01", "u+1", "u-1", "x", "u1 ", "p", "u1.", "u1.TS", "u1.ts.ts", "u1.mkv", ".ts",
            "u.ts", "u01.ts", "u1.ts ",
        ] {
            assert_eq!(index(n), None, "{n}");
        }
    }

    /// The URLs of one item use at most 16 MiB. The same URL keeps its name and uses no more bytes.
    #[tokio::test]
    async fn name_bytes_are_limited() -> R {
        let r = relay("http://127.0.0.1:8080/m.m3u8", "hls", &[]).await;
        let long = |i: usize| format!("http://127.0.0.1:8080/{i:08}{}", "a".repeat(7_900));
        let first = r.name_of(check_url(&long(0))?);
        assert_eq!(first.as_deref(), Some("u0"));
        let mut n = 1;
        while r.name_of(check_url(&long(n))?).is_some() {
            n += 1;
        }
        // The URL and its host.
        let len = long(0).len() + "127.0.0.1".len();
        assert_eq!(n, MAX_NAME_BYTES / len, "names before the limit");
        assert_eq!(r.name_of(check_url(&long(0))?), first, "a known URL");
        Ok(())
    }

    /// A server that answers each path with a fixed status and body; the body can hold [`SPLIT`] marks.
    ///
    /// [`SPLIT`]: crate::webfetch::tests::SPLIT
    async fn bodies(map: Vec<(&'static str, u16, Vec<u8>)>) -> std::io::Result<Server> {
        Server::start_full(
            None,
            Box::new(move |p, _| {
                map.iter()
                    .find(|(path, _, _)| *path == p)
                    .map_or((404, String::new(), Vec::new()), |(_, c, b)| {
                        (*c, String::new(), b.clone())
                    })
            }),
        )
        .await
    }

    fn split(parts: &[&[u8]]) -> Vec<u8> {
        parts.join(crate::webfetch::tests::SPLIT)
    }

    /// A variant or a rendition playlist after U+3000, two BOMs or U+00A0 (players trim them) is
    /// rewritten, also when the prefix comes in parts. A `.m3u8` name that gives no playlist gives 502.
    #[tokio::test]
    async fn m3u8_names_never_pass_unchanged() -> R {
        let pl = b"#EXTM3U\n#EXTINF:4,\nhttp://192.168.0.1/a.ts\n";
        let prefixes: [&[u8]; 3] = [
            "\u{3000}".as_bytes(),
            b"\xef\xbb\xbf\xef\xbb\xbf",
            &split(&[b"\xc2", b"\xa0"]),
        ];
        let mut top = String::from("#EXTM3U\n");
        let mut map = Vec::new();
        for (i, p) in prefixes.iter().enumerate() {
            top.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=AUDIO,URI=\"/r{i}.m3u8\",NAME=\"a\"\n"
            ));
            let body = [*p, pl.as_slice()].concat();
            map.push((["/r0.m3u8", "/r1.m3u8", "/r2.m3u8"][i], 200, body.clone()));
            map.push((["/v0.m3u8", "/v1.m3u8", "/v2.m3u8"][i], 200, body));
        }
        for i in 0..3 {
            top.push_str(&format!("#EXT-X-STREAM-INF:BANDWIDTH=1\n/v{i}.m3u8\n"));
        }
        top.push_str("#EXT-X-STREAM-INF:BANDWIDTH=1\n/video.m3u8\n");
        map.push(("/video.m3u8", 200, b"\x47video".to_vec()));
        map.push(("/m.m3u8", 200, top.into_bytes()));
        let s = bodies(map).await?;
        let r = relay(&format!("http://{}/m.m3u8", s.addr), "hls", &[s.addr]).await;
        let text = body(r.serve(Some(PLAYLIST), &HeaderMap::new()).await).await?;
        // u0-u2: renditions, u3-u5: variants.
        for n in [
            "u0.m3u8", "u1.m3u8", "u2.m3u8", "u3.m3u8", "u4.m3u8", "u5.m3u8",
        ] {
            assert!(text.contains(n), "{n} in {text:?}");
            let res = r.serve(Some(n), &HeaderMap::new()).await;
            assert_eq!(res.status(), StatusCode::OK, "{n}");
            let t = body(res).await?;
            assert!(
                t.starts_with("#EXTM3U\n#EXTINF:4,\nu") && !t.contains("192.168"),
                "{n}: {t:?}"
            );
        }
        let res = r.serve(Some("u6.m3u8"), &HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
        Ok(())
    }

    /// `s` in UTF-16 or UTF-32, little or big endian, with a byte order mark.
    fn wide(s: &str, bytes: usize, little: bool) -> Vec<u8> {
        format!("\u{feff}{s}")
            .chars()
            .flat_map(|c| {
                let mut b = u32::from(c).to_be_bytes()[4 - bytes..].to_vec();
                if little {
                    b.reverse();
                }
                b
            })
            .collect()
    }

    /// A URL that is first a key or a segment and then a variant or a rendition has a second name with `.m3u8`, which
    /// counts for the limits. A UTF-16 playlist gives 502 under each name.
    #[tokio::test]
    async fn a_playlist_use_has_its_own_name() -> R {
        let evil = wide("#EXTM3U\n#EXTINF:4,\nhttp://192.168.0.1/a.ts\n", 2, true);
        let top = "#EXTM3U\n#EXT-X-KEY:METHOD=NONE,URI=\"/a\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\n/a\n\
                   #EXTINF:4,\n/b\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"/b\",NAME=\"b\"\n\
                   #EXT-X-STREAM-INF:BANDWIDTH=2\n/a\n#EXTINF:4,\n/b\n";
        let s = bodies(vec![
            ("/m", 200, top.into()),
            ("/a", 200, evil.clone()),
            ("/b", 200, evil),
        ])
        .await?;
        let r = relay(&format!("http://{}/m", s.addr), "hls", &[s.addr]).await;
        assert_eq!(
            body(r.serve(Some(PLAYLIST), &HeaderMap::new()).await).await?,
            "#EXTM3U\n#EXT-X-KEY:METHOD=NONE,URI=\"u0\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nu1.m3u8\n\
             #EXTINF:4,\nu2.ts\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"u3.m3u8\",NAME=\"b\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=2\nu1.m3u8\n#EXTINF:4,\nu2.ts\n"
        );
        {
            let n = r.names.lock().unwrap_or_else(PoisonError::into_inner);
            let len = |(u, ..): &(WebUrl, Ext, bool)| u.uri.to_string().len() + u.host.len();
            assert_eq!(n.urls.len(), 4);
            assert_eq!(n.bytes, n.urls.iter().map(len).sum::<usize>());
        }
        for n in ["u0", "u1.m3u8", "u2.ts", "u3.m3u8"] {
            let res = r.serve(Some(n), &HeaderMap::new()).await;
            assert_eq!(res.status(), StatusCode::BAD_GATEWAY, "{n}");
        }
        Ok(())
    }

    /// UT-WEB-020: the page is on a home network. A name gets the right to a private address only from a playlist of a
    /// private server: the server after the redirects. The same URL from a private and from a public playlist has two
    /// names.
    #[tokio::test]
    async fn ut_web_020_a_public_playlist_gives_no_private_name() -> R {
        let seg = b"\x47segment".to_vec();
        let lan = bodies(vec![("/s.ts", 200, seg)]).await?;
        let l = lan.addr;
        let public = Server::start_full(
            None,
            Box::new(move |_, _| {
                let text = format!("#EXTM3U\n#EXTINF:4,\nhttp://{l}/s.ts\n");
                (200, String::new(), text.into_bytes())
            }),
        )
        .await?;
        let p = public.addr;
        let home = Server::start_full(
            None,
            Box::new(move |path, _| match path {
                "/m" => {
                    let text = format!(
                        "#EXTM3U\n#EXTINF:4,\nhttp://{l}/s.ts\n#EXT-X-STREAM-INF:BANDWIDTH=1\nhttp://{p}/v\n\
                         #EXT-X-STREAM-INF:BANDWIDTH=2\n/moved\n"
                    );
                    (200, String::new(), text.into_bytes())
                }
                _ => (302, format!("Location: http://{p}/v\r\n"), Vec::new()),
            }),
        )
        .await?;
        let h = home.addr;
        let relay = |url: String| {
            let page = zbus::Variant::from(format!("http://{h}/watch"));
            let o = HashMap::from([("page_url".to_owned(), page.try_into()?)]);
            let item = crate::weburl::check(&url, "hls", HashMap::new(), o)
                .unwrap_or_else(|e| panic!("{e:?}"));
            let classes = [(l, Class::Private), (h, Class::Private), (p, Class::Public)];
            let f = crate::webfetch::tests::fetcher(RootCertStore::empty(), &[], &classes);
            Ok::<_, zbus::Error>(Relay::new(Arc::new(item), Arc::new(f)))
        };
        let none = HeaderMap::new();
        let r = relay(format!("http://{h}/m"))?;
        assert_eq!(
            body(r.serve(Some(PLAYLIST), &none).await).await?,
            "#EXTM3U\n#EXTINF:4,\nu0.ts\n#EXT-X-STREAM-INF:BANDWIDTH=1\nu1.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=2\nu2.m3u8\n"
        );
        // The public playlist, direct and through a redirect of the private server.
        for n in ["u1.m3u8", "u2.m3u8"] {
            assert_eq!(
                body(r.serve(Some(n), &none).await).await?,
                "#EXTM3U\n#EXTINF:4,\nu3.ts\n",
                "{n}"
            );
        }
        let refused = r.serve(Some("u3.ts"), &none).await;
        assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
        assert!(lan.heads().is_empty(), "the public playlist led to it");
        // The control: the name of the private playlist still has the right.
        let res = r.serve(Some("u0.ts"), &none).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(lan.heads().len(), 1);
        // The first playlist is on the public server.
        let r = relay(format!("http://{p}/v"))?;
        assert_eq!(
            body(r.serve(Some(PLAYLIST), &none).await).await?,
            "#EXTM3U\n#EXTINF:4,\nu0.ts\n"
        );
        let refused = r.serve(Some("u0.ts"), &none).await;
        assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(lan.heads().len(), 1);
        Ok(())
    }

    /// The variant line gets `.m3u8` also when another kept tag is between it and its `EXT-X-STREAM-INF`. The line after
    /// it is a segment again.
    #[tokio::test]
    async fn a_tag_before_the_variant_line_changes_nothing() -> R {
        let r = relay("http://127.0.0.1:8080/m.m3u8", "hls", &[]).await;
        let text =
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n#EXT-X-VERSION:3\n#x\n/v\n#EXTINF:4,\n/s\n";
        assert_eq!(
            r.rewrite(text, &check_url("http://127.0.0.1:8080/m.m3u8")?)?,
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n#EXT-X-VERSION:3\nu0.m3u8\n#EXTINF:4,\nu1.ts\n"
        );
        Ok(())
    }

    /// A blank start of 64 bytes or more that a player skips counts as a playlist, also when `#EXTM3U` comes in a later
    /// part. A blank start with a NUL is a playlist only when `#EXTM3U` comes in the same part: a player does not skip a
    /// NUL, so a later `#EXTM3U` passes as media.
    #[tokio::test]
    async fn a_long_blank_start_is_a_playlist() -> R {
        let pl = b"#EXTM3U\n#EXTINF:4,\nhttp://192.168.0.1/a.ts\n";
        let forms = [
            ("/space", split(&[&[b' '; 64][..], pl])),
            ("/lines", split(&[&b"\r\n".repeat(40)[..], pl])),
            ("/u3000", split(&["\u{3000}".repeat(30).as_bytes(), pl])),
            (
                "/wide",
                split(&[&wide(&" ".repeat(40), 2, true)[..], b"#\0E\0X\0"]),
            ),
            ("/nul", [&[0; 80][..], pl].concat()),
        ];
        let s = bodies(forms.iter().map(|(p, b)| (*p, 200, b.clone())).collect()).await?;
        for (p, _) in forms {
            let r = relay(&format!("http://{}{p}", s.addr), "file", &[s.addr]).await;
            let res = r.serve(None, &HeaderMap::new()).await;
            assert_eq!(res.status(), StatusCode::BAD_GATEWAY, "{p}");
        }
        // `#EXTM3U` in a later part, after NUL bytes: no player finds it there.
        let nul = split(&[&[0; 80][..], pl]);
        let s = bodies(vec![("/nul", 200, nul)]).await?;
        let r = relay(&format!("http://{}/nul", s.addr), "file", &[s.addr]).await;
        let res = r.serve(None, &HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::OK);
        let want = [&[0; 80][..], pl].concat();
        assert_eq!(res.into_body().collect().await?.to_bytes(), want);
        Ok(())
    }

    /// A playlist in UTF-16 or UTF-32 with a byte order mark is a playlist, from each number of first bytes.
    #[test]
    fn wide_playlists_are_playlists() {
        for (bytes, little) in [(2, true), (2, false), (4, true), (4, false)] {
            for prefix in ["", " \n", "\u{3000}\u{feff}"] {
                let b = wide(&format!("{prefix}#EXTM3U\n"), bytes, little);
                assert_eq!(decide(&b, false), Some(true), "{b:x?}");
                for n in 0..b.len() {
                    assert_ne!(decide(&b[..n], false), Some(false), "{:x?}", &b[..n]);
                }
            }
        }
    }

    /// Media can start with the bytes of a UTF-16 byte order mark: an MPEG audio frame (`FF FE` is layer 1 with a
    /// CRC), a key, an encrypted segment, or a range from the middle of a file. Silence and padding are blank bytes with
    /// NUL.
    #[tokio::test]
    async fn media_that_starts_like_a_byte_order_mark_passes() -> R {
        let quiet = [1, 0, 0, 0].repeat(50);
        let parts: [(&'static str, &[u8]); 6] = [
            ("/silence", &[0; 200]),
            ("/quiet", &quiet),
            ("/mp1", b"\xff\xfe\x44\x00\x12\x34\x33\x33\x22\x22"),
            ("/mp3", b"\xff\xfb\x90\x64\x00\x0f\xf0\x00\x00\x69"),
            (
                "/key",
                b"\xfe\xff\x23\x9a\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c",
            ),
            ("/hash", b"\xff\xfe#\0\x9a\x01\x02\x03\x04\x05"),
        ];
        let s = bodies(parts.map(|(p, b)| (p, 206, b.to_vec())).into()).await?;
        for (p, b) in parts {
            let r = relay(&format!("http://{}{p}", s.addr), "file", &[s.addr]).await;
            let res = r.serve(None, &HeaderMap::new()).await;
            assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT, "{p}");
            assert_eq!(res.into_body().collect().await?.to_bytes(), b, "{p}");
        }
        Ok(())
    }

    /// A playlist is found also when it comes in parts, after 61 spaces (the 64-byte edge), or
    /// after a byte that a player skips (`\x0b`). As an HLS item it is rewritten; as a file, or in a 206, it gives
    /// 502. An HLS URL that gives no playlist gives 502.
    #[tokio::test]
    async fn playlists_are_found_in_any_form() -> R {
        let pl = b"#EXTM3U\n#EXTINF:4,\nhttp://192.168.0.1/a.ts\n".to_vec();
        let spaces = [b' '; 61];
        let forms: Vec<(&'static str, Vec<u8>)> = vec![
            (
                "/parts",
                split(&[b"#EX", b"TM3U\n#EXTINF:4,\nhttp://192.168.0.1/a.ts\n"]),
            ),
            (
                "/edge",
                split(&[
                    &[&spaces[..], b"#EX"].concat(),
                    b"TM3U\n#EXTINF:4,\nhttp://192.168.0.1/a.ts\n",
                ]),
            ),
            ("/vt", [b"\x0b".as_slice(), &pl].concat()),
            (
                "/bom",
                [
                    b"\xef\xbb".as_slice(),
                    crate::webfetch::tests::SPLIT,
                    b"\xbf\x1c",
                    &pl,
                ]
                .concat(),
            ),
        ];
        let mut map: Vec<(&'static str, u16, Vec<u8>)> =
            forms.iter().map(|(p, b)| (*p, 200, b.clone())).collect();
        map.push(("/part", 206, pl.clone()));
        map.push(("/video", 200, b"\x47video".to_vec()));
        let s = bodies(map).await?;
        for (p, _) in &forms {
            let url = format!("http://{}{p}", s.addr);
            let hls = relay(&url, "hls", &[s.addr]).await;
            let res = hls.serve(Some(PLAYLIST), &HeaderMap::new()).await;
            assert_eq!(res.status(), StatusCode::OK, "{p}");
            let text = body(res).await?;
            assert!(
                text.starts_with("#EXTM3U\n") && !text.contains("192.168"),
                "{p}: {text:?}"
            );
            let file = relay(&url, "file", &[s.addr]).await;
            let res = file.serve(None, &HeaderMap::new()).await;
            assert_eq!(res.status(), StatusCode::BAD_GATEWAY, "{p} as a file");
            // The debug log gets the fixed reason.
            assert_eq!(
                res.extensions().get::<Fail>().map(|f| f.0),
                Some("a playlist where a file or a part of one was asked for")
            );
        }
        let part = relay(&format!("http://{}/part", s.addr), "hls", &[s.addr]).await;
        assert_eq!(
            part.serve(Some(PLAYLIST), &HeaderMap::new()).await.status(),
            StatusCode::BAD_GATEWAY
        );
        let video = relay(&format!("http://{}/video", s.addr), "hls", &[s.addr]).await;
        let res = video.serve(Some(PLAYLIST), &HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            res.extensions().get::<Fail>().map(|f| f.0),
            Some("the HLS URL did not give a playlist")
        );
        // The control: the same video as a file passes.
        let file = relay(&format!("http://{}/video", s.addr), "file", &[s.addr]).await;
        assert_eq!(
            file.serve(None, &HeaderMap::new()).await.status(),
            StatusCode::OK
        );
        Ok(())
    }

    /// Through the relay: a URI attribute becomes a name, an attribute that is not on the list of
    /// its tag goes (`X-URI`), and spaces around a name go. An unquoted URI and EXT-X-DEFINE give 502, and so
    /// does a playlist of more than 50 000 lines.
    #[tokio::test]
    async fn uri_attributes_are_all_rewritten() -> R {
        let many: Vec<u8> = format!("#EXTM3U\n{}", "#EXTINF:4,\n".repeat(50_000)).into_bytes();
        let s = bodies(vec![
            (
                "/two",
                200,
                b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,X-URI=\"http://192.168.0.1/a\",URI=\"http://192.168.0.1/b\",NAME=\"a,b\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"/k\"\n"
                    .to_vec(),
            ),
            ("/space", 200, b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128, URI=\"/k\"\n".to_vec()),
            ("/bare", 200, b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=http://192.168.0.1/k\n".to_vec()),
            ("/define", 200, b"#EXTM3U\n#EXT-X-DEFINE:NAME=\"h\",VALUE=\"http://192.168.0.1\"\n".to_vec()),
            ("/many", 200, many),
        ])
        .await?;
        let r = relay(&format!("http://{}/two", s.addr), "hls", &[s.addr]).await;
        let res = r.serve(Some(PLAYLIST), &HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body(res).await?,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"u0.m3u8\",NAME=\"a,b\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"u1\"\n"
        );
        for p in ["/bare", "/define", "/many"] {
            let r = relay(&format!("http://{}{p}", s.addr), "hls", &[s.addr]).await;
            assert_eq!(
                r.serve(Some(PLAYLIST), &HeaderMap::new()).await.status(),
                StatusCode::BAD_GATEWAY,
                "{p}"
            );
        }
        let r = relay(&format!("http://{}/space", s.addr), "hls", &[s.addr]).await;
        let res = r.serve(Some(PLAYLIST), &HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body(res).await?,
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"u0\"\n"
        );
        Ok(())
    }

    /// In the playlist of an https item, an http URI becomes `x` (404); an https URI gets a name.
    #[tokio::test]
    async fn https_playlist_has_no_http_names() -> R {
        use crate::webfetch::tests::{acceptor, fetcher, test_roots};
        let s = Server::start_full(
            Some(acceptor("good")?),
            Box::new(|_, _| {
                (
                    200,
                    String::new(),
                    b"#EXTM3U\n#EXTINF:4,\nhttp://web.test/a.ts\n#EXTINF:4,\nb.ts\n".to_vec(),
                )
            }),
        )
        .await?;
        let url = format!("https://web.test:{}/m.m3u8", s.addr.port());
        let item = crate::weburl::check(&url, "hls", HashMap::new(), HashMap::new())
            .unwrap_or_else(|e| panic!("{e:?}"));
        let f = fetcher(
            test_roots()?,
            &[("web.test", vec![vec![s.addr]])],
            &[(s.addr, Class::Public)],
        );
        let r = Relay::new(Arc::new(item), Arc::new(f));
        let res = r.serve(Some(PLAYLIST), &HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body(res).await?,
            "#EXTM3U\n#EXTINF:4,\nx\n#EXTINF:4,\nu0.ts\n"
        );
        assert_eq!(
            r.serve(Some("x"), &HeaderMap::new()).await.status(),
            StatusCode::NOT_FOUND
        );
        Ok(())
    }

    /// The relay of the playlist tests: no server, only [`Relay::rewrite`].
    async fn writer() -> Relay {
        relay("http://127.0.0.1:8080/v/m.m3u8", "hls", &[]).await
    }

    /// A lone `\r` ends a line, as in ExoPlayer and hls.js.
    #[tokio::test]
    async fn cr_ends_a_line() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        assert_eq!(
            w("#EXTM3U\n#EXTINF:4,\r//evil/s.ts\n")?,
            "#EXTM3U\n#EXTINF:4,\nu0.ts\n"
        );
        assert_eq!(
            w("#EXTM3U\n#c\rhttp://192.168.0.1/s.ts\n")?,
            "#EXTM3U\nu1.ts\n"
        );
        Ok(())
    }

    /// A comment line goes, also when it holds a tag.
    #[tokio::test]
    async fn comments_go() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        assert_eq!(
            w("#EXTM3U\n#x#EXT-X-MEDIA:TYPE=AUDIO,URI=\"http://192.168.0.1/a\"\n")?,
            "#EXTM3U\n"
        );
        Ok(())
    }

    /// A hidden URI, form 1: a URI in a hidden attribute (split at the first `=`) gives 502.
    #[tokio::test]
    async fn hidden_attribute_is_refused() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        assert!(w("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,A=BURI=\"//evil/k\"\n").is_err());
        Ok(())
    }

    /// A hidden URI, form 2: a tag that is not on the list goes (X-ASSET-LIST in DATERANGE).
    #[tokio::test]
    async fn daterange_asset_list_goes() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        assert_eq!(
            w(
                "#EXTM3U\n#EXT-X-DATERANGE:ID=\"a\",X-ASSET-LIST=\"//evil/l\"\n#EXT-X-START:TIME-OFFSET=1\n"
            )?,
            "#EXTM3U\n"
        );
        Ok(())
    }

    /// A hidden URI, form 3: EXT-X-DEFINE gives 502 (a player puts its value into the URIs).
    #[tokio::test]
    async fn define_is_refused() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        assert!(
            w("#EXTM3U\n#EXT-X-DEFINE:NAME=\"s\",VALUE=\"/\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"{$s}{$s}evil/k\"\n")
                .is_err()
        );
        Ok(())
    }

    /// An attribute list that is not strict gives 502, and so do a value that is not of its tag, a control
    /// character and a `//` that stays in the output.
    #[tokio::test]
    async fn playlists_are_strict() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        for bad in [
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=http://h/k\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",URI=\"j\"\n",
            "#EXTM3U\n#EXT-X-KEY:method=AES-128\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES/128\n",
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a//b\",NAME=\"a\"\n",
            "#EXTM3U\n#EXT-X-VERSION:x\n",
            "#EXTM3U\n#EXTINF:four,\n",
            "#EXTM3U\n#EXT-X-BYTERANGE:1@\n",
            "#EXTM3U\n#EXT-X-ENDLIST:1\n",
            "#EXTM3U\n#EXTINF:4,\u{2028}x\n",
            "#EXTM3U\n#EXTINF:4,\u{2029}x\n",
            "#EXTM3U\n#EXTINF:4,\u{85}x\n",
            "#EXTM3U\n#EXTINF:4,\u{b}x\n",
            "#EXTM3U\n#EXTINF:4,\tx\n",
        ] {
            assert!(w(bad).is_err(), "{bad:?}");
        }
        Ok(())
    }

    /// The control: the kept tags with their kept attributes. The title of EXTINF goes, and so do a tag and an
    /// attribute that are not on the lists.
    #[tokio::test]
    async fn kept_tags_are_written_again() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        let good = "#EXTM3U\r\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
            #EXT-X-DISCONTINUITY-SEQUENCE:2\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n\
            #EXT-X-PROGRAM-DATE-TIME:2026-11-22T10:00:00Z\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Deutsch, 5.1\",LANGUAGE=\"de\",DEFAULT=YES,X-URI=\"y\",URI=\"a.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1280000,CODECS=\"avc1.4d401f,mp4a.40.2\",RESOLUTION=1280x720,FRAME-RATE=29.970,AUDIO=\"a\",CLOSED-CAPTIONS=NONE\n\
            v.m3u8\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0x0123456789abcdef0123456789abcdef\n\
            #EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n#EXT-X-DISCONTINUITY\n#EXTINF:4.004,Title //x\n\
            #EXT-X-BYTERANGE:1000@720\n s.mp4 \n#EXT-X-ENDLIST\n";
        assert_eq!(
            w(good)?,
            "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
            #EXT-X-DISCONTINUITY-SEQUENCE:2\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Deutsch, 5.1\",LANGUAGE=\"de\",DEFAULT=YES,URI=\"u0.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1280000,CODECS=\"avc1.4d401f,mp4a.40.2\",RESOLUTION=1280x720,FRAME-RATE=29.970,AUDIO=\"a\",CLOSED-CAPTIONS=NONE\n\
            u1.m3u8\n#EXT-X-KEY:METHOD=AES-128,URI=\"u2\",IV=0x0123456789abcdef0123456789abcdef\n\
            #EXT-X-MAP:URI=\"u3.mp4\",BYTERANGE=\"720@0\"\n#EXT-X-DISCONTINUITY\n#EXTINF:4.004,\n\
            #EXT-X-BYTERANGE:1000@720\nu4.m4s\n#EXT-X-ENDLIST\n"
        );
        Ok(())
    }

    /// A quoted value has only plain characters, so an unanchored tag pattern of a
    /// player finds nothing in it. A value that is not plain drops an attribute that a player does not need
    /// (CODECS), and gives 502 for a needed one (GROUP-ID). In NAME, text for the user, each character that is not
    /// plain becomes `_`.
    #[tokio::test]
    async fn quoted_values_are_plain() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        let codecs = w(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"#EXT-X-MEDIA:TYPE=AUDIO,URI=http:/192.168.0.1/a.m3u8,Z=\"\nv.m3u8\n",
        )?;
        assert_eq!(codecs, "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nu0.m3u8\n");
        let bad = [
            "#EXT-X-CONTENT-STEERING:SERVER-URI=http:/evil/s,Z=",
            "a\\b",
            "xURI=",
            "http:/h/x",
            "{$x}",
            "a#b",
        ];
        for v in bad {
            let t = format!("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{v}\",NAME=\"a\"\n");
            assert!(w(&t).is_err(), "GROUP-ID {v}");
        }
        let names = [
            "_EXT-X-CONTENT-STEERING_SERVER-URI_http__evil_s,Z_",
            "a_b",
            "xURI_",
            "http__h_x",
            "__x_",
            "a_b",
        ];
        for (v, want) in bad.iter().zip(names) {
            let t = format!("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"{v}\"\n");
            assert_eq!(
                w(&t)?,
                format!("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"{want}\"\n"),
                "NAME {v}"
            );
        }
        // The control: a plain value with letters of any script stays.
        assert_eq!(
            w(
                "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Français (5.1) + 日本語, a_b@c-d\"\n"
            )?,
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Français (5.1) + 日本語, a_b@c-d\"\n"
        );
        Ok(())
    }

    /// More than 64 attributes in a list, or a line of more than 9 KiB, gives 502. A playlist of
    /// 2 MiB with 63 attributes on each line takes less than 10 s (a loaded machine).
    #[tokio::test]
    async fn lists_are_short() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        let list = |n: usize| {
            (0..n)
                .map(|i| format!("A{i}=1"))
                .collect::<Vec<_>>()
                .join(",")
        };
        assert!(w(&format!("#EXTM3U\n#EXT-X-KEY:METHOD=NONE,{}\n", list(64))).is_err());
        assert_eq!(
            w(&format!("#EXTM3U\n#EXT-X-KEY:METHOD=NONE,{}\n", list(63)))?,
            "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n"
        );
        assert!(
            w(&format!(
                "#EXTM3U\n#EXTINF:4,{}\nx\n",
                "a".repeat(MAX_LINE - 9)
            ))
            .is_err()
        );
        assert!(
            w(&format!(
                "#EXTM3U\n#EXTINF:4,{}\nx\n",
                "a".repeat(MAX_LINE - 10)
            ))
            .is_ok()
        );
        // n-13: a signed segment URL of 8 000 bytes gets a name.
        let signed = format!("http://127.0.0.1:8080/s.ts?sig={}", "a".repeat(7_970));
        assert!(w(&format!("#EXTM3U\n#EXTINF:4,\n{signed}\n"))?.ends_with("\nu1.ts\n"));
        // The 2 MiB case of N-2, in one line and in lines of 63 attributes.
        let one: String = format!(
            "#EXTM3U\n#EXT-X-KEY:{}\n",
            (0..300_000)
                .map(|i| format!("A{i:X}=1"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let line = format!("#EXT-X-KEY:METHOD=NONE,{}\n", list(62));
        let many = format!("#EXTM3U\n{}", line.repeat(MAX_PLAYLIST / line.len()));
        for (what, t, ok) in [("one line", &one, false), ("lines", &many, true)] {
            let start = std::time::Instant::now();
            assert_eq!(w(t).is_ok(), ok, "{what}");
            let took = start.elapsed();
            assert!(took < Duration::from_secs(10), "{what}: {took:?}");
        }
        Ok(())
    }

    /// Spaces around a name go; VIDEO-RANGE stays only as SDR, HLG or PQ;
    /// EXT-X-GAP stays; an unknown playlist type and a SUBTITLES rendition go.
    #[tokio::test]
    async fn small_rewrite_rules() -> R {
        let r = writer().await;
        let w = |t: &str| r.rewrite(t, &r.item.url);
        assert_eq!(
            w(
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:LIVE\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"en\",URI=\"s.m3u8\"\n\
               #EXT-X-STREAM-INF: BANDWIDTH=1,  VIDEO-RANGE =PQ,SUBTITLES=\"s\"\nv.m3u8\n\
               #EXT-X-STREAM-INF:BANDWIDTH=2,VIDEO-RANGE=XYZ\nw.m3u8\n#EXT-X-GAP\n#EXTINF:4,\nx.ts\n"
            )?,
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,VIDEO-RANGE=PQ\nu0.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nu1.m3u8\n#EXT-X-GAP\n#EXTINF:4,\nu2.ts\n"
        );
        // n-10: KEYFORMAT is needed: a DRM key format that is not plain gives 502.
        assert!(
            w("#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"urn:uuid:edef8ba9\"\n").is_err()
        );
        assert_eq!(
            w("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,KEYFORMAT=\"identity\"\n")?,
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,KEYFORMAT=\"identity\"\n"
        );
        // n-2: a quoted VIDEO-RANGE goes. n-8: a TYPE that is not known, or quoted, gives 502.
        assert_eq!(
            w("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,VIDEO-RANGE=\"PQ\"\nv.m3u8\n")?,
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nu0.m3u8\n"
        );
        for t in ["TYPE=X", "TYPE=\"AUDIO\""] {
            assert!(
                w(&format!(
                    "#EXTM3U\n#EXT-X-MEDIA:{t},GROUP-ID=\"a\",NAME=\"a\"\n"
                ))
                .is_err(),
                "{t}"
            );
        }
        Ok(())
    }

    /// A part that is not a playlist gets its type from its first bytes, also when they come in parts of fewer
    /// than 8 bytes; the type of the web server does not pass. An HLS name with another ending gives 404.
    #[tokio::test]
    async fn parts_get_the_type_of_their_bytes() -> R {
        assert_eq!(part_type(b"\x47\x40"), "video/mp2t");
        for b in [
            &b"\0\0\0\x18ftypiso"[..],
            b"\0\0\0\x18stypmsd",
            b"\0\0\0\x10moof",
            b"\0\0\0\x10sidx",
        ] {
            assert_eq!(part_type(b), "video/mp4", "{b:?}");
        }
        assert_eq!(part_type(b"\xff\xf1\x50"), "audio/aac");
        assert_eq!(part_type(b"\xff\xf9\x50"), "audio/aac");
        assert_eq!(part_type(b"ID3\x04\0"), "audio/aac");
        // MP3 (layer 3), a key, a short MP4 box, a short ID3 start.
        for b in [
            &b"\xff\xfb\x90"[..],
            b"0123456789abcdef",
            b"\0\0\0\x18fty",
            b"ID",
        ] {
            assert_eq!(part_type(b), "application/octet-stream", "{b:?}");
        }
        let s = Server::start_full(
            None,
            Box::new(|p, _| match p {
                "/m" => (
                    200,
                    "Content-Type: image/jpeg\r\n".into(),
                    b"#EXTM3U\n#EXTINF:4,\n/s\n".to_vec(),
                ),
                "/s" => (
                    200,
                    "Content-Type: image/jpeg\r\n".into(),
                    split(&[b"\0\0", b"\0\x18ft", b"ypisom\0\0"]),
                ),
                "/p" => (
                    200,
                    String::new(),
                    b"#EXTM3U\n#EXTINF:4,\n/a.AAC\n#EXTINF:4,\n/b.mp3\n".to_vec(),
                ),
                "/a.AAC" => (200, String::new(), b"ID3\x04\0\0\0\0".to_vec()),
                _ => (404, String::new(), Vec::new()),
            }),
        )
        .await?;
        let r = relay(&format!("http://{}/m", s.addr), "hls", &[s.addr]).await;
        let top = body(r.serve(Some(PLAYLIST), &HeaderMap::new()).await).await?;
        assert_eq!(top, "#EXTM3U\n#EXTINF:4,\nu0.ts\n");
        let res = r.serve(Some("u0.ts"), &HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .map(|v| v.as_bytes()),
            Some(&b"video/mp4"[..])
        );
        assert_eq!(body(res).await?.as_bytes(), b"\0\0\0\x18ftypisom\0\0");
        // Packed audio: the ending of the path gives the name, an ID3 start the type.
        let r2 = relay(&format!("http://{}/p", s.addr), "hls", &[s.addr]).await;
        let top = body(r2.serve(Some(PLAYLIST), &HeaderMap::new()).await).await?;
        assert_eq!(top, "#EXTM3U\n#EXTINF:4,\nu0.aac\n#EXTINF:4,\nu1.mp3\n");
        let res = r2.serve(Some("u0.aac"), &HeaderMap::new()).await;
        assert_eq!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .map(|v| v.as_bytes()),
            Some(&b"audio/aac"[..])
        );
        for n in ["u0", "u0.m4s", "u0.mp4", "u0.m3u8"] {
            assert_eq!(
                r.serve(Some(n), &HeaderMap::new()).await.status(),
                StatusCode::NOT_FOUND,
                "{n}"
            );
        }
        Ok(())
    }
}
