//! REQ-WEB-050: YouTube on Google Cast. `CastYouTube` gives a video ID. The session starts the YouTube app of the
//! device (`backend::Backend::youtube_screen`) and gives the video to the app through the lounge interface of
//! `youtube.com`, which Google does not document. Only these go to `youtube.com`: the video ID, the start position,
//! the screen ID of the device, the lounge token that `youtube.com` gave for it, a random client ID of 26 letters,
//! the client name `sjurygg` and the app string [`CLIENT_APP`]. No Google account. Google also sees the IP address
//! of the computer.
//!
//! The request fields are from the MIT-licensed Python library casttube (Uri Katz), and from the probe of sjurygg2go.
//! No code is copied.

use std::collections::HashMap;
use std::sync::Arc;

use sjurygg_dbus::Error;
use zbus::OwnedVariant;

use crate::webfetch::Fetcher;
use crate::weburl::{Headers, Kind, WebItem, WebUrl, check_options, check_url};

/// The text of `Error.YouTubeUnavailable` and of the item error. It never holds a token.
pub const UNAVAILABLE: &str = "YouTube did not accept the cast. YouTube casts use an interface that Google does \
                               not document, and they can stop working without notice.";
/// The option keys of `CastYouTube`.
pub const OPTION_KEYS: [&str; 2] = ["title", "start"];
/// The lounge interface. Tests give their own base URL to the session (`SessionConfig::lounge`).
const BASE: &str = "https://www.youtube.com";
/// The time limit of the start of the YouTube app, its screen ID and the three lounge requests together. It stays
/// below the wait of `CastYouTube`, so that a slow `youtube.com` gives the error in the call.
pub const DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);
/// The most bytes of one answer.
const MAX_ANSWER: usize = 64 * 1024;
/// The client app that casttube gives. The bind refuses an unknown app (inferred, not checked).
const CLIENT_APP: &str = "android-phone-13.14.55";

/// A video ID: exactly 11 characters of `A-Z a-z 0-9 _ -`.
pub fn is_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Checks a `CastYouTube` call. A title that is empty becomes the video ID.
pub fn check(video_id: &str, options: HashMap<String, OwnedVariant>) -> Result<WebItem, Error> {
    if !is_video_id(video_id) {
        return Err(Error::InvalidArgument(
            "video_id: not 11 characters of A-Z, a-z, 0-9, _ and -".into(),
        ));
    }
    let (title, _, start) = check_options(options, &OPTION_KEYS)?;
    let url = check_url(&format!("{BASE}/watch?v={video_id}"))
        .map_err(|e| Error::InvalidArgument(e.into()))?;
    Ok(WebItem {
        url,
        kind: Kind::File,
        headers: Headers::default(),
        title: if title.is_empty() {
            video_id.to_owned()
        } else {
            title
        },
        page: None,
        start,
        youtube: Some(video_id.to_owned()),
    })
}

/// `application/x-www-form-urlencoded`: each byte that is not unreserved is `%XX`.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn form(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The value after `["<key>","` in a bind answer, when it has only `A-Z a-z 0-9 _ -` and at most 128 characters.
fn bind_value(answer: &str, key: &str) -> Option<String> {
    let start = answer.find(&format!("[\"{key}\",\""))? + key.len() + 5;
    let v = answer[start..].split('"').next()?;
    let ok = (1..=128).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    ok.then(|| v.to_owned())
}

/// The lounge interface and the HTTP client for it.
pub struct Lounge {
    pub base: WebUrl,
    pub fetcher: Arc<Fetcher>,
}

impl Lounge {
    /// `www.youtube.com` with the client of the daemon (system roots, TLS on).
    pub fn production() -> Result<Self, String> {
        Ok(Self {
            base: check_url(BASE).map_err(str::to_owned)?,
            fetcher: crate::webfetch::shared().map_err(|e| e.to_string())?,
        })
    }

