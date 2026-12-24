//! Runs `ffmpeg` to make H.264 and AAC HLS segments in a private folder (REQ-MED-010 … REQ-MED-013). The media file
//! is untrusted input (trust boundary B5): `ffmpeg` reads the file that `sources` opened, through
//! `/proc/self/fd/0`, with a fixed demuxer and `-protocol_whitelist file`. It never opens the path again.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use sjurygg_core::plan::{
    self, AUDIO_BITRATE, Capabilities, Container, Output, Probe, Reason, VideoCodec, VideoStream,
};
use sjurygg_core::settings::{DeviceLimit, Gpu, ImageTransition};
use tokio::process::Child;

use crate::image;
use crate::planner;

/// Seconds of one HLS segment.
const SEGMENT: u32 = 4;
/// Segments in the playlist. ffmpeg deletes older ones (the folder is on a tmpfs). With the segment
/// that ffmpeg writes and the one that `delete_segments` keeps, the folder holds at most `LIST_SIZE + 2` segments:
/// about 70 MB at 8 Mb/s.
const LIST_SIZE: u32 = 15;
/// Seconds that ffmpeg reads at full speed before it slows to the play speed (`-readrate 1`).
const BURST: u32 = 10;
/// Live transcodes only (a VOD transcode has a playlist of the whole item from the start). Items with this many seconds
/// or less left to play get a burst over the rest of the item (a receiver near
/// the live edge of the playlist buffers at the start). ffmpeg then writes `#EXT-X-ENDLIST` about 2 s after the start
/// with VAAPI.
// ponytail: 40 s keeps the whole item in the playlist (`LIST_SIZE * SEGMENT` = 60 s, less a margin of two segments),
// so ffmpeg deletes no segment of it, and tmpfs holds at most about 40 MB at 8 Mb/s. A longer item keeps `BURST`.
// Raise it only together with `LIST_SIZE`. Known limit: a container that claims a short duration but holds more runs
// up to `SHORT_ITEM` s ahead, so `MAX_PAUSE` (computed from `BURST`) is too long for it.
const SHORT_ITEM: f64 = 40.0;

/// Seconds that ffmpeg reads at full speed before `-readrate 1`: the whole item and one second when the probed
/// `duration` is at most [`SHORT_ITEM`], else [`BURST`].
fn burst(duration: Option<f64>) -> u32 {
    match duration {
        Some(d) if short(d) => d.ceil() as u32 + 1,
        _ => BURST,
    }
}

/// True when [`burst`] covers the whole of `rest` seconds.
fn short(rest: f64) -> bool {
    rest > 0.0 && rest <= SHORT_ITEM
}

/// The longest wait of [`start`] for `#EXT-X-ENDLIST` of a short item.
const ENDLIST_WAIT: Duration = Duration::from_secs(10);
/// Live transcodes only. A pause longer than this lets the play position fall out of the playlist: ffmpeg runs `BURST`
/// seconds ahead and goes on at the play speed. Two segments are the margin. The session then starts a new transcode
/// on resume. A VOD transcode restarts ffmpeg when the receiver asks for a removed segment.
pub const MAX_PAUSE: Duration =
    Duration::from_secs((LIST_SIZE * SEGMENT - BURST - 2 * SEGMENT) as u64);
const SEGMENT_PREFIX: &str = "s";
const SEGMENT_SUFFIX: &str = ".ts";
/// The first segment must be ready in this time.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Time limit of the 1-frame test encode of [`pick`].
const TEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const PLAYLIST: &str = "index.m3u8";
/// The playlist of ffmpeg in a VOD transcode. The server does not serve it: [`hls_mime`] does not know the name.
const FF_PLAYLIST: &str = "ff.m3u8";
/// The longest time that the server holds a request of a segment that ffmpeg did not write yet.
pub const HOLD: Duration = Duration::from_secs(20);
/// Requests that wait for a segment at one time, for each transcode. More get 503 (B2: the server is on the LAN).
const MAX_WAITING: usize = 4;
/// At most this many restarts of ffmpeg in [`RESTART_WINDOW`], for each transcode (B2).
const MAX_RESTARTS: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(30);
/// A missing segment up to this many after the newest one comes from the running ffmpeg: the request waits. A later
/// one restarts ffmpeg there. 0: only the segment that ffmpeg writes now waits, at most about 4 s at `-readrate 1`.
/// With 2, a seek to newest + 2 waited 14.3 s for 3 segments at the play speed (the receiver wants
/// 3 before it plays); a restart takes about 4.8 s (B17-1). In normal play the receiver asks for one segment at a
/// time, never past newest + 1 (B10, B11, B13a: the longest wait was 303 ms).
const NEAR: u32 = 0;
/// The first segments of a run, which wait with a margin of this many minus 1 (see `wait_for`).
const START_NEAR: u32 = 3;
/// A VOD playlist has at most 24 h of segments (a crafted duration must not make a large playlist). A
/// longer item is live.
const MAX_SEGMENTS: u32 = 21_600;

/// The segments of a VOD playlist for `d` seconds: one for each forced key frame at a multiple of [`SEGMENT`]. ffmpeg
/// forces no key frame after the start of the last one ([`args`]), so a rest of less than 1 s stays in the last
/// segment.
fn segment_count(d: f64) -> u32 {
    ((d - 1.0) / f64::from(SEGMENT))
        .floor()
        .clamp(0.0, f64::from(MAX_SEGMENTS)) as u32
        + 1
}

/// The playlist that the daemon serves for a transcode of `d` seconds: VOD with all segments, so that the
/// receiver has no live window.
pub fn vod_playlist(d: f64) -> String {
    let n = segment_count(d);
    let seg = f64::from(SEGMENT);
    let last = (d - seg * f64::from(n - 1)).max(0.1);
    let mut p = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n",
        last.max(seg).ceil() as u32
    );
    for i in 0..n {
        let len = if i + 1 == n { last } else { seg };
        p.push_str(&format!(
            "#EXTINF:{len:.6},\n{SEGMENT_PREFIX}{i}{SEGMENT_SUFFIX}\n"
        ));
    }
    p.push_str("#EXT-X-ENDLIST\n");
    p
}

/// The index of a segment name `s<n>.ts`: 1 to 6 digits, no leading zero.
pub fn segment_index(name: &str) -> Option<u32> {
    let n = name
        .strip_prefix(SEGMENT_PREFIX)?
        .strip_suffix(SEGMENT_SUFFIX)?;
    let digits = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let ok = digits && n.len() <= 6 && (n == "0" || !n.starts_with('0'));
    ok.then(|| n.parse().ok()).flatten()
}

/// The largest playlist that [`read_playlist`] reads. A live list of 15 segments has about 1 KiB.
const MAX_PLAYLIST: u64 = 1 << 20;

/// Reads a playlist in the HLS folder, which ffmpeg can write (B5): no link, no FIFO (the open does not wait), only
/// a regular file of at most [`MAX_PLAYLIST`] bytes. Any other file is an error at once.
pub fn read_playlist(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let f = crate::platform::open_nofollow(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other("the playlist is not a regular file"));
    }
    let mut text = String::new();
    f.take(MAX_PLAYLIST + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_PLAYLIST {
        return Err(std::io::Error::other("the playlist is too large"));
    }
    Ok(text)
}

/// True for a regular file. ffmpeg can write the HLS folder (B5), so a link is never followed: its target is outside the
/// sandbox, and the answer would tell whether it is there.
fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// The tags that the hls muxer of ffmpeg writes with the options of [`args`].
const LIVE_TAGS: [&str; 10] = [
    "#EXTM3U",
    "#EXT-X-VERSION",
    "#EXT-X-TARGETDURATION",
    "#EXT-X-MEDIA-SEQUENCE",
    "#EXT-X-DISCONTINUITY-SEQUENCE",
    "#EXT-X-PLAYLIST-TYPE",
    "#EXT-X-INDEPENDENT-SEGMENTS",
    "#EXTINF",
    "#EXT-X-DISCONTINUITY",
    "#EXT-X-ENDLIST",
];

/// The playlist of a live transcode for the receiver, made again from the playlist of ffmpeg (B5: ffmpeg can be
/// compromised). Only the tags of [`LIVE_TAGS`] with a plain value (letters, digits, `.`, `,`, `-`: no URI and no
/// quoted text) and segment names that [`segment_index`] accepts stay. All other lines go.
pub fn live_playlist(text: &str) -> String {
    let keep = |l: &str| {
        segment_index(l).is_some()
            || LIVE_TAGS.iter().any(|t| {
                l.strip_prefix(t).is_some_and(|v| {
                    v.is_empty()
                        || v.strip_prefix(':').is_some_and(|v| {
                            v.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b".,-".contains(&b))
                        })
                })
            })
    };
    text.lines()
        .filter(|l| keep(l))
        .flat_map(|l| [l, "\n"])
        .collect()
}

/// The state of a VOD transcode that the HTTP server shares. Only the session task starts ffmpeg: a request
/// asks it through `restart`, which holds one request at a time.
pub struct Vod {
    dir: PathBuf,
    segments: u32,
    /// The playlist of [`vod_playlist`]. The server serves it from memory, never from the folder, which ffmpeg can
    /// write (B5).
    playlist: String,
    /// The first segment of the running ffmpeg.
    first: std::sync::atomic::AtomicU32,
    /// The running ffmpeg ended with success: a missing segment after `first` does not come.
    done: std::sync::atomic::AtomicBool,
    restart: tokio::sync::mpsc::Sender<u32>,
    waiting: Arc<tokio::sync::Semaphore>,
    restarts: std::sync::Mutex<std::collections::VecDeque<tokio::time::Instant>>,
}

/// What the server does with a segment request.
#[derive(Debug, PartialEq, Eq)]
pub enum Wait {
    /// The segment is in the folder.
    Ready,
    /// 404: not a segment of the item, or a segment that does not come.
    Missing,
    /// 503: too many requests wait, too many restarts, or the segment did not come in [`HOLD`].
    Busy,
}

impl Vod {
    pub fn playlist(&self) -> &str {
        &self.playlist
    }

    fn path(&self, k: u32) -> PathBuf {
        self.dir
            .join(format!("{SEGMENT_PREFIX}{k}{SEGMENT_SUFFIX}"))
    }

    /// The newest segment in the folder from `first` on. A restart removes the segments of the run before, and
    /// `delete_segments` removes old ones, so the scan finds the largest index, not a row from `first`.
    fn newest(&self, first: u32) -> Option<u32> {
        std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str().and_then(segment_index))
            .filter(|i| *i >= first)
            .max()
    }

    /// One restart more, when the limit allows it.
    fn may_restart(&self) -> bool {
        let mut r = self
            .restarts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = tokio::time::Instant::now();
        while r
            .front()
            .is_some_and(|t| now.duration_since(*t) > RESTART_WINDOW)
        {
            r.pop_front();
        }
        if r.len() >= MAX_RESTARTS {
            return false;
        }
        r.push_back(now);
        true
    }

    /// Waits until segment `k` is in the folder, at most [`HOLD`]. The next [`NEAR`] + 1 segments after the newest
    /// one come from the running ffmpeg; before the run has written [`START_NEAR`] segments, the next
    /// [`START_NEAR`]. Any other segment restarts ffmpeg at `k` (a seek, or a segment that `delete_segments`
    /// removed). After a run ended with success, a segment past its newest one is missing: the run does not grow.
    /// Over the restart limit, the request waits for a free restart.
    pub async fn wait_for(&self, k: u32) -> Wait {
        use std::sync::atomic::Ordering::SeqCst;
        if k >= self.segments {
            return Wait::Missing;
        }
        if is_file(&self.path(k)) {
            return Wait::Ready;
        }
        let Ok(_slot) = self.waiting.clone().try_acquire_owned() else {
            return Wait::Busy;
        };
        let end = tokio::time::Instant::now() + HOLD;
        let mut asked = false;
        while tokio::time::Instant::now() < end {
            if is_file(&self.path(k)) {
                return Wait::Ready;
            }
            let first = self.first.load(SeqCst);
            let lo = self.newest(first).map_or(first, |n| n + 1);
            // A slow encoder at the start of a run: the receiver can ask for s2 while ffmpeg writes s0 or s1. Before a
            // run has written 3 segments the request waits (the old rule). The first run of the item is the case
            // first = 0.
            if self.done.load(SeqCst) && k >= lo {
                return Wait::Missing;
            }
            let near = if lo < first + START_NEAR {
                START_NEAR - 1
            } else {
                NEAR
            };
            let comes = (lo..=lo + near).contains(&k);
            if comes {
                asked = false;
            } else if !asked {
                // A full channel: a restart is on its way. This request asks again after it, if it still needs to.
                match self.restart.try_reserve() {
                    Ok(permit) if self.may_restart() => {
                        permit.send(k);
                        asked = true;
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => {
                        return Wait::Missing;
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Wait::Busy
    }
}

/// The MIME type of an HLS file name that ffmpeg makes: [`PLAYLIST`] or a segment `s<n>.ts`. `None` for any other
/// name.
pub fn hls_mime(name: &str) -> Option<&'static str> {
    if name == PLAYLIST {
        return Some("application/vnd.apple.mpegurl");
    }
    segment_index(name).map(|_| "video/mp2t")
}
/// The smallest side that the VAAPI encoder takes.
const VAAPI_MIN: u32 = 128;

impl TranscodeError {
    /// The error of a failed start: a missing tool is [`TranscodeError::NoFfmpeg`] (REQ-MED-014).
    pub fn from_spawn(e: std::io::Error) -> Self {
        if let Some(why) = planner::NoSandbox::of(&e) {
            return TranscodeError::NoSandbox(why);
        }
        match e.kind() {
            std::io::ErrorKind::NotFound => TranscodeError::NoFfmpeg,
            _ => TranscodeError::Run(e),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TranscodeError {
    #[error(
        "ffmpeg is not installed, so sjurygg cannot convert the file. Install the ffmpeg package of your system, \
         for example: sudo dnf install ffmpeg, sudo apt install ffmpeg, or sudo pacman -S ffmpeg"
    )]
    NoFfmpeg,
    #[error(
        "ffprobe is not installed, so sjurygg cannot examine the file. ffprobe is part of ffmpeg: install the \
         package of your system that contains ffprobe, for example: sudo dnf install ffmpeg, sudo apt install \
         ffmpeg, or sudo pacman -S ffmpeg"
    )]
    NoFfprobe,
    /// REQ-ARC-007: the sandbox does not work, so ffmpeg does not run.
    #[error("{0}")]
    NoSandbox(String),
    #[error("could not run ffmpeg: {0}")]
    Run(#[from] std::io::Error),
    #[error("sjurygg cannot convert this file type")]
    Unsupported,
    #[cfg_attr(unix, error("XDG_RUNTIME_DIR is not set"))]
    #[cfg_attr(windows, error("LOCALAPPDATA is not set"))]
    NoRuntimeDir,
    #[error("ffmpeg could not convert the file")]
    Failed,
    #[error("ffmpeg did not start the stream in time")]
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Encoder {
    /// VAAPI on this render node.
    Vaapi(PathBuf),
    Nvenc,
    X264,
}

/// The `ffmpeg` program as the encoder test saw it: the real path, size, modification time and inode. A new package
/// changes it.
// ponytail: only the ffmpeg file. A new libavcodec without a new ffmpeg file keeps the old pick until a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp(PathBuf, u64, Option<std::time::SystemTime>, u64);

fn stamp(ffmpeg: &Path) -> Option<Stamp> {
    let path = std::fs::canonicalize(planner::find(ffmpeg)?).ok()?;
    let m = std::fs::metadata(&path).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&m);
    // Windows: no stable file index in std; path, size and time remain.
    #[cfg(windows)]
    let ino = 0;
    Some(Stamp(path, m.len(), m.modified().ok(), ino))
}

/// The `ffmpeg` and `ffprobe` programs and the encoder choice of the settings (REQ-MED-012). Cheap to clone: the
/// clones share the encoder test. The manager keeps one for the daemon.
#[derive(Clone)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    gpu: Gpu,
    encoder: Arc<tokio::sync::Mutex<Option<(Stamp, Encoder)>>>,
}

impl Tools {
    pub fn new(gpu: Gpu) -> Self {
        Self {
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            gpu,
            encoder: Arc::default(),
        }
    }

    /// These tools, or new ones when the `gpu` setting changed.
    pub fn for_gpu(&self, gpu: Gpu) -> Self {
        if gpu == self.gpu {
            return self.clone();
        }
        Self {
            gpu,
            encoder: Arc::default(),
            ..self.clone()
        }
    }

    /// The text for a missing `ffprobe`: it names ffmpeg when that is missing too.
    pub async fn no_ffprobe(&self) -> TranscodeError {
        // `ffmpeg -version` needs no more than `ffprobe`: the limits of `Job::Probe`.
        let Ok(mut ffmpeg) = planner::command(&self.ffmpeg, planner::Job::Probe) else {
            return TranscodeError::NoFfmpeg;
        };
        ffmpeg
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let ffmpeg = match planner::spawn_confined(&mut ffmpeg, planner::Job::Probe) {
            Ok(mut c) => c.wait().await,
            Err(e) => Err(e),
        };
        if ffmpeg.is_ok_and(|s| s.success()) {
            TranscodeError::NoFfprobe
        } else {
            TranscodeError::NoFfmpeg
        }
    }

    /// Runs the encoder test now, so that a later transcode does not wait for it.
    #[cfg(all(test, feature = "it"))]
    pub(crate) async fn warm(&self) {
        self.encoder().await;
    }

    /// The encoder, tested once for each `ffmpeg` program (a stat for each call). Without `ffmpeg` each test
    /// fails, so the choice is not kept. After the user installs or replaces `ffmpeg`, the next transcode tests the
    /// encoders again (no daemon restart).
    async fn encoder(&self) -> Encoder {
        let Some(now) = stamp(&self.ffmpeg) else {
            return Encoder::X264;
        };
        let mut kept = self.encoder.lock().await;
        match kept.as_ref() {
            Some((s, e)) if *s == now => e.clone(),
            _ => {
                let e = pick(&self.ffmpeg, self.gpu, render_nodes()).await;
                *kept = Some((now, e.clone()));
                e
            }
        }
    }
}

/// The DRM render nodes, `/dev/dri/renderD*`.
pub(crate) fn render_nodes() -> Vec<PathBuf> {
    let mut n: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    n.sort();
    n
}

fn codec(e: &Encoder) -> &'static str {
    match e {
        Encoder::Vaapi(_) => "h264_vaapi",
        Encoder::Nvenc => "h264_nvenc",
        Encoder::X264 => "libx264",
    }
}

fn hw_args(e: &Encoder) -> Vec<OsString> {
    match e {
        Encoder::Vaapi(node) => {
            let mut dev = OsString::from("vaapi=va:");
            dev.push(node);
            vec![
                "-init_hw_device".into(),
                dev,
                "-filter_hw_device".into(),
                "va".into(),
            ]
        }
        Encoder::Nvenc | Encoder::X264 => vec![],
    }
}

/// The pixel format filter at the end of the video filters: 8-bit 4:2:0, which every H.264 receiver decodes.
fn pixel_filter(e: &Encoder) -> &'static str {
    match e {
        Encoder::Vaapi(_) => "format=nv12,hwupload",
        Encoder::Nvenc | Encoder::X264 => "format=yuv420p",
    }
}

