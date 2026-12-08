//! Runs `ffmpeg` to make H.264 and AAC HLS segments in a private folder (REQ-MED-010 … REQ-MED-013). The media file
//! is untrusted input (trust boundary B5): `ffmpeg` reads the file that `sources` opened, through
//! `/proc/self/fd/0`, with a fixed demuxer and `-protocol_whitelist file`. It never opens the path again.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use sjurygg_core::plan::{AUDIO_BITRATE, Container, Output};
use sjurygg_core::settings::Gpu;
use tokio::process::Child;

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

/// The state of a VOD transcode that the HTTP server shares. Only the session task starts ffmpeg: a request
/// asks it through `restart`, which holds one request at a time.
pub struct Vod {
    dir: PathBuf,
    segments: u32,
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
        if self.path(k).exists() {
            return Wait::Ready;
        }
        let Ok(_slot) = self.waiting.clone().try_acquire_owned() else {
            return Wait::Busy;
        };
        let end = tokio::time::Instant::now() + HOLD;
        let mut asked = false;
        while tokio::time::Instant::now() < end {
            if self.path(k).exists() {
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
        a.extend(s(&["-c:v", codec(e)]));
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

/// A running transcode. Dropping it kills `ffmpeg` and deletes the folder (REQ-MED-011).
pub struct Hls {
    // Field order is drop order: kill ffmpeg first, then delete its folder.
    // ponytail: the kill does not wait for the exit, so ffmpeg can write one more file after the delete and leave
    // the folder behind in $XDG_RUNTIME_DIR (a tmpfs that the system clears at logout). Wait for the exit in a task
    // if that shows up.
    child: Child,
    dir: tempfile::TempDir,
    /// A VOD transcode: the shared state and what a restart needs.
    vod: Option<(Arc<Vod>, Respawn, tokio::sync::mpsc::Receiver<u32>)>,
    /// The ffmpeg in `child` runs.
    running: bool,
    /// [`Hls::ended`] gave the exit.
    ended: bool,
    /// `true` when ffmpeg wrote "Cannot allocate memory".
    enomem: tokio::task::JoinHandle<bool>,
    /// A playlist older than this is a hung ffmpeg.
    pub(crate) stall: Duration,
    /// The start of the running ffmpeg. The stall check counts from it, so that a restart has the full time.
    since: tokio::time::Instant,
}

/// What a run of ffmpeg needs: the arguments of [`start`]. A VOD transcode starts it again at other segments.
struct Respawn {
    file: File,
    demuxer: &'static str,
    out: Output,
    burn: Option<u32>,
    duration: Option<f64>,
    enc: Encoder,
    ffmpeg: PathBuf,
    /// The start position of a live transcode.
    start: f64,
    /// The segments of the VOD playlist. `None`: a live transcode.
    segments: Option<u32>,
}

impl Respawn {
    /// Starts ffmpeg in `dir`: a VOD run at segment `k`, or the live run at `start` when `k` is `None`.
    fn spawn(&self, dir: &Path, k: Option<u32>) -> Result<Child, TranscodeError> {
        let start = k.map_or(self.start, |k| f64::from(k * SEGMENT));
        let mut cmd = planner::command(&self.ffmpeg, planner::Job::Transcode(dir))
            .map_err(TranscodeError::from_spawn)?;
        cmd.args(args(
            &self.enc,
            self.demuxer,
            &self.out,
            start,
            self.burn,
            self.duration,
            dir,
            k.zip(self.segments),
        ))
        .stdin(Stdio::from(crate::platform::tool_input(&self.file)?))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        planner::spawn_confined(&mut cmd, planner::Job::Transcode(dir))
            .map_err(TranscodeError::from_spawn)
    }
}

/// The playlist changes at each segment (4 s), also in a pause: `-readrate` does not stop.
const STALL: Duration = Duration::from_secs(90);
/// How often [`Hls::ended`] checks the playlist.
const WATCH: Duration = Duration::from_secs(5);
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
    /// A playlist that does not change for [`STALL`] is a hung ffmpeg: it is killed, and the item fails. An exit 0
    /// after "Cannot allocate memory" is a failure too.
    pub async fn ended(&mut self) -> bool {
        if self.ended {
            return std::future::pending().await;
        }
        let Self {
            child,
            dir,
            vod,
            running,
            enomem,
            stall,
            since,
            ..
        } = self;
        let stall = *stall;
        // VOD: ffmpeg writes its own playlist under another name. A run that ends with success leaves the item open:
        // a later request can restart ffmpeg at a segment that is not there.
        let playlist = dir
            .path()
            .join(if vod.is_some() { FF_PLAYLIST } else { PLAYLIST });
        let mut oom = false;
        let ok = loop {
            tokio::select! {
                st = child.wait(), if *running => {
                    // The standard error ends with the process.
                    oom = tokio::time::timeout(Duration::from_secs(2), &mut *enomem)
                        .await
                        .is_ok_and(|r| r.unwrap_or(false));
                    let ok = st.is_ok_and(|s| s.success()) && !oom;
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
                    *since = tokio::time::Instant::now();
                    // The new run is known before its folder is empty, so that a waiting request does not
                    // see the end of the old run and an empty folder (404).
                    v.first.store(k, std::sync::atomic::Ordering::SeqCst);
                    v.done.store(false, std::sync::atomic::Ordering::SeqCst);
                    // The files of the old run leave its list no more (also `.tmp` files): remove all but the
                    // playlist of the daemon, so that the folder does not grow at each seek. ponytail: a file that
                    // the old run writes after this stays until the end of the item.
                    for e in std::fs::read_dir(dir.path()).into_iter().flatten().flatten() {
                        if e.file_name() != PLAYLIST {
                            let _ = std::fs::remove_file(e.path());
                        }
                    }
                    tracing::info!("ffmpeg restarts at segment {k}");
                    match respawn.spawn(dir.path(), Some(k)) {
                        Ok(mut c) => {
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
                () = tokio::time::sleep(WATCH.min(stall)), if *running => {
                    // After a restart the age counts from the restart.
                    let age = std::fs::metadata(&playlist)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok());
                    if age.is_none_or(|a| a > stall) && since.elapsed() > stall {
                        tracing::warn!("ffmpeg wrote no segment for {} s: stopped", stall.as_secs());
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
        if stale && std::fs::remove_dir_all(e.path()).is_ok() {
            n += 1;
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
    let runtime = runtime_dir().ok_or(TranscodeError::NoRuntimeDir)?;
    #[cfg(windows)]
    std::fs::create_dir_all(&runtime)?;
    let mut b = tempfile::Builder::new();
    b.prefix(FOLDER_PREFIX);
    // tempfile makes 0755 without this. Windows: the folder of %LOCALAPPDATA% inherits the
    // user-only access list.
    #[cfg(unix)]
    b.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let dir = b.tempdir_in(runtime)?;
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
    // The playlist of the daemon is there before ffmpeg starts. `vod`: the segment count and the first segment.
    let vod = match duration.filter(|d| {
        d.is_finite()
            && *d > 0.0
            && !out.copy_video
            && out.size.is_some()
            && segment_count(*d) <= MAX_SEGMENTS
    }) {
        Some(d) => {
            std::fs::write(dir.path().join(PLAYLIST), vod_playlist(d))?;
            let n = segment_count(d);
            Some((n, ((start.max(0.0) / f64::from(SEGMENT)) as u32).min(n - 1)))
        }
        None => None,
    };
    let respawn = Respawn {
        file: crate::platform::tool_input(file)?,
        demuxer,
        out: *out,
        burn,
        duration,
        enc,
        ffmpeg: tools.ffmpeg.clone(),
        start,
        segments: vod.map(|(n, _)| n),
    };
    let mut child = respawn.spawn(dir.path(), vod.map(|(_, k)| k))?;
    let playlist = dir
        .path()
        .join(if vod.is_some() { FF_PLAYLIST } else { PLAYLIST });
    // A playlist without `#EXT-X-ENDLIST` is a live stream for the Cast receiver (Shaka). Its seek window then
    // moves at the wall-clock speed from the first read, and a receiver that buffers falls behind the window and
    // jumps forward. A short item is complete about 2 s after the start, so the receiver gets it as VOD from the
    // first read. After `ENDLIST_WAIT` the item starts as live, as before.
    let whole = vod.is_none() && duration.is_some_and(|d| short(d - start));
    let begin = tokio::time::Instant::now();
    let ready = async {
        loop {
            if playlist.exists()
                && (!whole
                    || begin.elapsed() >= ENDLIST_WAIT
                    || std::fs::read_to_string(&playlist)
                        .is_ok_and(|p| p.contains("#EXT-X-ENDLIST")))
            {
                return Ok(());
            }
            if let Some(st) = child.try_wait()? {
                // A short file can end before the first check.
                return if st.success() && playlist.exists() {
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
        Some((segments, k)) => {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let v = Vod {
                dir: dir.path().to_owned(),
                segments,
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
        dir,
        vod,
        running: true,
        ended: false,
        enomem,
        stall: STALL,
        since: tokio::time::Instant::now(),
    })
}

#[cfg(test)]
mod tests {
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
                // The test folder is a Unix path; `join` adds `\`.
                .replace('\\', "/")
                // No `file:` on the output paths of Windows.
                .replace(" /run/", " file:/run/")
        };
        s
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

    fn vod(dir: &Path, segments: u32) -> (Arc<Vod>, tokio::sync::mpsc::Receiver<u32>) {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let v = Vod {
            dir: dir.to_owned(),
            segments,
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
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("ffmpeg");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nfor a; do last=$a; done\np=${{last#file:}}\necho x > \"${{p%/*}}/s0.ts\"\n\
                 printf '#EXTM3U\\n' > \"$p\"\n{then}\n"
            ),
        )?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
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