    async fn post(
        &self,
        path_and_query: &str,
        token: Option<&str>,
        body: String,
        step: &str,
    ) -> Result<String, String> {
        let url = check_url(&format!(
            "{}{path_and_query}",
            self.base.uri.to_string().trim_end_matches('/')
        ))
        .map_err(|e| format!("{step}: {e}"))?;
        let headers: Vec<(&'static str, &str)> = token
            .map(|t| ("x-youtube-loungeid-token", t))
            .into_iter()
            .collect();
        let (status, body) = self
            .fetcher
            .post_form(&url, &headers, body, MAX_ANSWER)
            .await
            .map_err(|e| format!("{step}: {}", e.reason()))?;
        if !status.is_success() {
            return Err(format!("{step}: HTTP {}", status.as_u16()));
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// Gets a lounge token for `screen`, opens a lounge session and sets the playlist to `video` at `start`
    /// seconds. The error is for the log: a step and an HTTP status or a fixed reason, never a token.
    pub async fn play(&self, screen: &str, video: &str, start: f64) -> Result<(), String> {
        let answer = self
            .post(
                "/api/lounge/pairing/get_lounge_token_batch",
                None,
                form(&[("screen_ids", screen)]),
                "lounge token",
            )
            .await?;
        let json: serde_json::Value = serde_json::from_str(&answer)
            .map_err(|_| "lounge token: the answer is not JSON".to_owned())?;
        let token = json["screens"][0]["loungeToken"]
            .as_str()
            .filter(|t| (1..=4096).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or("lounge token: the answer has no valid token")?;
        let mut id = [0u8; 26];
        getrandom::fill(&mut id).map_err(|e| format!("bind: {e}"))?;
        let id: String = id.iter().map(|b| char::from(b'a' + b % 26)).collect();
        let answer = self
            .post(
                "/api/lounge/bc/bind?RID=0&VER=8&CVER=1",
                Some(token),
                form(&[
                    ("device", "REMOTE_CONTROL"),
                    ("id", &id),
                    ("name", "sjurygg"),
                    ("mdx-version", "3"),
                    ("pairing_type", "cast"),
                    ("app", CLIENT_APP),
                ]),
                "bind",
            )
            .await?;
        let sid = bind_value(&answer, "c").ok_or("bind: the answer has no SID")?;
        let gsession = bind_value(&answer, "S").ok_or("bind: the answer has no gsessionid")?;
        let time = format!("{start}");
        self.post(
            &format!("/api/lounge/bc/bind?SID={sid}&gsessionid={gsession}&RID=1&VER=8&CVER=1"),
            Some(token),
            form(&[
                ("count", "1"),
                ("req0__sc", "setPlaylist"),
                ("req0_videoId", video),
                ("req0_listId", ""),
                ("req0_currentTime", &time),
                ("req0_currentIndex", "-1"),
                ("req0_audioOnly", "false"),
            ]),
            "setPlaylist",
        )
        .await
        .map(drop)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use zbus::Variant;

    /// UT-WEB-050: the video ID and the options of `CastYouTube`.
    #[test]
    fn ut_web_050_arguments() {
        let opts = |v: &[(&str, Variant<'_>)]| -> HashMap<String, OwnedVariant> {
            v.iter()
                .map(|(k, v)| {
                    (
                        (*k).to_owned(),
                        v.try_to_owned().unwrap_or_else(|_| OwnedVariant::from(0u8)),
                    )
                })
                .collect()
        };
        let ok = check("dQw4w9WgXcQ", opts(&[("start", Variant::from(30.0))]));
        assert!(
            matches!(&ok, Ok(w) if w.youtube.as_deref() == Some("dQw4w9WgXcQ")
                && w.start == Some(30.0) && w.title == "dQw4w9WgXcQ"),
            "{ok:?}"
        );
        let t = check("a_b-C123456", opts(&[("title", Variant::from("A\u{7}b"))]));
        assert_eq!(t.map(|w| w.title).ok().as_deref(), Some("Ab"));
        for bad in [
            "",
            "dQw4w9WgXc",
            "dQw4w9WgXcQQ",
            "dQw4w9WgXc/",
            "dQw4w9WgXc%",
            "dQw4w9WgXcé",
        ] {
            assert!(
                matches!(check(bad, HashMap::new()), Err(Error::InvalidArgument(_))),
                "{bad:?}"
            );
        }
        for o in [
            opts(&[("page_url", Variant::from("https://a.b/"))]),
            opts(&[("start", Variant::from(-1.0))]),
            opts(&[("start", Variant::from(1e8))]),
            opts(&[("start", Variant::from("5"))]),
            opts(&[("title", Variant::from(5u32))]),
        ] {
            assert!(
                matches!(check("dQw4w9WgXcQ", o), Err(Error::InvalidArgument(_))),
                "options"
            );
        }
    }

    /// A fake `youtube.com` at `https://web.test` (test CA): the lounge token, the bind and the playlist. With
    /// `refuse`, the bind answers 401 as for a bad token. The server records each request with its body.
    pub(crate) async fn fake_lounge(
        refuse: bool,
    ) -> std::io::Result<(crate::webfetch::tests::Server, Lounge)> {
        fake_lounge_from(if refuse { 0 } else { usize::MAX }).await
    }

    /// The same, but the binds from number `refuse_from` on (0 is the first) answer 401.
    pub(crate) async fn fake_lounge_from(
        refuse_from: usize,
    ) -> std::io::Result<(crate::webfetch::tests::Server, Lounge)> {
        use crate::webfetch::tests::{Server, acceptor, fetcher, test_roots};
        let binds = std::sync::atomic::AtomicUsize::new(0);
        let web = Server::start_full(
            Some(acceptor("good")?),
            Box::new(move |path, _| {
                let refuse = path.starts_with("/api/lounge/bc/bind?RID=0")
                    && binds.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= refuse_from;
                let ok = |b: &str| (200, String::new(), b.as_bytes().to_vec());
                match path {
                    "/api/lounge/pairing/get_lounge_token_batch" => {
                        ok(r#"{"screens":[{"screenId":"screen-1","loungeToken":"tok-secret"}]}"#)
                    }
                    "/api/lounge/bc/bind?RID=0&VER=8&CVER=1" if refuse => {
                        (401, String::new(), b"Invalid lounge id token".to_vec())
                    }
                    "/api/lounge/bc/bind?RID=0&VER=8&CVER=1" => ok(
                        "70\n[[0,[\"c\",\"6B424087CEAC57F2\",\"\",8]]\n,[1,[\"S\",\"qwpf-EIX_n\"]]\n]",
                    ),
                    p if p.starts_with("/api/lounge/bc/bind?SID=6B424087CEAC57F2&gsessionid=qwpf-EIX_n&RID=1") => {
                        ok("ok")
                    }
                    _ => (404, String::new(), Vec::new()),
                }
            }),
        )
        .await?;
        let f = fetcher(
            test_roots()?,
            &[("web.test", vec![vec![web.addr]])],
            &[(web.addr, crate::webfetch::Class::Public)],
        );
        let lounge = Lounge {
            base: check_url(&format!("https://web.test:{}", web.addr.port()))
                .map_err(std::io::Error::other)?,
            fetcher: Arc::new(f),
        };
        Ok((web, lounge))
    }

    /// The three requests: the screen ID, the token only in the header, the video and the start.
    #[tokio::test]
    async fn ut_web_050_lounge_requests() -> Result<(), Box<dyn std::error::Error>> {
        let (web, lounge) = fake_lounge(false).await?;
        lounge.play("screen-1", "dQw4w9WgXcQ", 12.5).await?;
        let heads = web.heads();
        assert_eq!(heads.len(), 3, "{heads:?}");
        assert!(
            heads[0].ends_with("\r\n\r\nscreen_ids=screen-1"),
            "{}",
            heads[0]
        );
        assert!(heads[0].starts_with("POST "), "{}", heads[0]);
        for h in &heads[1..] {
            assert!(
                h.contains("x-youtube-loungeid-token: tok-secret\r\n"),
                "{h}"
            );
        }
        assert!(
            heads[1].contains("device=REMOTE_CONTROL&id="),
            "{}",
            heads[1]
        );
        assert!(
            heads[2].ends_with(
                "count=1&req0__sc=setPlaylist&req0_videoId=dQw4w9WgXcQ&req0_listId=&req0_currentTime=12.5\
                 &req0_currentIndex=-1&req0_audioOnly=false"
            ),
            "{}",
            heads[2]
        );
        // A refused bind is an error without the token.
        let (_web, refusing) = fake_lounge(true).await?;
        let e = refusing.play("screen-1", "dQw4w9WgXcQ", 0.0).await;
        assert_eq!(e, Err("bind: HTTP 401".to_owned()));
        Ok(())
    }

    #[test]
    fn bind_answer_and_form() {
        let a = "669\n[[0,[\"c\",\"6B424087CEAC57F2\",\"\",8]]\n,[1,[\"S\",\"qwpf-EIX_n\"]]\n]";
        assert_eq!(bind_value(a, "c").as_deref(), Some("6B424087CEAC57F2"));
        assert_eq!(bind_value(a, "S").as_deref(), Some("qwpf-EIX_n"));
        assert_eq!(bind_value("[\"c\",\"a&b\"]", "c"), None);
        assert_eq!(bind_value("[\"S\",\"\"]", "S"), None);
        assert_eq!(form(&[("a b", "x&y=z"), ("c", "")]), "a%20b=x%26y%3Dz&c=");
    }
}