/// Encodes 1 frame with `e`. VAAPI needs at least 128×128.
async fn works(ffmpeg: &Path, e: &Encoder) -> bool {
    let Ok(mut c) = planner::command(ffmpeg, planner::Job::EncoderTest) else {
        return false;
    };
    c.args(["-v", "error", "-nostdin"])
        .args(hw_args(e))
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=black:s=256x256:d=1",
            "-frames:v",
            "1",
        ])
        .args(["-vf", pixel_filter(e), "-c:v", codec(e), "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(mut c) = planner::spawn_confined(&mut c, planner::Job::EncoderTest) else {
        return false;
    };
    matches!(tokio::time::timeout(TEST_TIMEOUT, c.wait()).await, Ok(Ok(s)) if s.success())
}

/// REQ-MED-012: VAAPI or NVENC when a test encode works, else `libx264`.
async fn pick(ffmpeg: &Path, gpu: Gpu, nodes: Vec<PathBuf>) -> Encoder {
    if gpu == Gpu::Auto {
        for e in nodes
            .into_iter()
            .map(Encoder::Vaapi)
            .chain([Encoder::Nvenc])
        {
            if works(ffmpeg, &e).await {
                tracing::info!("the transcoder uses {}", codec(&e));
                return e;
            }
        }
    }
    tracing::info!("the transcoder uses libx264");
    Encoder::X264
}

/// The `ffmpeg` arguments. The input is standard input as `file:/proc/self/fd/0`, from `start` seconds on. `burn` is
/// `N` of the picture subtitle stream `0:s:N` to burn in (REQ-MED-022): ffmpeg decodes it and lays it over the video
/// (`overlay`). Never the `subtitles` filter: it opens a file by its name (`vf_subtitles.c`, `avformat_open_input`).
/// `duration`: the probed duration of the item. [`burst`] gets what is left after `start`. `vod`: the first segment of
/// a VOD run and the segment count of the item.
#[allow(clippy::too_many_arguments)]
fn args(
    e: &Encoder,
    demuxer: &str,
    out: &Output,
    start: f64,
    burn: Option<u32>,
    duration: Option<f64>,
    dir: &Path,
    vod: Option<(u32, u32)>,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-v", "error", "-nostdin"].map(Into::into).into();
    let s = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
    if !out.copy_video && out.size.is_some() {
        a.extend(hw_args(e));
    }
    a.extend(
        planner::input_args(Some(demuxer), planner::MAX_PIXELS)
            .into_iter()
            .map(OsString::from),
    );
    // Read at the play speed after a burst, so the output does not grow faster than the receiver plays it.
    a.extend(s(&[
        "-readrate",
        "1",
        "-readrate_initial_burst",
        &burst(duration.map(|d| d - start)).to_string(),
    ]));
    if start > 0.0 {
        a.extend(s(&["-ss", &format!("{start:.3}")]));
    }
    // A burn-in needs an encode.
    let burn = burn.filter(|_| !out.copy_video && out.size.is_some());
    a.extend(s(&["-i", planner::INPUT]));
    // 0:V is video that is not cover art.
    if burn.is_none() {
        a.extend(s(&["-map", "0:V:0?", "-map", "0:a:0?"]));
    }
    a.extend(s(&[
        "-sn",
        "-dn",
        // No frame copies to fill gaps in the time stamps (a 1.5 kB file made 225 MB).
        "-fps_mode",
        "vfr",
    ]));
    if out.copy_video {
        a.extend(s(&["-c:v", "copy"]));
    } else if let Some((w, h)) = out.size {
        let mut vf = vec![format!("scale={w}:{h}")];
        vf.extend(out.fps.map(|f| format!("fps={f}")));
        vf.push(pixel_filter(e).into());
        let b = out.video_bitrate;
        match burn {
            Some(n) => {
                let graph = format!(
                    "[0:V:0][0:s:{n}]overlay=eof_action=pass,{}[v]",
                    vf.join(",")
                );
                a.extend(s(&[
                    "-filter_complex",
                    &graph,
                    "-map",
                    "[v]",
                    "-map",
                    "0:a:0?",
                ]));
            }
            None => a.extend(s(&["-vf", &vf.join(",")])),
        }
        a.extend(encoder_args(e, b, vod));
    }
    if out.copy_audio {
        a.extend(s(&["-c:a", "copy"]));
        // With an input `-ss`, a copied stream starts where the demuxer landed, at the key frame
        // before `start`. An encoded video starts at `start`. In the sync file (key frames at 52.135 and 114.698 s) a
        // restart at 120 s put audio from 114.6 s into its first segment, and the TV played the audio 5.4 s late
        // for the rest of the item (a restart at 60 s: 7.9 s, the TV 8.0 s). This drops the audio before `start`.
        // A copied video also starts at the key frame, so then the audio stays with it.
        if start > 0.0 && !out.copy_video {
            a.extend(s(&["-copypriorss:a", "0"]));
        }
    } else {
        a.extend(s(&[
            "-c:a",
            "aac",
            "-b:a",
            &AUDIO_BITRATE.to_string(),
            "-ac",
            "2",
        ]));
    }
    a.extend(hls_args(dir, vod));
    a
}

/// The video encoder, its bit rate `b` and its key frames. `vod` as for [`args`].
fn encoder_args(e: &Encoder, b: u64, vod: Option<(u32, u32)>) -> Vec<OsString> {
    let s = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
    let mut a = s(&["-c:v", codec(e)]);
    if *e == Encoder::Nvenc {
        // NVENC makes a forced key frame an IDR frame only with this option.
        a.extend(s(&["-forced-idr", "1"]));
    }
    if *e == Encoder::X264 {
        // libx264 makes threads for each CPU, and each thread takes address space. 8
        // threads: a 4K HEVC to 1080p transcode needs 3 GiB of the 6 GiB limit, not 4 GiB (on 16 CPUs).
        a.extend(s(&[
            "-preset",
            "veryfast",
            "-profile:v",
            "high",
            "-threads",
            "8",
        ]));
    }
    a.extend(s(&[
        "-b:v",
        &b.to_string(),
        "-maxrate",
        &b.to_string(),
        "-bufsize",
        &(2 * b).to_string(),
    ]));
    // A key frame at each segment start, so each segment plays alone and a seek is exact.
    match vod {
        None => a.extend(s(&[
            "-force_key_frames",
            &format!("expr:gte(t,n_forced*{SEGMENT})"),
        ])),
        // VOD: the forced key frames are the only key frames, and ffmpeg cuts at each of them
        // (`-hls_time 1` below), so segment `k + i` starts at forced key frame `i`. No key frame after the start
        // of the last segment of the playlist: the rest of the item stays in it.
        Some((k, n)) => {
            a.extend(s(&[
                "-force_key_frames",
                &format!("expr:gte(t,n_forced*{SEGMENT})*lt(n_forced,{})", n - k),
                "-g",
                "100000",
            ]));
            if *e == Encoder::X264 {
                a.extend(s(&["-sc_threshold", "0"]));
            }
        }
    }
    a
}

/// The HLS output in `dir`. `vod` as for [`args`].
fn hls_args(dir: &Path, vod: Option<(u32, u32)>) -> Vec<OsString> {
    let s = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
    let mut a = Vec::new();
    a.extend(s(&[
        "-f",
        "hls",
        "-hls_time",
        &if vod.is_some() { 1 } else { SEGMENT }.to_string(),
        "-hls_list_size",
        &LIST_SIZE.to_string(),
        // A segment or playlist is visible only when it is complete. Segments that leave the list are deleted.
        "-hls_flags",
        "delete_segments+temp_file+independent_segments",
    ]));
    // VOD: the segments of a run from segment `k` have the names and the times of the whole item, so that the
    // playlist of the daemon names them. ffmpeg writes its own playlist under a name that is not served.
    if let Some((k, _)) = vod {
        let offset = (k * SEGMENT).to_string();
        a.extend(s(&[
            "-start_number",
            &k.to_string(),
            "-output_ts_offset",
            &offset,
        ]));
    }
    a.push("-hls_segment_filename".into());
    // `file:` so that a `:` in the path is no protocol. Not on Windows: there ffmpeg reads a drive path as a file,
    // and with `file:` its `delete_segments` fails ("failed to delete old segment file:C:\…/s0.ts: Invalid
    // argument"), so the folder fills up.
    let file = |name: &str| {
        let mut f = OsString::from(if cfg!(windows) { "" } else { "file:" });
        f.push(dir.join(name));
        f
    };
    a.push(file(&format!("{SEGMENT_PREFIX}%d{SEGMENT_SUFFIX}")));
    a.push(file(if vod.is_some() { FF_PLAYLIST } else { PLAYLIST }));
    a
}

/// Frames per second of a slideshow.
const FPS: u32 = 30;

/// The most pictures and seconds in one slideshow. The device loads the next stream after it.
const MAX_SHOW: usize = 1000;
const MAX_SHOW_SECONDS: u32 = 86_400;

/// The most pictures in one slideshow with `period` seconds for each. 0 for a period of 0.
pub fn show_limit(period: u32) -> usize {
    MAX_SHOW_SECONDS
        .checked_div(period)
        .map_or(0, |n| MAX_SHOW.min(n as usize))
}

/// The slideshow of [`start_show`] (REQ-CST-023).
#[derive(Debug, Clone)]
pub struct Show {
    /// The pictures, in the order of the queue. [`image::frame`] opens each one shortly before its time.
    pub pictures: Vec<PathBuf>,
    /// Seconds for each picture.
    pub period: u32,
    pub transition: ImageTransition,
}

impl Show {
    fn seconds(&self) -> u32 {
        self.pictures.len() as u32 * self.period
    }

    /// The transition takes the last second of a picture, so a picture of 1 s has none.
    fn transition(&self) -> ImageTransition {
        match self.period {
            0 | 1 => ImageTransition::None,
            _ => self.transition,
        }
    }

    /// The frames for each second that the encode run reads. Fade through black needs a black frame between two
    /// pictures.
    fn rate(&self) -> u32 {
        match self.transition() {
            ImageTransition::FadeBlack => 2,
            _ => 1,
        }
    }

    /// The frames from second `start` on: the place of each picture and its number of frames, at [`Show::rate`]. The
    /// last picture has 2 s more, because a filter gives a frame only after it has the next one. `-t` cuts the rest.
    fn schedule(&self, start: u32) -> Vec<(usize, u32)> {
        let n = self.pictures.len();
        (0..n)
            .zip(1u32..)
            .filter_map(|(i, end)| {
                let end = end * self.period;
                let from = start.max(end - self.period);
                let more = if i + 1 == n { 2 } else { 0 };
                (from < end).then(|| (i, (end - from + more) * self.rate()))
            })
            .collect()
    }
}

/// The filter graph of a slideshow from second `start` on: [`FPS`] and the transitions. `framerate` blends each
/// input frame into the next one over the time between them. Slide and wipe use a second copy of the stream that is 1 s
/// ahead: only in the last second of a picture the two differ. The filters run only there, and not in the last picture.
/// Never `blend` with an expression: it takes 5 to 15 CPU seconds for each second of a transition.
/// ponytail: before a picture that cannot be read, a slide moves the picture over itself.
fn show_graph(show: &Show, (w, h): (u32, u32), start: u32) -> String {
    let n = show.period;
    let on = format!(
        "gte(mod(t+{start}\\,{n})\\,{})*lt(t+{start}\\,{})",
        n.saturating_sub(1),
        show.seconds() - n
    );
    let ahead = format!("[0:v]fps={FPS},split[a][b];[b]trim=start=1,setpts=PTS-STARTPTS[c]");
    match show.transition() {
        ImageTransition::None => format!("[0:v]fps={FPS}"),
        ImageTransition::Fade | ImageTransition::FadeBlack => {
            format!("[0:v]framerate=fps={FPS}:interp_start=0:interp_end=255:scene=100")
        }
        ImageTransition::Slide => {
            format!("{ahead};[a][c]overlay=x=W*(1-mod(t\\,1)):eval=frame:enable={on}")
        }
        ImageTransition::Wipe => {
            // The mask has no end: `-t` ends the run.
            let m = "255*gte(X\\,W*(1-mod(T\\,1)))";
            format!(
                "{ahead};color=black:s={w}x2:r={FPS},format=yuv420p,geq=lum={m}:cb={m}:cr={m},\
                 scale={w}:{h}:flags=neighbor[m];[a][c][m]maskedmerge=enable={on}"
            )
        }
    }
}

/// The `ffmpeg` arguments of the encode run of a slideshow, from segment `k` of `segments` on. The input is raw frames
/// on standard input. `audio`: a silent AAC track.
fn show_args(
    e: &Encoder,
    show: &Show,
    size: (u32, u32),
    bitrate: u64,
    (k, segments): (u32, u32),
    dir: &Path,
    audio: bool,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-v", "error", "-nostdin"].map(Into::into).into();
    let s = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
    a.extend(hw_args(e));
    a.extend(
        planner::raw_input_args(size, show.rate())
            .into_iter()
            .map(OsString::from),
    );
    let start = k * SEGMENT;
    let rest = show.seconds() - start;
    // Raw video has no colour tags: without them a receiver guesses the matrix from the picture size.
    let mut graph = format!(
        "{},setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709,{}[v]",
        show_graph(show, size, start),
        pixel_filter(e)
    );
    if audio {
        graph.push_str(";anullsrc=r=48000:cl=stereo[s]");
    }
    a.extend(s(&[
        "-readrate",
        "1",
        "-readrate_initial_burst",
        &burst(Some(rest.into())).to_string(),
        "-i",
        planner::INPUT,
        "-filter_complex",
        &graph,
        "-map",
        "[v]",
        "-fps_mode",
        "vfr",
        "-t",
        &rest.to_string(),
    ]));
    if audio {
        let b = AUDIO_BITRATE.to_string();
        a.extend(s(&["-map", "[s]", "-c:a", "aac", "-b:a", &b]));
    }
    let vod = Some((k, segments));
    a.extend(encoder_args(e, bitrate, vod));
    a.extend(hls_args(dir, vod));
    a
}

/// `SJURYGG_SLIDESHOW_AUDIO=1`: each slideshow gets a silent AAC track, for a receiver that does not play a video
/// without sound.
fn show_audio() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SJURYGG_SLIDESHOW_AUDIO").is_some_and(|v| v == "1"))
}

/// The longest time that a run of the feeder waits for a first picture. The encode run has no frame then, and the first
/// segment must be ready before [`START_TIMEOUT`]. The run then starts black.
const FIRST_PICTURE: Duration = Duration::from_secs(10);

/// Makes the raw frames of a slideshow and writes them to the encode run. One picture file is open at a time, and at
/// most two frames and a black one are in memory.
struct Feeder {
    show: Show,
    size: (u32, u32),
    tools: Tools,
    /// The places in the show of the pictures that cannot be read: no second try and no second message.
    failed: std::sync::Mutex<std::collections::BTreeSet<usize>>,
    errors: tokio::sync::mpsc::UnboundedSender<(usize, String)>,
    /// [`FIRST_PICTURE`].
    first: Duration,
    /// The shortest limit for a next picture after that time, while there is still no picture to show.
    next: Duration,
}

impl Feeder {
    /// The frame of picture `i`, or `None` when sjurygg cannot read it in `limit`. A limit under [`Feeder::next`] is no
    /// full try: after it, the picture is not a failed one.
    async fn picture(&self, i: usize, limit: Duration) -> Option<Vec<u8>> {
        let failed = || {
            self.failed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if failed().contains(&i) {
            return None;
        }
        let frame = image::frame(&self.show.pictures[i], self.size, &self.tools);
        let frame = match tokio::time::timeout(limit, frame).await {
            Err(_) if limit < self.next => return None,
            Err(_) => Err(TranscodeError::Timeout.to_string()),
            Ok(r) => r,
        };
        match frame {
            Ok(f) => Some(f),
            Err(why) => {
                if failed().insert(i) {
                    let _ = self.errors.send((i, why));
                }
                None
            }
        }
    }

    /// Writes the frames from second `start` on. A picture that cannot be read gives the frame before it, or black when
    /// there is none. The end of ffmpeg ends the task with a write error.
    async fn run(
        self: Arc<Self>,
        start: u32,
        mut out: impl tokio::io::AsyncWrite + Unpin,
    ) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        let luma = self.size.0 as usize * self.size.1 as usize;
        let mut black = vec![16; luma];
        black.resize(luma * 3 / 2, 128);
        let dark = self.show.transition() == ImageTransition::FadeBlack;
        let mut frame: Option<Vec<u8>> = None;
        let end = tokio::time::Instant::now() + self.first;
        let left = || end.saturating_duration_since(tokio::time::Instant::now());
        for (i, count) in self.show.schedule(start) {
            let mut back = (0..=i).rev();
            while frame.is_none()
                && !left().is_zero()
                && let Some(j) = back.next()
            {
                frame = self.picture(j, left()).await;
            }
            let shown = frame.as_ref().unwrap_or(&black);
            for _ in 1..count {
                out.write_all(shown).await?;
            }
            let next = match i + 1 {
                j if j < self.show.pictures.len() => {
                    // With a frame to show, only the limit of the conversion applies.
                    let limit = match frame {
                        Some(_) => Duration::MAX,
                        None => left().max(self.next),
                    };
                    self.picture(j, limit).await
                }
                _ => None,
            };
            // No fade to black and back when the same picture stays.
            let last = if dark && next.is_some() {
                &black
            } else {
                shown
            };
            out.write_all(last).await?;
            frame = next.or(frame);
        }
        out.shutdown().await
    }
}

/// A running transcode. Dropping it kills `ffmpeg` and deletes the folder (REQ-MED-011).
pub struct Hls {
    // Field order is drop order: kill ffmpeg first, then delete its folder.
    // ponytail: the kill does not wait for the exit, so ffmpeg can write one more file after the delete and leave
    // the folder behind in $XDG_RUNTIME_DIR (a tmpfs that the system clears at logout). Wait for the exit in a task
    // if that shows up.
    child: Child,
    feeding: Feeding,
    dir: Folder,
    /// A VOD transcode: the shared state and what a restart needs.
    vod: Option<(Arc<Vod>, Respawn, tokio::sync::mpsc::Receiver<u32>)>,
    /// The ffmpeg in `child` runs.
    running: bool,
    /// [`Hls::ended`] gave the exit.
    ended: bool,
    /// `true` when ffmpeg wrote "Cannot allocate memory".
    enomem: tokio::task::JoinHandle<bool>,
    /// An ffmpeg without a new segment for this time hangs.
    pub(crate) stall: Duration,
    /// The newest segment that a check saw, and when it was new. A restart sets it back, so that the new run has the
    /// full time.
    progress: (Option<u32>, tokio::time::Instant),
    /// The last check of the folder. The session drops [`Hls::ended`] at each other event, once per
    /// second while an item plays, so the time to the next check cannot start in it.
    checked: tokio::time::Instant,
}

/// What a run of ffmpeg needs: the arguments of [`start`] or [`start_show`]. A VOD transcode starts it again at other
/// segments.
struct Respawn {
    input: Input,
    out: Output,
    duration: Option<f64>,
    enc: Encoder,
    ffmpeg: PathBuf,
    /// The start position of a live transcode.
    start: f64,
    /// The segments of the VOD playlist. `None`: a live transcode.
    segments: Option<u32>,
}

enum Input {
    /// A media file, with its demuxer and the picture subtitle stream to burn in.
    File(File, &'static str, Option<u32>),
    Show(Arc<Feeder>),
}

/// The task of [`Feeder::run`], empty for a file. The drop of the set ends it, and with it the conversion that runs.
type Feeding = tokio::task::JoinSet<()>;

impl Respawn {
    /// Starts ffmpeg in `dir`: a VOD run at segment `k`, or the live run at `start` when `k` is `None`. No await: see
    /// [`Hls::ended`].
    fn spawn(&self, dir: &Path, k: Option<u32>) -> Result<(Child, Feeding), TranscodeError> {
        let start = k.map_or(self.start, |k| f64::from(k * SEGMENT));
        let job = planner::Job::Transcode(dir);
        let mut cmd = match &self.input {
            Input::File(file, ..) => planner::command_on(&self.ffmpeg, job, file),
            Input::Show(_) => planner::command(&self.ffmpeg, job).map(|mut c| {
                c.stdin(Stdio::piped());
                c
            }),
        }
        .map_err(TranscodeError::from_spawn)?;
        let vod = k.zip(self.segments);
        let args = match &self.input {
            Input::File(_, demuxer, burn) => args(
                &self.enc,
                demuxer,
                &self.out,
                start,
                *burn,
                self.duration,
                dir,
                vod,
            ),
            Input::Show(f) => show_args(
                &self.enc,
                &f.show,
                f.size,
                self.out.video_bitrate,
                vod.unwrap_or((0, 1)),
                dir,
                show_audio(),
            ),
        };
        cmd.args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child =
            planner::spawn_confined(&mut cmd, job).map_err(TranscodeError::from_spawn)?;
        let mut feeding = Feeding::new();
        if let (Input::Show(f), Some(pipe)) = (&self.input, child.stdin.take()) {
            let (f, at) = (f.clone(), k.unwrap_or(0) * SEGMENT);
            feeding.spawn(async move {
                if let Err(e) = f.run(at, pipe).await {
                    tracing::debug!("the slideshow input ended: {e}");
                }
            });
        }
        Ok((child, feeding))
    }
}

/// The folder changes at each segment (4 s) or more often, also in a pause: `-readrate` does not stop.
const STALL: Duration = Duration::from_secs(90);
/// How often [`Hls::ended`] checks the folder.
const WATCH: Duration = Duration::from_secs(5);
/// The most bytes in a transcode folder (B5): `prlimit --fsize` limits only each file. The same number as that limit,
/// so a normal cast that fits in it has no file that comes near it. The folder never holds the whole film, only
/// `LIST_SIZE + 2` segments. An encoded video has at most 8 Mb/s: about 70 MB. A copied video has the bit rate and the
/// key frames of the source: a film at 40 Mb/s with a key frame each 10 s needs 850 MB, and a camera file at 150 Mb/s
/// with segments of 6 s needs 1.9 GB.
/// ponytail: a small tmpfs (10 % of the memory) can be full below this limit. A limit from its free space needs
/// `statvfs`, which std does not have. Not counted: a file that the tool deleted and still holds open, and what it
/// writes between two checks.
const MAX_FOLDER: u64 = 2 << 30;
/// Each file counts for this much more, so that the number of files has a limit too.
const FILE_COST: u64 = 1 << 20;

/// The newest segment in the transcode folder `dir`: it changes while ffmpeg works. No file time tells this: the clock
/// can step, and the PC can suspend.
/// `None` when the folder holds more than [`MAX_FOLDER`], or something that ffmpeg never makes and that hides data: a
/// folder in it. A read error counts as over the limit too: the tool can take the permissions of its folder, and an
/// unknown size is not a small one. Only a file that is gone is no error: ffmpeg deletes old segments.
fn scan(dir: &Path) -> Option<Option<u32>> {
    let (mut newest, mut sum) = (None, 0u64);
    for f in std::fs::read_dir(dir).ok()? {
        let f = f.ok()?;
        newest = newest.max(f.file_name().to_str().and_then(segment_index));
        // `DirEntry::metadata` does not follow a link.
        match f.metadata() {
            Ok(m) if m.is_dir() => return None,
            Ok(m) => sum = sum.saturating_add(m.len()).saturating_add(FILE_COST),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        if sum > MAX_FOLDER {
            return None;
        }
    }
    Some(newest)
}

/// The log line when [`scan`] gives `None`.
const OVER_LIMIT: &str =
    "the transcode folder is too large, has a folder in it or cannot be read: the item failed";
/// The text of an allocation that failed. ffmpeg can exit with 0 after it.
const ENOMEM: &[u8] = b"Cannot allocate memory";

/// Reads the standard error of ffmpeg to its end and tells whether it holds [`ENOMEM`]. It keeps only the last bytes
/// of each read, so the memory stays small.
async fn watch_stderr(mut err: tokio::process::ChildStderr) -> bool {
    use tokio::io::AsyncReadExt;
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let mut seen = false;
    while let Ok(n) = err.read(&mut buf).await {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
        seen |= tail.windows(ENOMEM.len()).any(|w| w == ENOMEM);
        let keep = tail.len().saturating_sub(ENOMEM.len());
        tail.drain(..keep);
    }
    seen
}

impl Hls {
    /// Waits until ffmpeg ends, and gives `true` for a success. It gives the exit once: later calls wait for ever. A
    /// VOD transcode gives each success, and a later call restarts ffmpeg when a request asks for it.
    /// Cancel safe.
    /// An ffmpeg without a new segment for [`STALL`] hangs: it is killed, and the item fails. So does the item with a
    /// folder over [`MAX_FOLDER`]. An exit 0 after "Cannot allocate memory" is a failure too.
    pub async fn ended(&mut self) -> bool {
        if self.ended {
            return std::future::pending().await;
        }
        let Self {
            child,
            feeding,
            dir,
            vod,
            running,
            enomem,
            stall,
            progress,
            checked,
            ..
        } = self;
        let stall = *stall;
        // VOD: a run that ends with success leaves the item open: a later request can restart ffmpeg at a segment that
        // is not there.
        let mut oom = false;
        let ok = loop {
            tokio::select! {
                st = child.wait(), if *running => {
                    // The standard error ends with the process.
                    oom = tokio::time::timeout(Duration::from_secs(2), &mut *enomem)
                        .await
                        .is_ok_and(|r| r.unwrap_or(false));
                    // The run can fill the folder and end before the next check.
                    let fits = scan(dir.path()).is_some();
                    if !fits {
                        tracing::warn!("{OVER_LIMIT}");
                    }
                    let ok = st.is_ok_and(|s| s.success()) && !oom && fits;
                    // VOD: the success goes to the caller once, and the item stays open. The next call waits for a
                    // restart (a later request can need a segment that is not there).
                    if let Some((v, ..)) = vod.as_ref().filter(|_| ok) {
                        *running = false;
                        v.done.store(true, std::sync::atomic::Ordering::SeqCst);
                        return true;
                    }
                    break ok;
                }
                Some(k) = async {
                    match vod.as_mut() {
                        Some((_, _, rx)) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Some((v, respawn, _)) = vod.as_ref() else { break false };
                    // No await in this branch: the session drops this future at each other event (cancel safe). The
                    // old ffmpeg gets SIGKILL now, and tokio reaps it when `child` is replaced (`kill_on_drop`).
                    let _ = child.start_kill();
                    *progress = (None, tokio::time::Instant::now());
                    // The new run is known before its folder is empty, so that a waiting request does not
                    // see the end of the old run and an empty folder (404).
                    v.first.store(k, std::sync::atomic::Ordering::SeqCst);
                    v.done.store(false, std::sync::atomic::Ordering::SeqCst);
                    // The files of the old run leave its list no more (also `.tmp` files): remove all, so that the
                    // folder does not grow at each seek. ponytail: a file that the old run writes after this stays
                    // until the end of the item.
                    for e in std::fs::read_dir(dir.path()).into_iter().flatten().flatten() {
                        let _ = std::fs::remove_file(e.path());
                    }
                    tracing::info!("ffmpeg restarts at segment {k}");
                    match respawn.spawn(dir.path(), Some(k)) {
                        Ok((mut c, f)) => {
                            *feeding = f;
                            *enomem = match c.stderr.take() {
                                Some(e) => tokio::spawn(watch_stderr(e)),
                                None => tokio::spawn(async { false }),
                            };
                            *child = c;
                            *running = true;
                        }
                        Err(e) => {
                            tracing::warn!("ffmpeg did not restart: {e}");
                            break false;
                        }
                    }
                }
                () = tokio::time::sleep_until(*checked + WATCH.min(stall)), if *running => {
                    *checked = tokio::time::Instant::now();
                    let Some(now) = scan(dir.path()) else {
                        tracing::warn!("{OVER_LIMIT}");
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        break false;
                    };
                    if now != progress.0 {
                        *progress = (now, *checked);
                    } else if progress.1.elapsed() > stall {
                        tracing::warn!("ffmpeg wrote nothing for {} s: stopped", stall.as_secs());
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        break false;
                    }
                }
            }
        };
        if oom {
            tracing::warn!("ffmpeg ran out of memory and stopped: the item failed");
        }
        self.ended = true;
        ok
    }

    /// The shared state of a VOD transcode, for the HTTP server.
    pub fn vod(&self) -> Option<Arc<Vod>> {
        self.vod.as_ref().map(|(v, ..)| v.clone())
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }
}

/// The name of each transcode folder starts with this.
const FOLDER_PREFIX: &str = "sjurygg-";

/// The text when [`runtime_dir`] has no folder.
#[cfg(unix)]
pub const NO_RUNTIME_DIR: &str = "XDG_RUNTIME_DIR is not set";
#[cfg(windows)]
pub const NO_RUNTIME_DIR: &str = "LOCALAPPDATA is not set";

/// `$XDG_RUNTIME_DIR`, when it is an absolute path. Windows: `%LOCALAPPDATA%\sjurygg\run`. On Windows the
/// user of the folder makes it first.
pub fn runtime_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("sjurygg").join("run"))
        .filter(|p| p.is_absolute());
    #[cfg(unix)]
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    // TXFLAKY: each start of the user's sjuryggd runs `remove_stale` on `$XDG_RUNTIME_DIR`. That deleted the folders
    // of transcodes that the tests ran at that time. The tests use a folder that `remove_stale` does not touch.
    #[cfg(all(unix, test))]
    let dir = dir
        .map(|d| d.join("it-sjuryggd"))
        .filter(|d| std::fs::create_dir_all(d).is_ok());
    #[cfg(unix)]
    dir
}

/// Deletes the transcode folders that an earlier daemon left in `runtime`. Only folders that this user
/// owns, never a symbolic link. Returns the number of deleted folders.
pub fn remove_stale(runtime: &Path) -> usize {
    #[cfg(unix)]
    let Ok(me) = std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m))
    else {
        return 0;
    };
    // Windows: `%LOCALAPPDATA%` is the user's own folder, so each folder there is the user's.
    #[cfg(unix)]
    let owned = |m: std::fs::Metadata| std::os::unix::fs::MetadataExt::uid(&m) == me;
    #[cfg(windows)]
    let owned = |_: std::fs::Metadata| true;
    let mut n = 0;
    for e in std::fs::read_dir(runtime).into_iter().flatten().flatten() {
        // `DirEntry::file_type` and `DirEntry::metadata` do not follow a symbolic link.
        let stale = e
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(FOLDER_PREFIX))
            && e.file_type().is_ok_and(|t| t.is_dir())
            && e.metadata().is_ok_and(owned);
        if !stale {
            continue;
        }
        #[cfg(unix)]
        let removed = remove_folder(&e.path());
        #[cfg(windows)]
        let removed = std::fs::remove_dir_all(e.path());
        match removed {
            Ok(()) => n += 1,
            Err(e) => tracing::warn!("a stale transcode folder was not deleted: {e}"),
        }
    }
    n
}

/// Starts `ffmpeg` on the open `file` and returns when the first segment is ready. `duration` is the probed duration
/// of the item, for [`burst`]. The folder is new, mode 0700, under `$XDG_RUNTIME_DIR`.
pub async fn start(
    file: &File,
    container: Container,
    out: &Output,
    start: f64,
    burn: Option<u32>,
    duration: Option<f64>,
    tools: &Tools,
) -> Result<Hls, TranscodeError> {
    let demuxer = planner::demuxer(container).ok_or(TranscodeError::Unsupported)?;
    let dir = folder()?;
    let enc = match out.size {
        // No video to encode.
        None => Encoder::X264,
        // The AMD VAAPI encoder refuses a side below 128 ("constraints: width 128-4096 height 128-4096").
        Some((w, h)) if w.min(h) < VAAPI_MIN => Encoder::X264,
        Some(_) => tools.encoder().await,
    };
    // With a probed duration the daemon serves its own VOD playlist, and ffmpeg runs from the segment of
    // `start`. A copied video keeps the key frames of the source, so its cuts are not known before: live, as before.
    // Audio alone has no key frames to cut at, and a duration over `MAX_SEGMENTS` is live too.
    // `vod`: the segment count, the first segment and the playlist of the daemon, which the server serves from memory.
    let vod = match duration.filter(|d| {
        d.is_finite()
            && *d > 0.0
            && !out.copy_video
            && out.size.is_some()
            && segment_count(*d) <= MAX_SEGMENTS
    }) {
        Some(d) => {
            let n = segment_count(d);
            Some((
                n,
                ((start.max(0.0) / f64::from(SEGMENT)) as u32).min(n - 1),
                vod_playlist(d),
            ))
        }
        None => None,
    };
    let respawn = Respawn {
        input: Input::File(crate::platform::tool_input(file)?, demuxer, burn),
        out: *out,
        duration,
        enc,
        ffmpeg: tools.ffmpeg.clone(),
        start,
        segments: vod.as_ref().map(|(n, ..)| *n),
    };
    launch(dir, respawn, vod).await
}

/// The folder of a transcode. Dropping it deletes it, also when ffmpeg took the permissions of folders in it (B5).
struct Folder(tempfile::TempDir);

impl Folder {
    fn path(&self) -> &Path {
        self.0.path()
    }
}

#[cfg(unix)]
impl Drop for Folder {
    fn drop(&mut self) {
        // An ffmpeg that is not dead yet can change the folder during the first delete.
        if remove_folder(self.path()).is_err()
            && let Err(e) = std::fs::remove_dir_all(self.path())
            && self.path().symlink_metadata().is_ok()
        {
            tracing::warn!("the transcode folder was not deleted: {e}");
        }
    }
}

/// Opens the folder `path`, never through a link as its last part, and gives the user all permissions on it. `O_PATH`
/// needs no permission on the folder itself.
#[cfg(unix)]
fn unlock(path: &Path) -> std::io::Result<(File, PathBuf)> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let at = crate::platform::fd_path(&f).unwrap_or_default();
    std::fs::set_permissions(&at, PermissionsExt::from_mode(0o700))?;
    Ok((f, at))
}

/// Deletes the folder `top`, which a compromised ffmpeg could write (B5): folders in it can have no permissions and any
/// depth. `remove_dir_all` fails for both. So this moves each deeper folder up into `top`, and needs no recursion. Each
/// path goes through an open folder (`/proc/self/fd/<n>`), so a folder that becomes a link leads nowhere.
#[cfg(unix)]
fn remove_folder(top: &Path) -> std::io::Result<()> {
    let (_top, at) = unlock(top)?;
    let mut n = 0u64;
    loop {
        let mut empty = true;
        for e in std::fs::read_dir(&at)? {
            empty = false;
            let e = e?.path();
            if std::fs::remove_file(&e).is_ok() {
                continue;
            }
            let (_sub, sub) = unlock(&e)?;
            for c in std::fs::read_dir(&sub)? {
                let c = c?.path();
                if std::fs::remove_file(&c).is_ok() {
                    continue;
                }
                // The move of a folder needs the write permission on it.
                unlock(&c)?;
                while at.join(n.to_string()).symlink_metadata().is_ok() {
                    n += 1;
                }
                std::fs::rename(&c, at.join(n.to_string()))?;
            }
            std::fs::remove_dir(&e)?;
        }
        if empty {
            return std::fs::remove_dir(top);
        }
    }
}

/// The new folder of a transcode, mode 0700, under `$XDG_RUNTIME_DIR`.
fn folder() -> Result<Folder, TranscodeError> {
    let runtime = runtime_dir().ok_or(TranscodeError::NoRuntimeDir)?;
    #[cfg(windows)]
    std::fs::create_dir_all(&runtime)?;
    let mut b = tempfile::Builder::new();
    b.prefix(FOLDER_PREFIX);
    // tempfile makes 0755 without this. Windows: the folder of %LOCALAPPDATA% inherits the
    // user-only access list.
    #[cfg(unix)]
    b.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    Ok(Folder(b.tempdir_in(runtime)?))
}

/// Starts the slideshow from `start` seconds on, and returns when the first segment is ready (REQ-CST-023): a VOD
/// transcode of the whole show, with the encoder of a video. The video has the largest H.264 mode of the device and the
/// limits of the user. The receiver gives the places in the show of the pictures that cannot be read, with the reason.
/// An empty show and one over [`show_limit`] are an error.
/// ponytail: at most 1080p with `libx264`: 4K takes about 4 CPUs for the whole show.
pub async fn start_show(
    show: Show,
    start: f64,
    caps: &Capabilities,
    limit: &DeviceLimit,
    tools: &Tools,
) -> Result<(Hls, tokio::sync::mpsc::UnboundedReceiver<(usize, String)>), TranscodeError> {
    if !(1..=show_limit(show.period)).contains(&show.pictures.len()) {
        return Err(TranscodeError::Unsupported);
    }
    let mut enc = tools.encoder().await;
    let (width, height) = match enc {
        Encoder::X264 => (1920, 1080),
        _ => (3840, 2160),
    };
    // The plan of a video of this size that the device does not play.
    let screen = Probe {
        container: Container::Other,
        video: Some(VideoStream {
            codec: VideoCodec::Other,
            profile: None,
            level: None,
            bit_depth: 8,
            width,
            height,
            fps: FPS,
            duration: None,
        }),
        audio: None,
        subtitles: Vec::new(),
        bitrate: None,
        duration: None,
    };
    let out = plan::output(&screen, caps, limit, &[Reason::Video]);
    let size = out.size.ok_or(TranscodeError::Unsupported)?;
    if size.0.min(size.1) < VAAPI_MIN {
        enc = Encoder::X264;
    }
    let duration = f64::from(show.seconds());
    let segments = segment_count(duration);
    let first = ((start.max(0.0) / f64::from(SEGMENT)) as u32).min(segments - 1);
    let (errors, failed) = tokio::sync::mpsc::unbounded_channel();
    // The black frames of one picture give about this time. Under FIRST_PICTURE, so that the first try is a full one.
    let next = Duration::from_secs(show.period.clamp(2, 8).into());
    let respawn = Respawn {
        input: Input::Show(Arc::new(Feeder {
            show,
            size,
            tools: tools.clone(),
            failed: Default::default(),
            errors,
            first: FIRST_PICTURE,
            next,
        })),
        out,
        duration: Some(duration),
        enc,
        ffmpeg: tools.ffmpeg.clone(),
        start,
        segments: Some(segments),
    };
    let vod = Some((segments, first, vod_playlist(duration)));
    Ok((launch(folder()?, respawn, vod).await?, failed))
}

/// Starts ffmpeg in `dir` and returns when the first segment is ready. `vod`: the segment count, the first segment and
/// the playlist of the daemon.
async fn launch(
    dir: Folder,
    respawn: Respawn,
    vod: Option<(u32, u32, String)>,
) -> Result<Hls, TranscodeError> {
    let (mut child, feeding) = respawn.spawn(dir.path(), vod.as_ref().map(|(_, k, _)| *k))?;
    let playlist = dir
        .path()
        .join(if vod.is_some() { FF_PLAYLIST } else { PLAYLIST });
    // A playlist without `#EXT-X-ENDLIST` is a live stream for the Cast receiver (Shaka). Its seek window then
    // moves at the wall-clock speed from the first read, and a receiver that buffers falls behind the window and
    // jumps forward. A short item is complete about 2 s after the start, so the receiver gets it as VOD from the
    // first read. After `ENDLIST_WAIT` the item starts as live, as before.
    let whole = vod.is_none() && respawn.duration.is_some_and(|d| short(d - respawn.start));
    let begin = tokio::time::Instant::now();
    let ready = async {
        loop {
            if is_file(&playlist)
                && (!whole
                    || begin.elapsed() >= ENDLIST_WAIT
                    || read_playlist(&playlist).is_ok_and(|p| p.contains("#EXT-X-ENDLIST")))
            {
                return Ok(());
            }
            if scan(dir.path()).is_none() {
                return Err(TranscodeError::Failed);
            }
            if let Some(st) = child.try_wait()? {
                // A short file can end before the first check.
                return if st.success() && is_file(&playlist) {
                    Ok(())
                } else {
                    Err(TranscodeError::Failed)
                };
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(START_TIMEOUT, ready)
        .await
        .map_err(|_| TranscodeError::Timeout)??;
    let enomem = match child.stderr.take() {
        Some(e) => tokio::spawn(watch_stderr(e)),
        None => tokio::spawn(async { false }),
    };
    let vod = match vod {
        Some((segments, k, playlist)) => {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let v = Vod {
                dir: dir.path().to_owned(),
                segments,
                playlist,
                first: k.into(),
                done: false.into(),
                restart: tx,
                waiting: Arc::new(tokio::sync::Semaphore::new(MAX_WAITING)),
                restarts: Default::default(),
            };
            Some((Arc::new(v), respawn, rx))
        }
        None => None,
    };
    Ok(Hls {
        child,
        feeding,
        dir,
        vod,
        running: true,
        ended: false,
        enomem,
        stall: STALL,
        progress: (None, tokio::time::Instant::now()),
        checked: tokio::time::Instant::now(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    /// REQ-MED-012: a pick made while `ffmpeg` is missing is not kept. Once `ffmpeg` is there, the pick is kept.
    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[tokio::test]
    async fn ut_med_012_no_pick_kept_without_ffmpeg() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut t = Tools::new(Gpu::Auto);
        t.ffmpeg = dir.path().join("ffmpeg");
        assert_eq!(t.encoder().await, Encoder::X264);
        assert!(t.encoder.lock().await.is_none(), "kept without ffmpeg");
        // The user installs ffmpeg. This one fails each test (the sandbox does not show the temporary folder), so
        // the pick is libx264, but now it is kept.
        std::os::unix::fs::symlink("/bin/false", &t.ffmpeg).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(t.encoder().await, Encoder::X264);
        assert!(t.encoder.lock().await.is_some(), "not kept with ffmpeg");
    }

    /// REQ-MED-012: the user replaces ffmpeg (Fedora `dnf swap ffmpeg-free ffmpeg`). The next transcode tests the
    /// encoders of the new program, with no daemon restart.
    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[tokio::test]
    async fn ut_med_012_new_pick_after_ffmpeg_changes() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut t = Tools::new(Gpu::Auto);
        t.ffmpeg = dir.path().join("ffmpeg");
        // Two copies, not /bin/false and /bin/true: a multicall coreutils makes those one file. Each copy fails each
        // encoder test.
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        std::fs::copy("/bin/false", &old).unwrap_or_else(|e| panic!("{e}"));
        std::fs::copy("/bin/false", &new).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&old, &t.ffmpeg).unwrap_or_else(|e| panic!("{e}"));
        t.encoder().await;
        let first = stamp(&t.ffmpeg);
        assert_eq!(
            t.encoder.lock().await.as_ref().map(|k| &k.0),
            first.as_ref()
        );
        std::fs::remove_file(&t.ffmpeg).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&new, &t.ffmpeg).unwrap_or_else(|e| panic!("{e}"));
        let second = stamp(&t.ffmpeg);
        assert_ne!(first, second, "control: the stamp sees the new program");
        t.encoder().await;
        assert_eq!(
            t.encoder.lock().await.as_ref().map(|k| &k.0),
            second.as_ref(),
            "old pick kept"
        );
    }

    use super::*;
    use sjurygg_core::plan::Output;

    const OUT: Output = Output {
        copy_video: false,
        copy_audio: false,
        size: Some((1920, 1080)),
        fps: Some(30),
        video_bitrate: 8_000_000,
    };

    /// The arguments as one string. Windows: the input options of Windows are checked, then changed to the Unix
    /// form, so that each test has one expected string.
    fn joined(a: &[OsString]) -> String {
        let s = a
            .iter()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        #[cfg(windows)]
        let s = {
            for part in ["-protocol_whitelist fd ", " -fd 0 ", " -i fd: "] {
                assert!(s.contains(part), "{part} in {s}");
            }
            s.replace("-protocol_whitelist fd ", "-protocol_whitelist file ")
                .replace(" -fd 0 ", " ")
                .replace(" -i fd: ", " -i file:/proc/self/fd/0 ")
                // The test folder is a Unix path; `join` adds `\`. The `\,` of a filter expression stays.
                .replace("\\,", "\0")
                .replace('\\', "/")
                .replace('\0', "\\,")
                // No `file:` on the output paths of Windows.
                .replace(" /run/", " file:/run/")
        };
        s
    }

    /// B5 (#35): ffmpeg can put a FIFO, a link or a large file at the playlist. Each is an error at once: no wait,
    /// no read of the link target, no read without limit.
    #[cfg(unix)]
    #[test]
    fn read_playlist_refuses_fifo_link_and_large_file() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join(PLAYLIST);
        std::fs::write(&p, "#EXTM3U\n")?;
        assert_eq!(
            read_playlist(&p)?,
            "#EXTM3U\n",
            "control: a regular file reads"
        );
        std::fs::remove_file(&p)?;
        let made = std::process::Command::new("mkfifo").arg(&p).status()?;
        assert!(made.success());
        let t = std::time::Instant::now();
        assert!(read_playlist(&p).is_err(), "FIFO");
        assert!(t.elapsed() < Duration::from_secs(1), "the FIFO blocked");
        std::fs::remove_file(&p)?;
        let target = dir.path().join("t");
        std::fs::write(&target, "#EXTM3U\n")?;
        std::os::unix::fs::symlink(&target, &p)?;
        assert!(read_playlist(&p).is_err(), "link");
        std::fs::remove_file(&p)?;
        std::fs::write(&p, vec![b'#'; MAX_PLAYLIST as usize + 1])?;
        assert!(read_playlist(&p).is_err(), "large file");
        Ok(())
    }

    /// B5 (#39): the live playlist for the receiver has only the tags of ffmpeg with plain values and segment names.
    #[test]
    fn live_playlist_keeps_only_ffmpeg_lines() {
        let ff = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
                  #EXT-X-INDEPENDENT-SEGMENTS\n#EXTINF:4.000000,\ns7.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:3.5,\ns8.ts\n\
                  #EXT-X-ENDLIST\n";
        assert_eq!(live_playlist(ff), ff);
        let bad = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://evil/k\"\n#EXT-X-MAP:URI=\"x.mp4\"\n\
                   #EXTINF:4,http://evil/t\n#EXTINF:4,\nhttp://evil/s0.ts\n/s0.ts\ns01.ts\n#comment\n\
                   #EXT-X-ENDLISTX\n#EXT-X-VERSION:3\"\ns0.ts\n";
        assert_eq!(live_playlist(bad), "#EXTM3U\n#EXTINF:4,\ns0.ts\n");
    }

    /// The VOD playlist names each segment of the item, the last one with the rest of the duration.
    #[test]
    fn vod_playlist_has_all_segments() {
        let count = |p: &str| p.matches("#EXTINF:").count();
        let p = vod_playlist(20.023);
        assert_eq!(count(&p), 5, "{p}");
        assert!(
            p.contains("#EXTINF:4.023000,\ns4.ts\n#EXT-X-ENDLIST\n"),
            "{p}"
        );
        assert!(
            p.contains("#EXT-X-PLAYLIST-TYPE:VOD\n") && p.contains("#EXT-X-TARGETDURATION:5\n")
        );
        assert_eq!(count(&vod_playlist(4.0)), 1);
        assert_eq!(count(&vod_playlist(0.5)), 1);
        // A rest of less than 1 s stays in the last segment.
        assert_eq!(count(&vod_playlist(4.6)), 1);
        assert_eq!(count(&vod_playlist(5.0)), 2);
        // At most 24 h of segments, and no overflow for a crafted duration.
        assert_eq!(segment_count(86_400.0), MAX_SEGMENTS);
        assert_eq!(segment_count(1e300), MAX_SEGMENTS + 1);
        let p = vod_playlist(7200.0);
        assert_eq!(count(&p), 1800);
        assert!(
            p.contains("#EXTINF:4.000000,\ns1799.ts\n#EXT-X-ENDLIST"),
            "{p}"
        );
        assert!(p.contains("#EXT-X-TARGETDURATION:4\n"));
        assert_eq!(segment_index("s1799.ts"), Some(1799));
        assert_eq!(segment_index("index.m3u8"), None);
        // One name for each segment.
        for bad in ["s01.ts", "s+1.ts", "s.ts", "s1234567.ts", "s-1.ts"] {
            assert_eq!((segment_index(bad), hls_mime(bad)), (None, None), "{bad}");
        }
        assert_eq!(segment_index("s0.ts"), Some(0));
        assert_eq!(
            hls_mime(FF_PLAYLIST),
            None,
            "the playlist of ffmpeg is served"
        );
    }

    fn show(n: usize, period: u32, transition: ImageTransition) -> Show {
        Show {
            pictures: vec![PathBuf::from("/p"); n],
            period,
            transition,
        }
    }

    /// REQ-CST-023: the frames that the daemon writes, from the start and from a restart in the middle of a picture.
    #[test]
    fn ut_cst_023_schedule() {
        use ImageTransition::{Fade, FadeBlack};
        assert_eq!(show(3, 8, Fade).schedule(0), [(0, 8), (1, 8), (2, 10)]);
        assert_eq!(show(3, 8, Fade).schedule(8), [(1, 8), (2, 10)]);
        assert_eq!(show(3, 8, Fade).schedule(12), [(1, 4), (2, 10)]);
        assert_eq!(show(3, 5, Fade).schedule(4), [(0, 1), (1, 5), (2, 7)]);
        // Two frames for each second, but no black frame in a picture of 1 s.
        assert_eq!(show(2, 8, FadeBlack).schedule(12), [(1, 12)]);
        assert_eq!(show(2, 1, FadeBlack).schedule(0), [(0, 1), (1, 3)]);
        assert_eq!(show(1000, 1, Fade).schedule(0).len(), 1000);
    }

    /// REQ-CST-023: no stream for an empty show, or for one outside the limits.
    #[tokio::test]
    async fn ut_cst_023_show_limits() {
        for (n, period) in [(0, 8), (3, 0), (1001, 1), (25, 3600), (2, u32::MAX)] {
            let show = Show {
                pictures: vec![PathBuf::new(); n],
                period,
                transition: ImageTransition::Fade,
            };
            let caps = plan::DeviceModel::ChromecastGen3.capabilities();
            let tools = Tools::new(Gpu::CpuOnly);
            let r = start_show(show, 0.0, &caps, &DeviceLimit::default(), &tools).await;
            assert!(
                matches!(r, Err(TranscodeError::Unsupported)),
                "{n} × {period}"
            );
        }
        for (period, most) in [(0, 0), (1, 1000), (86, 1000), (87, 993), (3600, 24)] {
            assert_eq!(show_limit(period), most, "{period}");
        }
    }

    /// REQ-SET-004: the arguments of the encode run for each transition. B5: it reads only raw video.
    #[test]
    fn ut_set_004_show_arguments() {
        use ImageTransition::{Fade, FadeBlack, None, Slide, Wipe};
        let dir = Path::new("/run/user/1/sjurygg-x");
        let of = |s: Show, k: u32, audio: bool| {
            let n = segment_count(s.seconds().into());
            joined(&show_args(
                &Encoder::X264,
                &s,
                (1920, 1080),
                8_000_000,
                (k, n),
                dir,
                audio,
            ))
        };
        for (t, rate, graph) in [
            (None, 1, "[0:v]fps=30,setparams="),
            (Fade, 1, "[0:v]framerate=fps=30:"),
            (FadeBlack, 2, "[0:v]framerate=fps=30:"),
            (
                Slide,
                1,
                ":eval=frame:enable=gte(mod(t+8\\,8)\\,7)*lt(t+8\\,16),",
            ),
            (
                Wipe,
                1,
                "maskedmerge=enable=gte(mod(t+8\\,8)\\,7)*lt(t+8\\,16),",
            ),
        ] {
            let a = of(show(3, 8, t), 2, false);
            let input = format!(
                "-protocol_whitelist file -format_whitelist rawvideo -codec_whitelist rawvideo -f rawvideo \
                 -pixel_format yuv420p -video_size 1920x1080 -framerate {rate} -readrate 1 \
                 -readrate_initial_burst 17 -i file:/proc/self/fd/0 "
            );
            assert!(a.contains(&input), "{t:?}: {a}");
            assert!(a.contains(graph), "{t:?}: {a}");
            for part in [
                ",setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709,format=yuv420p[v] ",
                " -t 16 ",
                "*lt(n_forced,4) -g 100000 ",
                " -start_number 2 -output_ts_offset 8 ",
            ] {
                assert!(a.contains(part), "{t:?}: {part} in {a}");
            }
            assert!(a.ends_with("/ff.m3u8") && !a.contains("aac"), "{a}");
        }
        // A picture of 1 s has no transition.
        for t in [Fade, FadeBlack, Slide, Wipe] {
            let a = of(show(8, 1, t), 0, false);
            assert!(
                a.contains("-framerate 1 ") && a.contains("[0:v]fps=30,set"),
                "{a}"
            );
        }
        let a = of(show(3, 8, Fade), 0, true);
        assert!(
            a.contains(";anullsrc=") && a.contains("-map [s] -c:a aac "),
            "{a}"
        );
    }

    /// A restart run has the names and the times of the whole item; ffmpeg writes its own playlist.
    #[test]
    fn vod_restart_arguments() {
        let dir = Path::new("/run/user/1/sjurygg-x");
        let vod = |e: &Encoder| {
            joined(&args(
                e,
                "matroska",
                &OUT,
                8.0,
                None,
                Some(20.0),
                dir,
                Some((2, 5)),
            ))
        };
        let a = vod(&Encoder::X264);
        assert!(a.contains("-ss 8.000 -i "), "{a}");
        assert!(
            a.contains("-start_number 2 -output_ts_offset 8 -hls_segment_filename"),
            "{a}"
        );
        assert!(a.ends_with("/ff.m3u8"), "{a}");
        // Only the forced key frames, none after the start of segment 4, and a cut at each.
        assert!(
            a.contains(
                "-force_key_frames expr:gte(t,n_forced*4)*lt(n_forced,3) -g 100000 -sc_threshold 0"
            ),
            "{a}"
        );
        assert!(a.contains("-hls_time 1 "), "{a}");
        let nv = vod(&Encoder::Nvenc);
        assert!(
            nv.contains("-forced-idr 1") && !nv.contains("-sc_threshold"),
            "{nv}"
        );
        let a = joined(&args(
            &Encoder::X264,
            "matroska",
            &OUT,
            0.0,
            None,
            None,
            dir,
            None,
        ));
        assert!(
            !a.contains("-start_number") && a.ends_with("/index.m3u8"),
            "{a}"
        );
        assert!(
            a.contains("-hls_time 4 ") && !a.contains("-g 100000"),
            "{a}"
        );
    }

    pub(crate) fn vod(dir: &Path, segments: u32) -> (Arc<Vod>, tokio::sync::mpsc::Receiver<u32>) {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let v = Vod {
            dir: dir.to_owned(),
            segments,
            playlist: vod_playlist(f64::from(segments * SEGMENT)),
            first: 0.into(),
            done: false.into(),
            restart: tx,
            waiting: Arc::new(tokio::sync::Semaphore::new(MAX_WAITING)),
            restarts: Default::default(),
        };
        (Arc::new(v), rx)
    }

    /// A near segment waits for the running ffmpeg; a far one asks for one restart; a segment past the end,
    /// or one that does not come after ffmpeg ended, is missing.
    #[tokio::test]
    async fn vod_wait_holds_or_restarts() {
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let (v, mut rx) = vod(dir.path(), 12);
        let seg = |k: u32| dir.path().join(format!("s{k}.ts"));
        assert_eq!(v.wait_for(12).await, Wait::Missing);
        std::fs::write(seg(0), b"x").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(v.wait_for(0).await, Wait::Ready);
        // Near: s1 comes 300 ms later, and no restart.
        let w = tokio::spawn({
            let v = v.clone();
            async move { v.wait_for(1).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(seg(1), b"x").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(w.await.ok(), Some(Wait::Ready));
        assert!(rx.try_recv().is_err(), "a restart for a near segment");
        // Far (more than 2 after the newest one, so with any NEAR up to 2): one restart at 8. The session starts
        // ffmpeg there, and s8 comes.
        let w = tokio::spawn({
            let v = v.clone();
            async move { v.wait_for(8).await }
        });
        let k = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .ok()
            .flatten();
        assert_eq!(k, Some(8));
        v.first.store(8, SeqCst);
        std::fs::write(seg(8), b"x").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(w.await.ok(), Some(Wait::Ready));
        // `delete_segments` removed s8, the first segment of the run. s10 comes after s9: no restart.
        std::fs::remove_file(seg(8)).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(seg(9), b"x").unwrap_or_else(|e| panic!("{e}"));
        let w = tokio::spawn({
            let v = v.clone();
            async move { v.wait_for(10).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(seg(10), b"x").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(w.await.ok(), Some(Wait::Ready));
        assert!(rx.try_recv().is_err(), "a restart for the next segment");
        // A seek back to s8, which is gone: a restart there.
        let w = tokio::spawn({
            let v = v.clone();
            async move { v.wait_for(8).await }
        });
        let k = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .ok()
            .flatten();
        assert_eq!(k, Some(8));
        w.abort();
        // ffmpeg ended with success: s11 does not come.
        v.done.store(true, SeqCst);
        assert_eq!(v.wait_for(11).await, Wait::Missing);
        // No session takes the restart.
        drop(rx);
        v.done.store(false, SeqCst);
        assert_eq!(v.wait_for(3).await, Wait::Missing);
    }

    /// B5: ffmpeg can put a link or a folder at the name of a segment. A request then gets the same answer for each
    /// link target, there or not: the segment is not ready, and ffmpeg restarts there.
    #[cfg(unix)]
    #[tokio::test]
    async fn b5_segment_link_tells_nothing_about_its_target() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = tempfile::NamedTempFile::new()?;
        let (v, mut rx) = vod(dir.path(), 12);
        std::os::unix::fs::symlink(target.path(), dir.path().join("s1.ts"))?;
        std::os::unix::fs::symlink(dir.path().join("none"), dir.path().join("s2.ts"))?;
        std::fs::create_dir(dir.path().join("s3.ts"))?;
        for k in 1..=3 {
            let w = tokio::spawn({
                let v = v.clone();
                async move { v.wait_for(k).await }
            });
            let asked = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
            assert_eq!(asked.ok().flatten(), Some(k), "s{k}: no restart");
            assert!(!w.is_finished(), "s{k} is ready");
            w.abort();
        }
        Ok(())
    }

    /// A slow encoder at the start: s2 while ffmpeg writes s0 waits (no restart). After 3 segments of the run, newest + 2
    /// restarts.
    #[tokio::test]
    async fn vod_start_of_a_run_waits() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let (v, mut rx) = vod(dir.path(), 12);
        let seg = |k: u32| dir.path().join(format!("s{k}.ts"));
        let w = tokio::spawn({
            let v = v.clone();
            async move { v.wait_for(2).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        for k in 0..3 {
            std::fs::write(seg(k), b"x").unwrap_or_else(|e| panic!("{e}"));
        }
        assert_eq!(w.await.ok(), Some(Wait::Ready));
        assert!(rx.try_recv().is_err(), "a restart at the start of the run");
        let w = tokio::spawn({
            let v = v.clone();
            async move { v.wait_for(4).await }
        });
        let k = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .ok()
            .flatten();
        assert_eq!(k, Some(4));
        w.abort();
    }

    /// After a run ended with success, a segment past its newest one is missing at
    /// once (404) and starts no restart. A removed segment before it still restarts.
    #[tokio::test]
    async fn vod_ended_run_does_not_grow() {
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let (v, mut rx) = vod(dir.path(), 12);
        for k in 0..5 {
            std::fs::write(dir.path().join(format!("s{k}.ts")), b"x")
                .unwrap_or_else(|e| panic!("{e}"));
        }
        v.done.store(true, SeqCst);
        for k in [5, 6, 9] {
            assert_eq!(v.wait_for(k).await, Wait::Missing, "s{k}");
        }
        assert!(rx.try_recv().is_err(), "a restart after the end of the run");
        std::fs::remove_file(dir.path().join("s1.ts")).unwrap_or_else(|e| panic!("{e}"));
        let w = tokio::spawn({
            let v = v.clone();
            async move { v.wait_for(1).await }
        });
        let k = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .ok()
            .flatten();
        assert_eq!(k, Some(1));
        w.abort();
    }

    /// B2: at most `MAX_WAITING` requests wait, at most `MAX_RESTARTS` restarts in the window, and a request waits at
    /// most `HOLD`.
    #[tokio::test(start_paused = true)]
    async fn vod_wait_is_bounded() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let (v, _rx) = vod(dir.path(), 10);
        let waiters: Vec<_> = (0..MAX_WAITING)
            .map(|_| {
                let v = v.clone();
                tokio::spawn(async move { v.wait_for(1).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            v.wait_for(1).await,
            Wait::Busy,
            "a waiter more than the limit"
        );
        for w in waiters {
            assert_eq!(w.await.ok(), Some(Wait::Busy), "no segment in HOLD");
        }
        // A restart on its way (a full channel) uses no restart of the limit.
        let (v, _rx) = vod(dir.path(), 10);
        assert!(v.restart.try_send(3).is_ok());
        assert_eq!(v.wait_for(9).await, Wait::Busy);
        assert!(v.restarts.lock().is_ok_and(|r| r.is_empty()));
        let (v, mut rx) = vod(dir.path(), 10);
        for _ in 0..MAX_RESTARTS {
            assert!(v.may_restart());
        }
        assert!(!v.may_restart(), "a restart more than the limit");
        // Over the limit, the request waits for a free restart, at most `HOLD`.
        assert_eq!(v.wait_for(9).await, Wait::Busy);
        // `HOLD` (20 s) is gone. The next request gets the restart when the window of 30 s frees one.
        let w = tokio::spawn({
            let v = v.clone();
            async move { v.wait_for(9).await }
        });
        assert_eq!(rx.recv().await, Some(9));
        w.abort();
    }

    /// A short item is read at full speed to its end, so the playlist gets `#EXT-X-ENDLIST` at once. A long
    /// item, and an item without a probed duration, keep the burst of 10 s.
    #[test]
    fn short_item_burst_covers_the_whole_item() {
        let dir = Path::new("/run/user/1/sjurygg-x");
        let burst_of = |start: f64, d: Option<f64>| {
            let a = joined(&args(
                &Encoder::X264,
                "matroska",
                &OUT,
                start,
                None,
                d,
                dir,
                None,
            ));
            a.split_once("-readrate_initial_burst ")
                .and_then(|(_, r)| r.split(' ').next())
                .map(str::to_owned)
        };
        for (d, want) in [
            (Some(20.0), "21"),
            (Some(19.2), "21"),
            (Some(40.0), "41"),
            (Some(40.1), "10"),
            (Some(7200.0), "10"),
            (None, "10"),
            (Some(0.0), "10"),
            (Some(f64::NAN), "10"),
            (Some(-5.0), "10"),
            (Some(f64::INFINITY), "10"),
        ] {
            assert_eq!(burst_of(0.0, d).as_deref(), Some(want), "{d:?}");
        }
        // A resumed item: the burst covers what is left after the start.
        assert_eq!(burst_of(3600.0, Some(3630.0)).as_deref(), Some("31"));
        assert_eq!(burst_of(30.0, Some(30.0)).as_deref(), Some("10"));
    }

    /// REQ-MED-012: the encoder test runs once per daemon. A new `gpu` setting gets a new test.
    #[test]
    fn ut_med_012_one_encoder_test_per_gpu_setting() {
        let t = Tools::new(Gpu::Auto);
        assert!(Arc::ptr_eq(&t.for_gpu(Gpu::Auto).encoder, &t.encoder));
        let cpu = t.for_gpu(Gpu::CpuOnly);
        assert!(!Arc::ptr_eq(&cpu.encoder, &t.encoder));
        assert_eq!(cpu.gpu, Gpu::CpuOnly);
    }

    /// Stale transcode folders go at the start. A symbolic link, a file and other names stay.
    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[test]
    fn ut_med_011_remove_stale_folders() -> std::io::Result<()> {
        let runtime = tempfile::tempdir()?;
        let r = runtime.path();
        let other = tempfile::tempdir()?;
        std::fs::write(other.path().join("keep"), "x")?;
        std::fs::create_dir_all(r.join("sjurygg-old/sub"))?;
        std::fs::write(r.join("sjurygg-old/s0.ts"), "x")?;
        std::os::unix::fs::symlink(other.path(), r.join("sjurygg-link"))?;
        std::fs::write(r.join("sjurygg-file"), "x")?;
        std::fs::create_dir(r.join("other"))?;
        assert_eq!(remove_stale(r), 1);
        assert!(!r.join("sjurygg-old").exists());
        for keep in ["sjurygg-link", "sjurygg-file", "other"] {
            assert!(r.join(keep).symlink_metadata().is_ok(), "{keep}");
        }
        assert!(other.path().join("keep").exists());
        Ok(())
    }

    /// A tree as a compromised ffmpeg can leave it in `top`: folders without permissions, deep folders, a folder with
    /// the first name that the removal uses, and a link to `outside`.
    #[cfg(unix)]
    fn hostile_tree(top: &Path, outside: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let locked = |p: &Path| std::fs::set_permissions(p, PermissionsExt::from_mode(0o000));
        std::fs::create_dir_all(top.join("0/a"))?;
        std::fs::write(top.join("0/a/f"), "x")?;
        std::fs::create_dir_all(top.join("sub/in"))?;
        std::fs::write(top.join("sub/in/f"), "x")?;
        std::os::unix::fs::symlink(outside, top.join("link"))?;
        std::os::unix::fs::symlink(outside, top.join("sub/link"))?;
        std::fs::create_dir_all(top.join("d/".repeat(1500)))?;
        for p in ["0/a", "sub/in", "sub"] {
            locked(&top.join(p))?;
        }
        locked(top)
    }

    /// B5: a transcode folder goes also when ffmpeg took the permissions of its folders. A link target stays as it is.
    #[cfg(unix)]
    #[test]
    fn b5_locked_folders_are_removed() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("keep"), "x")?;
        std::fs::set_permissions(outside.path(), PermissionsExt::from_mode(0o500))?;
        let runtime = tempfile::tempdir()?;
        let old = runtime.path().join("sjurygg-old");
        std::fs::create_dir(&old)?;
        hostile_tree(&old, outside.path())?;
        assert_eq!(remove_stale(runtime.path()), 1);
        assert!(old.symlink_metadata().is_err(), "the old folder is there");
        // The end of an item.
        let dir = folder().map_err(std::io::Error::other)?;
        let path = dir.path().to_owned();
        hostile_tree(&path, outside.path())?;
        drop(dir);
        assert!(path.symlink_metadata().is_err(), "the folder is there");
        let mode = std::fs::metadata(outside.path())?.permissions().mode();
        assert_eq!(mode & 0o777, 0o500, "the mode of the link target changed");
        assert!(outside.path().join("keep").exists());
        Ok(())
    }

    /// A transcode folder that is still there after its deletion gives a warning.
    #[cfg(all(unix, feature = "it"))]
    #[test]
    fn folder_that_stays_is_a_warning() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let logs = crate::sessions::it::logs();
        let parent = tempfile::tempdir()?;
        let mode = |m| std::fs::set_permissions(parent.path(), PermissionsExt::from_mode(m));
        let dir = Folder(tempfile::tempdir_in(parent.path())?);
        mode(0o500)?;
        drop(dir);
        mode(0o700)?;
        let l = logs.own();
        assert!(l.contains("the transcode folder was not deleted"), "{l}");
        Ok(())
    }

    /// `-copypriorss:a 0` (before `-f`) only for copied audio, an encoded video and a start.
    #[test]
    fn ut_med_011_copied_audio_drops_what_is_before_the_start() {
        let dir = Path::new("/run/user/1/sjurygg-x");
        let a = |copy_video: bool, start: f64| {
            let out = Output {
                copy_audio: true,
                copy_video,
                ..OUT
            };
            joined(&args(
                &Encoder::X264,
                "matroska",
                &out,
                start,
                None,
                None,
                dir,
                None,
            ))
        };
        let with = a(false, 120.0);
        let (opt, f) = (with.find("-copypriorss:a 0"), with.find(" -f hls"));
        assert!(opt.is_some() && opt < f, "{with}");
        assert!(!a(true, 120.0).contains("-copypriorss"), "copied video");
        assert!(!a(false, 0.0).contains("-copypriorss"), "start 0");
    }

    #[test]
    fn ut_med_010_ffmpeg_arguments() {
        let dir = Path::new("/run/user/1/sjurygg-x");
        let a = joined(&args(
            &Encoder::X264,
            "matroska",
            &OUT,
            0.0,
            None,
            None,
            dir,
            None,
        ));
        assert!(
            a.starts_with(
                &format!("-v error -nostdin -protocol_whitelist file -format_whitelist mov,matroska,mpegts,ogg,mp3,wav,flac,avi,mpeg,asf,flv,jpeg_pipe,tiff_pipe -codec_whitelist {} -max_pixels 100000000 -max_pixels:s 8294400 -f matroska -readrate 1 -readrate_initial_burst 10 -i file:/proc/self/fd/0 -map 0:V:0? -map 0:a:0? -sn -dn -fps_mode vfr ", planner::DECODERS)
            ),
            "{a}"
        );
        for part in [
            "-vf scale=1920:1080,fps=30,format=yuv420p -c:v libx264",
            "-c:a aac -b:a 192000 -ac 2",
            "-f hls -hls_time 4 -hls_list_size 15 -hls_flags delete_segments+temp_file+independent_segments",
            "-hls_segment_filename file:/run/user/1/sjurygg-x/s%d.ts file:/run/user/1/sjurygg-x/index.m3u8",
        ] {
            assert!(a.contains(part), "{part} not in {a}");
        }
        assert!(!a.contains("-ss"), "{a}");
        let vaapi = Encoder::Vaapi("/dev/dri/renderD128".into());
        let a = joined(&args(&vaapi, "mov", &OUT, 3600.0, None, None, dir, None));
        assert!(
            a.starts_with("-v error -nostdin -init_hw_device vaapi=va:/dev/dri/renderD128 -filter_hw_device va "),
            "{a}"
        );
        assert!(
            a.contains(
                "-f mov -readrate 1 -readrate_initial_burst 10 -ss 3600.000 -i file:/proc/self/fd/0"
            ),
            "{a}"
        );
        assert!(a.contains("format=nv12,hwupload -c:v h264_vaapi"), "{a}");
        let copy = Output {
            copy_video: true,
            copy_audio: true,
            size: None,
            ..OUT
        };
        let a = joined(&args(
            &vaapi,
            "mpegts",
            &copy,
            0.0,
            Some(1),
            None,
            dir,
            None,
        ));
        assert!(a.contains("-c:v copy") && a.contains("-c:a copy"), "{a}");
        assert!(!a.contains("vaapi") && !a.contains("-vf"), "{a}");
        // A copy has no burn-in.
        assert!(a.contains("-map 0:V:0? -map 0:a:0?"), "{a}");
    }

    /// REQ-MED-022: the picture subtitle stream is laid over the video before the scale. No `subtitles` filter.
    #[test]
    fn ut_med_022_burn_in_arguments() {
        let dir = Path::new("/run/user/1/sjurygg-x");
        let a = joined(&args(
            &Encoder::X264,
            "matroska",
            &OUT,
            0.0,
            Some(2),
            None,
            dir,
            None,
        ));
        assert!(
            a.contains(
                "-i file:/proc/self/fd/0 -sn -dn -fps_mode vfr -filter_complex \
                 [0:V:0][0:s:2]overlay=eof_action=pass,scale=1920:1080,fps=30,format=yuv420p[v] -map [v] \
                 -map 0:a:0? -c:v libx264"
            ),
            "{a}"
        );
        assert!(!a.contains("-vf") && !a.contains("subtitles="), "{a}");
    }
}

/// IT-MED-010 … IT-MED-013 with the real `ffmpeg`.
#[cfg(all(test, feature = "it"))]
pub(crate) mod it {
    use super::*;
    use std::io;
    use std::os::unix::fs::PermissionsExt;

    use sjurygg_core::plan::{self, DeviceModel, Plan};
    use sjurygg_core::settings::DeviceLimit;

    use crate::planner;

    fn err(e: impl std::fmt::Display) -> io::Error {
        io::Error::other(e.to_string())
    }

    /// Writes the program `path`, or replaces it with a new file. A child process writes it: this process never has it
    /// open for writing. Otherwise the child that another test thread forks at that time holds the descriptor until its
    /// exec, and a start of the program fails with ETXTBSY ("Text file busy").
    pub(crate) fn script(path: &Path, text: &str) -> io::Result<()> {
        use std::io::Write;
        let mut sh = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"cat >"$0.new" && chmod 755 "$0.new" && mv "$0.new" "$0""#,
            ])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = sh.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        let ok = sh.wait()?.success();
        ok.then_some(())
            .ok_or_else(|| err("sh could not write the script"))
    }

    /// Makes a test file with ffmpeg. `video` holds the codec arguments.
    pub(crate) fn make(path: &Path, size: &str, secs: u32, video: &[&str]) -> io::Result<()> {
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=duration={secs}:size={size}:rate=25"))
            .args(["-f", "lavfi", "-i"])
            .arg(format!("sine=duration={secs}"))
            .args(video)
            .args(["-c:a", "ac3", "-shortest"])
            .arg(path)
            .status()?
            .success();
        if ok {
            Ok(())
        } else {
            Err(err("ffmpeg could not make the test file"))
        }
    }

    /// Makes a video-only test file from the lavfi source `src`.
    pub(crate) fn make_video(path: &Path, src: &str, video: &[&str]) -> io::Result<()> {
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", src])
            .args(video)
            .arg(path)
            .status()?
            .success();
        if ok {
            Ok(())
        } else {
            Err(err("ffmpeg could not make the test file"))
        }
    }

    pub(crate) const HEVC_10BIT: &[&str] = &[
        "-c:v",
        "libx265",
        "-pix_fmt",
        "yuv420p10le",
        "-x265-params",
        "log-level=error",
    ];

    /// The streams of one segment: (codec, pixel format or "", width, height).
    /// The start time of a media file, from ffprobe.
    pub(crate) fn start_time(path: &Path) -> io::Result<f64> {
        let out = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=start_time",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()?;
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .map_err(err)
    }

    async fn streams(seg: &Path) -> io::Result<Vec<(String, String, u64, u64)>> {
        let out = tokio::process::Command::new("ffprobe")
            .args(["-v", "error", "-print_format", "json", "-show_entries"])
            .args(["stream=codec_name,pix_fmt,width,height"])
            .arg(seg)
            .output()
            .await?;
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(err)?;
        Ok(v["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| {
                let t = |k: &str| s[k].as_str().unwrap_or_default().to_owned();
                (
                    t("codec_name"),
                    t("pix_fmt"),
                    s["width"].as_u64().unwrap_or(0),
                    s["height"].as_u64().unwrap_or(0),
                )
            })
            .collect())
    }

    /// A transcode that stays live (no VOD playlist): a copied video, as ffmpeg cuts at the key frames of the source.
    /// The fake ffmpeg of the V1 tests ignores the arguments.
    pub(crate) async fn transcode_live(path: &Path, tools: &Tools) -> io::Result<Hls> {
        let file = File::open(path)?;
        let probe = planner::probe(&file, &tools.ffprobe).await.map_err(err)?;
        let caps = DeviceModel::ChromecastGen3.capabilities();
        let limit = DeviceLimit::default();
        let Plan::Transcode { reasons } = plan::plan(&probe, &caps, &limit, false) else {
            return Err(err("the plan is direct play"));
        };
        let mut out = plan::output(&probe, &caps, &limit, &reasons);
        out.copy_video = true;
        let hls = start(
            &file,
            probe.container,
            &out,
            0.0,
            None,
            probe.duration,
            tools,
        )
        .await;
        let hls = hls.map_err(err)?;
        assert!(hls.vod().is_none(), "a copied video must stay live");
        Ok(hls)
    }

    /// Plans `path` for Chromecast 3rd gen with `limit` and starts the transcode at `at`.
    pub(crate) async fn transcode(
        path: &Path,
        limit: &DeviceLimit,
        at: f64,
        tools: &Tools,
    ) -> io::Result<Hls> {
        let file = File::open(path)?;
        let probe = planner::probe(&file, &tools.ffprobe).await.map_err(err)?;
        let caps = DeviceModel::ChromecastGen3.capabilities();
        let Plan::Transcode { reasons } = plan::plan(&probe, &caps, limit, false) else {
            return Err(err("the plan is direct play"));
        };
        let out = plan::output(&probe, &caps, limit, &reasons);
        start(
            &file,
            probe.container,
            &out,
            at,
            None,
            probe.duration,
            tools,
        )
        .await
        .map_err(err)
    }

    /// A PNG of 64 × 36 with the ffmpeg source `lavfi`.
    pub(crate) fn picture(dir: &Path, name: &str, lavfi: &str) -> io::Result<PathBuf> {
        let path = dir.canonicalize()?.join(name);
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i", lavfi])
            .args(["-frames:v", "1", "-pix_fmt", "rgb24"])
            .arg(&path)
            .status()?;
        made.success()
            .then_some(path)
            .ok_or_else(|| err("ffmpeg could not make the picture"))
    }

    /// The frames of the segments in `dir`, each one as the mean colour (Y, U, V) of its 4 columns.
    fn columns(dir: &Path) -> io::Result<Vec<[[u8; 3]; 4]>> {
        use std::io::Write;
        let mut names: Vec<u32> = std::fs::read_dir(dir)?
            .flatten()
            .filter_map(|e| segment_index(e.file_name().to_str()?))
            .collect();
        names.sort();
        let mut ts = Vec::new();
        for k in names {
            ts.extend(std::fs::read(dir.join(format!("s{k}.ts")))?);
        }
        let mut all = tempfile::NamedTempFile::new()?;
        all.write_all(&ts)?;
        let out = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(all.path())
            .args(["-fps_mode", "passthrough", "-vf"])
            .args(["scale=4:1:flags=area,format=yuv444p", "-f", "rawvideo", "-"])
            .output()?;
        Ok(out
            .stdout
            .as_chunks::<12>()
            .0
            .iter()
            .map(|f| std::array::from_fn(|c| [f[c], f[4 + c], f[8 + c]]))
            .collect())
    }

    const WHITE: [u8; 3] = [235, 128, 128];
    const BLACK: [u8; 3] = [16, 128, 128];
    const RED: [u8; 3] = [63, 102, 240];
    const BLUE: [u8; 3] = [32, 240, 118];

    #[track_caller]
    fn near(got: [[u8; 3]; 4], want: [[u8; 3]; 4], what: &str) {
        let ok = got
            .iter()
            .flatten()
            .zip(want.iter().flatten())
            .all(|(a, b)| a.abs_diff(*b) <= 6);
        assert!(ok, "{what}: {got:?}, not {want:?}");
    }

    async fn begin(
        show: Show,
        at: f64,
        gpu: Gpu,
    ) -> io::Result<(Hls, tokio::sync::mpsc::UnboundedReceiver<(usize, String)>)> {
        let limit = DeviceLimit {
            max_height: Some(180),
            max_bitrate: None,
        };
        let caps = DeviceModel::ChromecastGen3.capabilities();
        start_show(show, at, &caps, &limit, &Tools::new(gpu))
            .await
            .map_err(err)
    }

    /// REQ-SET-004, REQ-CST-023: the frames of each transition, brightness and colour. Picture 1 is white, picture 2
    /// is red on its left half and blue on its right half, picture 3 is black. Each picture shows 2 s.
    #[tokio::test]
    async fn it_set_004_transitions() -> io::Result<()> {
        use ImageTransition::{Fade, FadeBlack, None, Slide, Wipe};
        let dir = tempfile::tempdir()?;
        let d = dir.path();
        let pictures = vec![
            picture(d, "1.png", "color=white:s=64x36")?,
            picture(
                d,
                "2.png",
                "color=red:s=64x36,format=rgb24,drawbox=x=32:w=32:h=36:color=blue:t=fill",
            )?,
            picture(d, "3.png", "color=black:s=64x36")?,
        ];
        let two = [RED, RED, BLUE, BLUE];
        let mix = |a: [u8; 3], b: [u8; 3]| {
            std::array::from_fn(|i| ((u16::from(a[i]) + u16::from(b[i])) / 2) as u8)
        };
        for (transition, gpu, first, second) in [
            (None, Gpu::CpuOnly, [WHITE; 4], two),
            (
                Fade,
                Gpu::CpuOnly,
                [
                    mix(WHITE, RED),
                    mix(WHITE, RED),
                    mix(WHITE, BLUE),
                    mix(WHITE, BLUE),
                ],
                [
                    mix(RED, BLACK),
                    mix(RED, BLACK),
                    mix(BLUE, BLACK),
                    mix(BLUE, BLACK),
                ],
            ),
            (FadeBlack, Gpu::CpuOnly, [BLACK; 4], [BLACK; 4]),
            (
                Slide,
                Gpu::CpuOnly,
                [WHITE, WHITE, RED, RED],
                [RED, RED, BLACK, BLACK],
            ),
            (
                Wipe,
                Gpu::CpuOnly,
                [WHITE, WHITE, BLUE, BLUE],
                [RED, RED, BLACK, BLACK],
            ),
            // The encoder of a video on this machine.
            (None, Gpu::Auto, [WHITE; 4], two),
        ] {
            let show = Show {
                pictures: pictures.clone(),
                period: 2,
                transition,
            };
            let (mut hls, mut failed) = begin(show, 0.0, gpu).await?;
            assert!(hls.ended().await);
            let f = columns(hls.dir())?;
            assert_eq!(f.len(), 180, "{transition:?}");
            for (at, want) in [
                // Frame 30 is the first one of the transition: nothing of picture 2 yet.
                (0, [WHITE; 4]),
                (29, [WHITE; 4]),
                (30, [WHITE; 4]),
                (45, first),
                (60, two),
                (89, two),
                (90, two),
                (105, second),
                (120, [BLACK; 4]),
                (150, [BLACK; 4]),
                (165, [BLACK; 4]),
                (179, [BLACK; 4]),
            ] {
                near(f[at], want, &format!("{transition:?}, frame {at}"));
            }
            // No flash: in a fade, one frame is at most 1/15 of the way.
            for i in (1..180).filter(|i| transition != None || i % 60 != 0) {
                for c in 0..4 {
                    let step = f[i][c][0].abs_diff(f[i - 1][c][0]);
                    let moves = matches!(transition, Slide | Wipe);
                    assert!(moves || step <= 24, "{transition:?}, frame {i}: {:?}", f[i]);
                }
            }
            assert!(failed.try_recv().is_err());
        }
        Ok(())
    }

    /// REQ-CST-023: a start in the middle, then a request for a segment before it. Each run names its segments and
    /// times as the whole show, and shows the picture of that time.
    #[tokio::test]
    async fn it_cst_023_restart_at_a_segment() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let pictures = [(1, "white"), (2, "red"), (3, "black")]
            .map(|(i, c)| {
                picture(
                    dir.path(),
                    &format!("{i}.png"),
                    &format!("color={c}:s=64x36"),
                )
            })
            .into_iter()
            .collect::<io::Result<Vec<_>>>()?;
        let show = Show {
            pictures,
            period: 6,
            transition: ImageTransition::Wipe,
        };
        // Second 8 of 18: picture 2 from its third second on.
        let (mut hls, _failed) = begin(show, 9.0, Gpu::CpuOnly).await?;
        assert!(hls.ended().await);
        let pts = first_pts(&hls.dir().join("s2.ts"), "v")?;
        assert!((9.3..9.6).contains(&pts), "{pts}");
        let f = columns(hls.dir())?;
        assert_eq!(f.len(), 300);
        near(f[0], [RED; 4], "second 8");
        near(f[105], [RED, RED, BLACK, BLACK], "second 11.5");
        near(f[120], [BLACK; 4], "second 12");
        let vod = hls.vod().ok_or_else(|| err("the show is not VOD"))?;
        assert!(vod.playlist().contains("s4.ts") && !vod.playlist().contains("s5.ts"));
        let seen = hls.dir().to_owned();
        // `ended` takes the request, and then gives the end of the new run.
        let (w, ended) = tokio::join!(vod.wait_for(0), hls.ended());
        assert_eq!((w, ended), (Wait::Ready, true));
        let pts = first_pts(&seen.join("s0.ts"), "v")?;
        assert!((1.3..1.6).contains(&pts), "{pts}");
        near(columns(&seen)?[0], [WHITE; 4], "second 0");
        Ok(())
    }

    /// An output of the feeder that counts the files in `dir` that this process has open at each write.
    struct Sink {
        bytes: Vec<u8>,
        dir: PathBuf,
        open: usize,
    }

    impl tokio::io::AsyncWrite for Sink {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            b: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            self.open += std::fs::read_dir("/proc/self/fd")?
                .flatten()
                .filter(|e| std::fs::read_link(e.path()).is_ok_and(|p| p.starts_with(&self.dir)))
                .count();
            self.bytes.extend(b);
            std::task::Poll::Ready(Ok(b.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// REQ-CST-023: a picture that cannot be read gives the frame before it, black when there is none, one message, and
    /// no fade to black. No picture file stays open while the frames go out.
    #[tokio::test]
    async fn it_cst_023_failed_pictures() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path().canonicalize()?;
        let bad = d.join("bad.jpg");
        std::fs::write(&bad, b"\xff\xd8\xff\xe0 not a picture")?;
        let white = picture(&d, "1.png", "color=white:s=64x36")?;
        let red = picture(&d, "2.png", "color=red:s=64x36")?;
        let (errors, mut failed) = tokio::sync::mpsc::unbounded_channel();
        let feeder = Arc::new(Feeder {
            show: Show {
                pictures: vec![bad.clone(), white, bad, red],
                period: 2,
                transition: ImageTransition::FadeBlack,
            },
            size: (64, 36),
            tools: Tools::new(Gpu::CpuOnly),
            failed: Default::default(),
            errors,
            first: FIRST_PICTURE,
            next: FIRST_PICTURE,
        });
        let run = async |start: u32| -> io::Result<String> {
            let mut sink = Sink {
                bytes: Vec::new(),
                dir: d.clone(),
                open: 0,
            };
            feeder.clone().run(start, &mut sink).await?;
            assert_eq!(sink.open, 0, "a picture file stays open");
            let (frames, rest) = sink.bytes.as_chunks::<{ 64 * 36 * 3 / 2 }>();
            assert!(rest.is_empty());
            Ok(frames
                .iter()
                .map(|f| match f[0] {
                    0..20 => 'b',
                    230.. => 'w',
                    _ => 'r',
                })
                .collect())
        };
        // Two frames for each second: 4 for each picture, and 4 more at the end.
        assert_eq!(run(0).await?, "bbbbwwwwwwwbrrrrrrrr");
        let first: Vec<usize> = [failed.try_recv(), failed.try_recv()]
            .into_iter()
            .filter_map(|r| r.ok().map(|(i, _)| i))
            .collect();
        assert_eq!(first, [0, 2]);
        // A restart at picture 3 finds the picture before it.
        assert_eq!(run(4).await?, "wwwbrrrrrrrr");
        assert!(failed.try_recv().is_err(), "a second message");
        Ok(())
    }

    /// A feeder for pictures of 64 × 36 with the ffmpeg `hang`, and 1 s for each picture.
    fn slow_feeder(
        hang: &Path,
        pictures: Vec<PathBuf>,
        (first, next): (u64, u64),
    ) -> (
        Arc<Feeder>,
        tokio::sync::mpsc::UnboundedReceiver<(usize, String)>,
    ) {
        let (errors, failed) = tokio::sync::mpsc::unbounded_channel();
        let mut tools = Tools::new(Gpu::CpuOnly);
        tools.ffmpeg = hang.to_owned();
        let feeder = Feeder {
            show: Show {
                pictures,
                period: 1,
                transition: ImageTransition::None,
            },
            size: (64, 36),
            tools,
            failed: Default::default(),
            errors,
            first: Duration::from_secs(first),
            next: Duration::from_secs(next),
        };
        (Arc::new(feeder), failed)
    }

    /// `testdata/hang-jpeg.sh` in `dir`: a path that no other test uses.
    fn hang_ffmpeg(dir: &Path) -> io::Result<PathBuf> {
        let path = dir.join("hang-ffmpeg");
        script(&path, include_str!("../testdata/hang-jpeg.sh"))?;
        Ok(path)
    }

    /// Stops the clock of tokio: only `advance` moves it, so a limit does not end while a good conversion is slow. The
    /// blocking task holds off the automatic advance of an idle runtime. It ends with the sender, or after 60 s: then a
    /// test that waits for ever gets its timeout.
    fn stop_clock() -> std::sync::mpsc::Sender<()> {
        let (hold, held) = std::sync::mpsc::channel();
        tokio::task::spawn_blocking(move || held.recv_timeout(Duration::from_secs(60)));
        tokio::time::pause();
        hold
    }

    /// Waits until a shell runs `hang` on a JPEG, and gives its process ID. Not the process `last`.
    async fn hangs(hang: &Path, last: Option<u32>) -> io::Result<u32> {
        let shell = [b"/bin/sh\0", hang.as_os_str().as_encoded_bytes(), b"\0"].concat();
        let find = move || {
            let end = std::time::Instant::now() + Duration::from_secs(30);
            while std::time::Instant::now() < end {
                let pid = std::fs::read_dir("/proc")?.flatten().find_map(|e| {
                    let pid = e.file_name().to_str()?.parse().ok()?;
                    let line = std::fs::read(e.path().join("cmdline")).ok()?;
                    let jpeg = line.windows(9).any(|w| w == b"jpeg_pipe");
                    (Some(pid) != last && jpeg && line.starts_with(&shell)).then_some(pid)
                });
                if let Some(pid) = pid {
                    return Ok(pid);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err("the hanging ffmpeg does not run"))
        };
        tokio::task::spawn_blocking(find).await.map_err(err)?
    }

    /// REQ-CST-023: the conversions of the first three pictures hang. They share one limit: the stream starts black after
    /// it, and the fourth picture shows.
    #[tokio::test]
    async fn it_cst_023_first_pictures_hang() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path().canonicalize()?;
        let jpeg = picture(&d, "1.jpg", "color=white:s=64x36")?;
        let white = picture(&d, "2.png", "color=white:s=64x36")?;
        let hang = hang_ffmpeg(&d)?;
        let pictures = vec![jpeg.clone(), jpeg.clone(), jpeg, white];
        let (feeder, mut failed) = slow_feeder(&hang, pictures, (4, 1));
        let _clock = stop_clock();
        let mut bytes = Vec::new();
        // Each limit ends only after its conversion hangs. The good conversion has all the time that it needs.
        let limits = async {
            let mut last = None;
            for (want, limit) in [(0, 4), (1, 1), (2, 1)] {
                last = Some(hangs(&hang, last).await?);
                assert!(failed.try_recv().is_err(), "{want}: before the limit");
                // The timer of tokio counts full milliseconds.
                tokio::time::advance(Duration::from_millis(limit * 1000 + 10)).await;
                let e = failed.recv().await;
                assert_eq!(e, Some((want, TranscodeError::Timeout.to_string())));
            }
            Ok(())
        };
        let run = async { tokio::try_join!(feeder.run(0, &mut bytes), limits) };
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .map_err(err)??;
        let white: Vec<bool> = bytes.chunks(64 * 36 * 3 / 2).map(|f| f[0] > 200).collect();
        assert_eq!(white, [false, false, false, true, true, true]);
        Ok(())
    }

    /// REQ-CST-023: a start at a damaged picture after many slow ones. The search for a picture before it ends at the limit, and the
    /// pictures without a full try are not failed ones.
    #[tokio::test]
    async fn it_cst_023_search_back_has_a_limit() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path().canonicalize()?;
        let mut pictures = vec![picture(&d, "1.jpg", "color=white:s=64x36")?; 29];
        let bad = d.join("bad.gif");
        std::fs::write(&bad, b"GIF89a not a picture")?;
        pictures.push(bad);
        let hang = hang_ffmpeg(&d)?;
        // The search has 2 s in all. A full try has 3 s, so no try of the search is a full one.
        let (feeder, mut failed) = slow_feeder(&hang, pictures, (2, 3));
        let _clock = stop_clock();
        let mut bytes = Vec::new();
        let limit = async {
            assert_eq!(failed.recv().await.map(|(i, _)| i), Some(29));
            hangs(&hang, None).await?;
            tokio::time::advance(Duration::from_millis(2010)).await;
            Ok(())
        };
        let run = async { tokio::try_join!(feeder.run(29, &mut bytes), limit) };
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .map_err(err)??;
        // 1 s of the picture, and 2 s more.
        assert_eq!(bytes.len(), 3 * 64 * 36 * 3 / 2);
        assert!(bytes[0] < 20, "black");
        assert!(failed.try_recv().is_err(), "a picture without a full try");
        Ok(())
    }

    /// The first packet time of the `v` or `a` stream of `seg`.
    fn first_pts(seg: &Path, stream: &str) -> io::Result<f64> {
        let out = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                stream,
                "-show_entries",
                "packet=pts_time",
            ])
            .args(["-of", "csv=p=0"])
            .arg(seg)
            .output()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim_end_matches(',').parse::<f64>().ok())
            .reduce(f64::min)
            .ok_or_else(|| err("no packet"))
    }

    /// REQ-MED-011: a VOD transcode that starts at a far segment (a restart, or a cast with a
    /// start) with copied AAC audio and a key frame each 10 s. The audio of its first segment starts with the video,
    /// not at the key frame before the start (10 s), so the TV does not play the audio late.
    #[tokio::test]
    async fn it_med_011_copied_audio_starts_with_the_video() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("gop10.mkv");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=duration=30:size=320x240:rate=25",
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=duration=30",
                "-c:v",
                "libx265",
                "-pix_fmt",
                "yuv420p10le",
            ])
            .args([
                "-x265-params",
                "log-level=error:keyint=250:min-keyint=250:scenecut=0",
                "-c:a",
                "aac",
            ])
            .arg(&src)
            .status()?
            .success();
        assert!(ok, "ffmpeg could not make the test file");
        let hls = transcode(
            &src,
            &DeviceLimit::default(),
            16.0,
            &Tools::new(Gpu::CpuOnly),
        )
        .await?;
        let v = hls.vod().ok_or_else(|| err("not VOD"))?;
        assert_eq!(v.wait_for(4).await, Wait::Ready);
        let seg = hls.dir().join("s4.ts");
        let (video, audio) = (first_pts(&seg, "v")?, first_pts(&seg, "a")?);
        assert!(
            audio >= video - 0.1,
            "audio from {audio} s, video from {video} s"
        );
        Ok(())
    }

    /// REQ-MED-012: with `cpu_only`, or when no GPU encoder works, the encoder is libx264. On a machine with a
    /// render node (for example an AMD GPU), `auto` picks VAAPI.
    #[tokio::test]
    async fn it_med_012_gpu_encoder_or_cpu() {
        let ffmpeg = Path::new("ffmpeg");
        let nodes = render_nodes();
        assert_eq!(
            pick(ffmpeg, Gpu::CpuOnly, nodes.clone()).await,
            Encoder::X264
        );
        assert_eq!(
            pick(ffmpeg, Gpu::Auto, vec!["/dev/null".into()]).await,
            Encoder::X264,
            "a node that does not work falls back"
        );
        // Any choice must encode. On an AMD GPU it is VAAPI.
        let e = pick(ffmpeg, Gpu::Auto, nodes.clone()).await;
        assert!(works(ffmpeg, &e).await, "{e:?}");
        // REQ-ARC-007: when VAAPI works outside the sandbox, the sandbox does not stop it.
        if let Some(node) = nodes.first() {
            let mut dev = OsString::from("vaapi=va:");
            dev.push(node);
            let plain = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-nostdin", "-init_hw_device"])
                .arg(dev)
                .args([
                    "-filter_hw_device",
                    "va",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=black:s=256x256:d=1",
                ])
                .args([
                    "-frames:v",
                    "1",
                    "-vf",
                    "format=nv12,hwupload",
                    "-c:v",
                    "h264_vaapi",
                ])
                .args(["-f", "null", "-"])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if plain {
                assert!(matches!(e, Encoder::Vaapi(_)), "{e:?}");
            }
        }
    }

    /// REQ-MED-010, REQ-MED-011: an HEVC 10-bit MKV with AC-3 becomes H.264 8-bit and AAC in HLS, with the encoder
    /// that `auto` picks and with libx264. The folder is private and goes away with the transcode.
    #[tokio::test]
    async fn it_med_010_hevc_10bit_mkv_to_h264_hls() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 2, HEVC_10BIT)?;
        for tools in [Tools::new(Gpu::Auto), Tools::new(Gpu::CpuOnly)] {
            let mut hls = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await?;
            let dir = hls.dir().to_owned();
            assert_eq!(dir.parent(), runtime_dir().as_deref());
            assert_eq!(std::fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
            let s = streams(&dir.join("s0.ts")).await?;
            assert_eq!(
                s,
                [
                    ("h264".into(), "yuv420p".into(), 320, 240),
                    ("aac".into(), String::new(), 0, 0)
                ],
                "{:?}",
                tools.encoder().await
            );
            // The 2 s file ends within the burst. The exit comes once, then never again.
            assert!(hls.ended().await);
            let again = tokio::time::timeout(Duration::from_millis(200), hls.ended()).await;
            assert!(again.is_err(), "the exit fired twice");
            drop(hls);
            assert!(!dir.exists(), "the folder is deleted");
        }
        Ok(())
    }

    /// A fake ffmpeg in `dir`: it writes the playlist and one segment into the folder of its last argument, then
    /// runs `then`.
    fn fake_ffmpeg(dir: &Path, then: &str) -> io::Result<PathBuf> {
        let path = dir.join("ffmpeg");
        script(
            &path,
            &format!(
                "#!/bin/sh\nfor a; do last=$a; done\np=${{last#file:}}\necho x > \"${{p%/*}}/s0.ts\"\n\
                 printf '#EXTM3U\\n' > \"$p\"\n{then}\n"
            ),
        )?;
        Ok(path)
    }

    /// For a short item, `start` returns only when the playlist has `#EXT-X-ENDLIST`. A long item does not wait.
    #[tokio::test]
    async fn short_item_starts_with_the_complete_playlist() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        let mut tools = Tools::new(Gpu::CpuOnly);
        // The fake writes a live playlist first, and the ENDLIST 1 s later.
        tools.ffmpeg = fake_ffmpeg(
            src.path(),
            "sleep 1\nprintf '#EXTM3U\\n#EXT-X-ENDLIST\\n' > \"$p\"\nexec sleep 1000",
        )?;
        let t = std::time::Instant::now();
        let hls = transcode_live(&mkv, &tools).await?;
        let text = std::fs::read_to_string(hls.dir().join(PLAYLIST))?;
        assert!(
            text.contains("#EXT-X-ENDLIST"),
            "start returned with {text:?}"
        );
        assert!(
            t.elapsed() >= Duration::from_millis(900),
            "{:?}",
            t.elapsed()
        );
        Ok(())
    }

    /// A Stop during the wait drops the `start` future: ffmpeg is killed and the folder goes.
    #[tokio::test]
    async fn stop_during_the_endlist_wait_ends_ffmpeg() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        // The sandbox lets ffmpeg write only its folder: the fake writes a mark there, then waits.
        let mark = src
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut tools = Tools::new(Gpu::CpuOnly);
        tools.ffmpeg = fake_ffmpeg(
            src.path(),
            &format!("echo {mark} > \"${{p%/*}}/info\"\nwhile :; do sleep 0.2; done"),
        )?;
        let task = tokio::spawn(async move { transcode_live(&mkv, &tools).await.map(drop) });
        let runtime = runtime_dir().ok_or_else(|| err("no runtime folder"))?;
        let mut dir = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            dir = std::fs::read_dir(&runtime)?
                .flatten()
                .map(|e| e.path())
                .find(|d| std::fs::read_to_string(d.join("info")).is_ok_and(|t| t.trim() == mark));
            if dir.is_some() {
                break;
            }
        }
        let dir = dir.ok_or_else(|| err("the fake ffmpeg did not start"))?;
        assert!(!task.is_finished(), "start must still wait for the ENDLIST");
        // Stop: the session drops the future of `start`.
        task.abort();
        let _ = task.await;
        // The fake runs in a PID namespace: find it by its path in the command lines. A killed process that is not
        // reaped yet is a zombie, with an empty command line.
        let fake = src.path().join("ffmpeg").to_string_lossy().into_owned();
        let running = || {
            std::fs::read_dir("/proc")
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    std::fs::read(e.path().join("cmdline"))
                        .is_ok_and(|c| String::from_utf8_lossy(&c).contains(&fake))
                })
        };
        let mut gone = false;
        for _ in 0..50 {
            if !running() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(gone, "the fake ffmpeg still runs");
        assert!(!dir.exists(), "{} is still there", dir.display());
        Ok(())
    }

    /// B5: a link in place of the playlist does not start the item, also when its target is there.
    #[tokio::test]
    async fn b5_playlist_link_does_not_start_the_item() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        let mut tools = Tools::new(Gpu::CpuOnly);
        tools.ffmpeg = src.path().join("ffmpeg");
        script(
            &tools.ffmpeg,
            "#!/bin/sh\nfor a; do last=$a; done\nln -s /etc/passwd \"${last#file:}\"\n",
        )?;
        let r = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await;
        assert!(r.is_err(), "the item started with a link as its playlist");
        Ok(())
    }

    /// The wait for `#EXT-X-ENDLIST` ends after `ENDLIST_WAIT`, and the item starts as live.
    #[tokio::test]
    async fn short_item_without_endlist_starts_after_the_limit() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        let mut tools = Tools::new(Gpu::CpuOnly);
        tools.ffmpeg = fake_ffmpeg(src.path(), "exec sleep 1000")?;
        let t = std::time::Instant::now();
        let hls = transcode_live(&mkv, &tools).await?;
        assert!(t.elapsed() >= ENDLIST_WAIT, "{:?}", t.elapsed());
        assert!(!std::fs::read_to_string(hls.dir().join(PLAYLIST))?.contains("ENDLIST"));
        Ok(())
    }

    /// An ffmpeg that writes one segment and then hangs is stopped when the playlist does not
    /// change for the stall time, and the item fails.
    #[tokio::test]
    async fn it_med_010_hung_ffmpeg_is_stopped() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        let mut tools = Tools::new(Gpu::CpuOnly);
        tools.ffmpeg = fake_ffmpeg(src.path(), "exec sleep 1000")?;
        let mut hls = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await?;
        hls.stall = Duration::from_secs(1);
        let r = tokio::time::timeout(Duration::from_secs(10), hls.ended()).await;
        assert_eq!(
            r.ok(),
            Some(false),
            "a hung ffmpeg must end the item as failed"
        );
        Ok(())
    }

    /// Calls `ended` again and again, as the session does: each event of the device drops the call, at least once per
    /// second while an item plays.
    async fn ended_between_events(hls: &mut Hls) -> Option<bool> {
        let ends = async {
            loop {
                let call = tokio::time::timeout(Duration::from_millis(200), hls.ended());
                if let Ok(ok) = call.await {
                    return ok;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), ends)
            .await
            .ok()
    }

    /// The time of the playlist does not count: after a suspend or a step of the clock it is old or in the future. New
    /// segments are progress.
    #[tokio::test]
    async fn it_med_010_working_ffmpeg_is_not_stopped() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        for date in ["2001-01-01", "2100-01-01"] {
            let mut tools = Tools::new(Gpu::CpuOnly);
            tools.ffmpeg = fake_ffmpeg(
                src.path(),
                &format!(
                    "for i in $(seq 20); do echo x >> \"${{p%/*}}/s$i.ts\"; touch -d {date} \"$p\"; \
                     sleep 0.3; done"
                ),
            )?;
            let mut hls = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await?;
            hls.stall = Duration::from_secs(2);
            let r = ended_between_events(&mut hls).await;
            assert_eq!(r, Some(true), "{date}");
        }
        Ok(())
    }

    /// No progress for the stall time stops ffmpeg, also while events of the device arrive, and also when the tool
    /// touches the playlist and writes to one file.
    #[tokio::test]
    async fn it_med_010_no_progress_is_stopped_while_events_arrive() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        for then in [
            "exec sleep 1000",
            "while :; do touch \"$p\"; echo x >> \"${p%/*}/s1.ts.tmp\"; sleep 0.2; done",
        ] {
            let mut tools = Tools::new(Gpu::CpuOnly);
            tools.ffmpeg = fake_ffmpeg(src.path(), then)?;
            let mut hls = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await?;
            hls.stall = Duration::from_secs(1);
            assert_eq!(ended_between_events(&mut hls).await, Some(false), "{then}");
        }
        Ok(())
    }

    /// B5: a transcode folder over its size limit, or with a folder in it, stops ffmpeg and fails the item.
    #[tokio::test]
    async fn b5_transcode_folder_has_a_size_limit() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        // Files with holes: they use no memory. Each is under the limit for one file.
        for fill in [
            "truncate -s 1100M \"${p%/*}/s1.ts\" \"${p%/*}/s2.ts\"",
            "mkdir \"${p%/*}/x\"",
            "chmod 300 \"${p%/*}\"",
            "truncate -s 1100M \"${p%/*}/s1.ts\" \"${p%/*}/s2.ts\"; exit 0",
        ] {
            let mut tools = Tools::new(Gpu::CpuOnly);
            tools.ffmpeg = fake_ffmpeg(src.path(), &format!("sleep 1\n{fill}\nexec sleep 1000"))?;
            let mut hls = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await?;
            assert_eq!(ended_between_events(&mut hls).await, Some(false), "{fill}");
        }
        // Before the first playlist.
        let mut tools = Tools::new(Gpu::CpuOnly);
        tools.ffmpeg = src.path().join("early");
        script(
            &tools.ffmpeg,
            "#!/bin/sh\nfor a; do last=$a; done\np=${last#file:}\n\
             truncate -s 1100M \"${p%/*}/s1.ts\" \"${p%/*}/s2.ts\"\nexec sleep 1000\n",
        )?;
        let r = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await;
        let text = r.err().map(|e| e.to_string());
        assert_eq!(text, Some(TranscodeError::Failed.to_string()));
        Ok(())
    }

    /// ffmpeg can exit with 0 after "Cannot allocate memory". That is a failure. The same exit
    /// without the text is a success.
    #[tokio::test]
    async fn it_med_010_exit_0_after_enomem_fails() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("a.mkv");
        make(&mkv, "320x240", 1, HEVC_10BIT)?;
        for (then, want) in [
            (
                "echo 'Error during demuxing: Cannot allocate memory' >&2; exit 0",
                false,
            ),
            ("exit 0", true),
        ] {
            let mut tools = Tools::new(Gpu::CpuOnly);
            tools.ffmpeg = fake_ffmpeg(src.path(), then)?;
            let mut hls = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await?;
            let r = tokio::time::timeout(Duration::from_secs(10), hls.ended()).await;
            assert_eq!(r.ok(), Some(want), "{then}");
        }
        Ok(())
    }

    /// REQ-ARC-007 acceptance: a 4K HEVC 10-bit file transcodes to 1080p H.264 in the
    /// sandbox with each encoder of this machine: VAAPI when a render node exists, and libx264.
    #[tokio::test]
    async fn it_arc_007_4k_transcode_in_the_sandbox() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mkv = src.path().join("4k.mkv");
        make(&mkv, "3840x2160", 2, HEVC_10BIT)?;
        let mut all = vec![Tools::new(Gpu::CpuOnly)];
        if !render_nodes().is_empty() {
            all.push(Tools::new(Gpu::Auto));
        }
        for tools in all {
            let e = tools.encoder().await;
            let mut hls = transcode(&mkv, &DeviceLimit::default(), 0.0, &tools).await?;
            let s = streams(&hls.dir().join("s0.ts")).await?;
            assert_eq!(
                s.first(),
                Some(&("h264".into(), "yuv420p".into(), 1920, 1080)),
                "{e:?}"
            );
            assert!(hls.ended().await, "{e:?}: ffmpeg failed");
        }
        Ok(())
    }

    /// A PGS stream of `w`×`h` with one white box of `bw`×`bh` at (`x`, `y`) from 0 s to `end` seconds.
    pub(crate) fn pgs(w: u16, h: u16, (x, y, bw, bh): (u16, u16, u16, u16), end: u32) -> Vec<u8> {
        fn seg(out: &mut Vec<u8>, pts: u32, kind: u8, data: &[u8]) {
            out.extend(b"PG");
            out.extend(pts.to_be_bytes());
            out.extend(0u32.to_be_bytes());
            out.push(kind);
            out.extend(u16::try_from(data.len()).unwrap_or(u16::MAX).to_be_bytes());
            out.extend(data);
        }
        let be = |v: u16| v.to_be_bytes();
        let pcs = |n: u16, objects: bool| {
            let mut d = [be(w), be(h)].concat();
            d.extend([0x10]);
            d.extend(be(n));
            d.extend([if objects { 0x80 } else { 0x00 }, 0, 0, u8::from(objects)]);
            if objects {
                d.extend([0, 0, 0, 0]);
                d.extend([be(x), be(y)].concat());
            }
            d
        };
        let wds = [&[1u8, 0][..], &be(x), &be(y), &be(bw), &be(bh)].concat();
        // One line: `bw` pixels of colour 1, then the end of the line.
        let line = [0x00, 0xC0 | (bw >> 8) as u8, (bw & 0xFF) as u8, 1, 0, 0];
        let rle = line.repeat(usize::from(bh));
        let len = u32::try_from(rle.len() + 4).unwrap_or(0).to_be_bytes();
        let mut ods = vec![0, 0, 0, 0xC0, len[1], len[2], len[3]];
        ods.extend([be(bw), be(bh)].concat());
        ods.extend(rle);
        let mut out = Vec::new();
        seg(&mut out, 0, 0x16, &pcs(0, true));
        seg(&mut out, 0, 0x17, &wds);
        seg(&mut out, 0, 0x14, &[0, 0, 1, 235, 128, 128, 255]);
        seg(&mut out, 0, 0x15, &ods);
        seg(&mut out, 0, 0x80, &[]);
        seg(&mut out, end * 90_000, 0x16, &pcs(1, false));
        seg(&mut out, end * 90_000, 0x17, &wds);
        seg(&mut out, end * 90_000, 0x80, &[]);
        out
    }

    /// The largest luma value of frame `n` of `file`.
    fn ymax(file: &Path, n: u32) -> io::Result<u32> {
        let o = std::process::Command::new("ffmpeg")
            .args(["-v", "info", "-i"])
            .arg(file)
            .args([
                "-vf",
                &format!(
                    "select=eq(n\\,{n}),signalstats,metadata=print:key=lavfi.signalstats.YMAX"
                ),
            ])
            .args(["-frames:v", "1", "-f", "null", "-"])
            .output()?;
        let text = String::from_utf8_lossy(&o.stderr);
        text.split("YMAX=")
            .nth(1)
            .and_then(|v| v.split_whitespace().next()?.parse().ok())
            .ok_or_else(|| err(format!("no YMAX: {text}")))
    }

    /// IT-MED-022: the PGS box is in the video of the transcode. Without `burn`, the black video stays black.
    #[tokio::test]
    async fn it_med_022_burn_in_a_pgs_stream() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let sup = src.path().join("x.sup");
        std::fs::write(&sup, pgs(320, 240, (60, 180, 200, 40), 2))?;
        let mkv = src.path().join("x.mkv");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=320x240:r=25:d=2",
            ])
            .args(["-f", "sup", "-i"])
            .arg(&sup)
            .args(["-map", "0", "-map", "1", "-c:v", "libx264", "-c:s", "copy"])
            .arg(&mkv)
            .status()?
            .success();
        assert!(ok, "ffmpeg could not make the file");
        let o = Output {
            copy_video: false,
            copy_audio: false,
            size: Some((320, 240)),
            fps: None,
            video_bitrate: 1_000_000,
        };
        let mut y = Vec::new();
        for burn in [Some(0), None] {
            let out = tempfile::tempdir()?;
            let st = tokio::process::Command::new("ffmpeg")
                .args(args(
                    &Encoder::X264,
                    "matroska",
                    &o,
                    0.0,
                    burn,
                    None,
                    out.path(),
                    None,
                ))
                .stdin(Stdio::from(File::open(&mkv)?))
                .kill_on_drop(true)
                .status();
            let st = tokio::time::timeout(Duration::from_secs(30), st)
                .await
                .map_err(err)??;
            assert!(st.success(), "ffmpeg failed with {burn:?}");
            y.push(ymax(&out.path().join("s0.ts"), 10)?);
        }
        assert!(
            y[0] > 200 && y[1] < 40,
            "YMAX with and without the burn-in: {y:?}"
        );
        Ok(())
    }

    /// sub2video allocates the PGS canvas (w×h×4) for each event. A canvas over
    /// `-max_pixels:s` is refused: the box of a 4000×4000 canvas does not reach the video.
    #[tokio::test]
    async fn b5_burn_in_refuses_a_large_pgs_canvas() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let sup = src.path().join("x.sup");
        std::fs::write(&sup, pgs(4000, 4000, (60, 180, 200, 40), 2))?;
        let mkv = src.path().join("x.mkv");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=320x240:r=25:d=2",
            ])
            .args(["-f", "sup", "-i"])
            .arg(&sup)
            .args(["-map", "0", "-map", "1", "-c:v", "libx264", "-c:s", "copy"])
            .arg(&mkv)
            .status()?
            .success();
        assert!(ok, "ffmpeg could not make the file");
        let o = Output {
            copy_video: false,
            copy_audio: false,
            size: Some((320, 240)),
            fps: None,
            video_bitrate: 1_000_000,
        };
        let out = tempfile::tempdir()?;
        let st = tokio::process::Command::new("ffmpeg")
            .args(args(
                &Encoder::X264,
                "matroska",
                &o,
                0.0,
                Some(0),
                None,
                out.path(),
                None,
            ))
            .stdin(Stdio::from(File::open(&mkv)?))
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        tokio::time::timeout(Duration::from_secs(30), st)
            .await
            .map_err(err)??;
        let y = ymax(&out.path().join("s0.ts"), 10)?;
        assert!(
            y < 40,
            "the box of the large canvas is in the video: YMAX {y}"
        );
        Ok(())
    }

    /// A 1.5 kB file with frame gaps of 100 000 s does not fill the folder. Before `-readrate` and
    /// `-fps_mode vfr`, it made 225 MB in 8 s.
    #[tokio::test]
    async fn b5_frame_gaps_keep_the_folder_small() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let gap = src.path().join("gap.mkv");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=160x120:r=1:d=3",
            ])
            .args([
                "-vf",
                "setpts=N*100000/TB",
                "-fps_mode",
                "vfr",
                "-c:v",
                "mjpeg",
            ])
            .arg(&gap)
            .status()?
            .success();
        assert!(ok, "ffmpeg could not make the file");
        let out = tempfile::tempdir()?;
        let o = Output {
            copy_video: false,
            copy_audio: false,
            size: Some((160, 120)),
            fps: None,
            video_bitrate: 8_000_000,
        };
        let mut child = tokio::process::Command::new("ffmpeg")
            .args(args(
                &Encoder::X264,
                "matroska",
                &o,
                0.0,
                None,
                None,
                out.path(),
                None,
            ))
            .stdin(Stdio::from(File::open(&gap)?))
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(child.try_wait()?.is_none(), "ffmpeg ended early");
        drop(child);
        let mut size = 0;
        for e in std::fs::read_dir(out.path())? {
            size += e?.metadata()?.len();
        }
        assert!(size < 1 << 20, "{size} bytes after 5 s");
        Ok(())
    }

    /// B5: an AVI with MPEG-4 part 2 and MP3 transcodes.
    #[tokio::test]
    async fn it_med_010_avi_transcodes() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let avi = src.path().join("a.avi");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=duration=2:size=320x240:rate=25",
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=duration=2",
                "-c:v",
                "mpeg4",
                "-c:a",
                "libmp3lame",
            ])
            .arg(&avi)
            .status()?
            .success();
        assert!(ok, "ffmpeg could not make the AVI");
        let probe = planner::probe(&File::open(&avi)?, Path::new("ffprobe"))
            .await
            .map_err(err)?;
        assert_eq!(probe.container, Container::Avi);
        let hls = transcode(&avi, &DeviceLimit::default(), 0.0, &Tools::new(Gpu::Auto)).await?;
        let s = streams(&hls.dir().join("s0.ts")).await?;
        let codecs: Vec<&str> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(codecs, ["h264", "aac"]);
        Ok(())
    }

    /// REQ-MED-013: a file above the user's resolution limit arrives at the limit.
    #[tokio::test]
    async fn it_med_013_limit_scales_the_transcode() -> io::Result<()> {
        let src = tempfile::tempdir()?;
        let mp4 = src.path().join("a.mp4");
        make(
            &mp4,
            "640x480",
            1,
            &["-c:v", "libx264", "-pix_fmt", "yuv420p"],
        )?;
        let limit = DeviceLimit {
            max_height: Some(240),
            max_bitrate: None,
        };
        let hls = transcode(&mp4, &limit, 0.0, &Tools::new(Gpu::Auto)).await?;
        let s = streams(&hls.dir().join("s0.ts")).await?;
        assert_eq!(
            s.first().map(|s| (s.0.as_str(), s.2, s.3)),
            Some(("h264", 320, 240))
        );
        Ok(())
    }
}
