//! Media plan: direct play or transcode (REQ-MED-002, REQ-MED-013, REQ-MED-022), and images (REQ-MED-030).

use crate::settings::DeviceLimit;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    WebM,
    Matroska,
    Mp2t,
    Ogg,
    Mp3,
    Wav,
    Flac,
    Avi,
    /// MPEG program stream.
    Mpeg,
    Asf,
    Flv,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Vp8,
    Vp9,
    Av1,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Aac,
    Mp3,
    Opus,
    Vorbis,
    Flac,
    Pcm,
    Ac3,
    Eac3,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleKind {
    /// SRT, ASS, WebVTT, mov_text: sent as a text track.
    Text,
    /// PGS, VobSub: shown only when burned in.
    Picture,
}

/// One subtitle stream of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subtitle {
    /// `N` of the stream specifier `0:s:N`: the place among all subtitle streams of the file.
    pub index: u32,
    pub kind: SubtitleKind,
    /// The `language` tag, for example "eng".
    pub language: Option<String>,
    /// The `title` tag.
    pub title: Option<String>,
}

/// The video stream as `ffprobe` reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoStream {
    pub codec: VideoCodec,
    /// `ffprobe` profile name, for example "High" or "Main 10". `None` when not reported.
    pub profile: Option<String>,
    /// Level × 10, for example 41 for 4.1. The caller converts HEVC `level` (÷ 3). `None` when not reported.
    pub level: Option<u32>,
    pub bit_depth: u8,
    pub width: u32,
    pub height: u32,
    /// Frames per second, rounded to the nearest integer.
    pub fps: u32,
    /// Seconds of the video stream, when the container gives it. It can be shorter than [`Probe::duration`].
    pub duration: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub container: Container,
    pub video: Option<VideoStream>,
    /// The audio track that plays. ponytail: one track; add a list when the user can pick audio tracks.
    pub audio: Option<AudioCodec>,
    /// The text and picture subtitle streams. Other subtitle streams are not in the list.
    pub subtitles: Vec<Subtitle>,
    /// Total bits per second.
    pub bitrate: Option<u64>,
    /// Seconds.
    pub duration: Option<f64>,
}

/// One video mode a device decodes. A stream plays direct when one entry accepts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSupport {
    pub codec: VideoCodec,
    /// Accepted `ffprobe` profile names. Empty accepts every profile.
    pub profiles: &'static [&'static str],
    /// Level × 10. `None` accepts every level.
    pub max_level: Option<u32>,
    pub max_bit_depth: u8,
    /// Long side.
    pub max_width: u32,
    /// Short side.
    pub max_height: u32,
    pub max_fps: u32,
}

/// What a device plays without a transcode. For FCast the daemon builds it from what the receiver sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub video: Vec<VideoSupport>,
    /// (container, video codec) pairs that play. A container or pair not in the lists does not play direct.
    pub video_pairs: Vec<(Container, VideoCodec)>,
    /// (container, audio codec) pairs that play. An audio codec in no pair is not decoded.
    pub audio_pairs: Vec<(Container, AudioCodec)>,
}

pub const H264_PROFILES: &[&str] = &["Constrained Baseline", "Baseline", "Main", "High"];
pub const HEVC_PROFILES: &[&str] = &["Main", "Main 10"];
pub const VP9_PROFILES: &[&str] = &["Profile 0", "Profile 2"];
pub const AV1_PROFILES: &[&str] = &["Main"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceModel {
    /// Chromecast 1st and 2nd generation.
    ChromecastGen1Gen2,
    ChromecastGen3,
    ChromecastUltra,
    ChromecastWithGoogleTv,
    GoogleTvStreamer,
    /// Any other Android TV with a built-in Cast receiver.
    AndroidTv,
}

const fn v(
    codec: VideoCodec,
    profiles: &'static [&'static str],
    max_level: Option<u32>,
    max_bit_depth: u8,
    (max_width, max_height, max_fps): (u32, u32, u32),
) -> VideoSupport {
    VideoSupport {
        codec,
        profiles,
        max_level,
        max_bit_depth,
        max_width,
        max_height,
        max_fps,
    }
}

const P720_60: (u32, u32, u32) = (1280, 720, 60);
const P1080_30: (u32, u32, u32) = (1920, 1080, 30);
const P1080_60: (u32, u32, u32) = (1920, 1080, 60);
const K4_30: (u32, u32, u32) = (3840, 2160, 30);
const K4_60: (u32, u32, u32) = (3840, 2160, 60);

impl DeviceModel {
    /// Capability table. Source: https://developers.google.com/cast/docs/media.
    /// Entries marked "Assumed" are not on that page.
    pub fn capabilities(self) -> Capabilities {
        use VideoCodec::*;
        let video = match self {
            Self::ChromecastGen1Gen2 => vec![
                v(H264, H264_PROFILES, Some(41), 8, P720_60),
                v(H264, H264_PROFILES, Some(41), 8, P1080_30),
                v(Vp8, &[], None, 8, P720_60),
                v(Vp8, &[], None, 8, P1080_30),
            ],
            Self::ChromecastGen3 => vec![
                v(H264, H264_PROFILES, Some(42), 8, P1080_60),
                v(Vp8, &[], None, 8, P720_60),
                v(Vp8, &[], None, 8, P1080_30),
            ],
            Self::ChromecastUltra => vec![
                v(H264, H264_PROFILES, Some(42), 8, P1080_60),
                v(Vp8, &[], None, 8, K4_30),
                v(Hevc, HEVC_PROFILES, Some(51), 10, K4_60),
                v(Vp9, VP9_PROFILES, Some(51), 10, K4_60),
            ],
            Self::ChromecastWithGoogleTv => vec![
                v(H264, H264_PROFILES, Some(51), 8, K4_30),
                // Assumed: level 5.1 allows 1080p60; the page names only 4K30.
                v(H264, H264_PROFILES, Some(51), 8, P1080_60),
                v(Hevc, HEVC_PROFILES, Some(51), 10, K4_60),
                // The page names VP9 Profile 2. Assumed: Profile 0 too.
                v(Vp9, VP9_PROFILES, None, 10, K4_60),
            ],
            Self::GoogleTvStreamer => vec![
                v(H264, H264_PROFILES, Some(52), 8, K4_60),
                v(Hevc, HEVC_PROFILES, Some(51), 10, K4_60),
                // The page names VP9 Profile 2. Assumed: Profile 0 too.
                v(Vp9, VP9_PROFILES, None, 10, K4_60),
                // ponytail: no AV1 row. The page names AV1 but gives no container for it; add
                // v(Av1, AV1_PROFILES, Some(51), 10, K4_60) and a pair when a media type row confirms one.
            ],
            // Assumed: not on the page. A conservative guess like gen 3 without VP8.
            Self::AndroidTv => vec![v(H264, H264_PROFILES, Some(42), 8, P1080_60)],
        };
        use AudioCodec::{Aac, Mp3 as Mp3Audio, Vorbis};
        use Container::{Mp3, Mp4, WebM};
        Capabilities {
            video,
            // Only pairs with a row in the "Media type strings" tables of the page, and MP3 files.
            // ponytail: no MP2T, OGG, WAV or FLAC pairs, Opus, FLAC and PCM audio, or AV1 in any
            // container: the page has no row for them, so they are remuxed or transcoded. Add a pair
            // when a row on developers.google.com/cast/docs/media confirms it.
            video_pairs: vec![(Mp4, H264), (Mp4, Hevc), (WebM, Vp8), (WebM, Vp9)],
            // AC-3 and E-AC-3 are passthrough only, so they are not here.
            audio_pairs: vec![(Mp4, Aac), (Mp4, Mp3Audio), (Mp3, Mp3Audio), (WebM, Vorbis)],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// Container not supported, or HEVC in MPEG-TS. A remux can be enough.
    Container,
    /// Video codec, profile, level, bit depth, resolution or frame rate not supported.
    Video,
    Audio,
    /// Above the user's resolution limit (REQ-MED-013).
    ResolutionLimit,
    /// Above the user's bit rate limit (REQ-MED-013).
    BitrateLimit,
    /// A picture subtitle is to be burned in (REQ-MED-022).
    BurnIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    DirectPlay,
    Transcode { reasons: Vec<Reason> },
}

fn video_ok(s: &VideoStream, caps: &Capabilities) -> bool {
    let (long, short) = (s.width.max(s.height), s.width.min(s.height));
    caps.video.iter().any(|m| {
        m.codec == s.codec
            && (m.profiles.is_empty()
                || s.profile.as_deref().is_none_or(|p| m.profiles.contains(&p)))
            && m.max_level.zip(s.level).is_none_or(|(max, l)| l <= max)
            && s.bit_depth <= m.max_bit_depth
            && long <= m.max_width
            && short <= m.max_height
            && s.fps <= m.max_fps
    })
}

/// REQ-MED-022: the picture subtitle stream that a burn-in shows, as `N` of `0:s:N`: the first one.
/// ponytail: the first picture stream. Add a choice when the player window lists picture streams.
pub fn burn_in_stream(probe: &Probe) -> Option<u32> {
    probe
        .subtitles
        .iter()
        .find(|s| s.kind == SubtitleKind::Picture)
        .map(|s| s.index)
}

/// Decides direct play or transcode. `burn_in` is the user's choice to burn picture subtitles in.
pub fn plan(probe: &Probe, caps: &Capabilities, limit: &DeviceLimit, burn_in: bool) -> Plan {
    let mut reasons = Vec::new();
    let c = probe.container;
    if !caps.video_pairs.iter().any(|p| p.0 == c) && !caps.audio_pairs.iter().any(|p| p.0 == c) {
        reasons.push(Reason::Container);
    }
    if let Some(s) = &probe.video {
        if !video_ok(s, caps) {
            reasons.push(Reason::Video);
        } else if !caps.video_pairs.contains(&(c, s.codec)) {
            // The device decodes the codec, but not in this container: a remux is enough.
            reasons.push(Reason::Container);
        }
        if limit
            .max_height
            .is_some_and(|max| s.width.min(s.height) > max)
        {
            reasons.push(Reason::ResolutionLimit);
        }
    }
    if let Some(a) = probe.audio {
        if !caps.audio_pairs.iter().any(|p| p.1 == a) {
            reasons.push(Reason::Audio);
        } else if !caps.audio_pairs.contains(&(c, a)) {
            reasons.push(Reason::Container);
        }
    }
    if limit
        .max_bitrate
        .zip(probe.bitrate)
        .is_some_and(|(max, b)| b > max)
    {
        reasons.push(Reason::BitrateLimit);
    }
    if burn_in && burn_in_stream(probe).is_some() {
        reasons.push(Reason::BurnIn);
    }
    reasons.sort();
    reasons.dedup();
    if reasons.is_empty() {
        Plan::DirectPlay
    } else {
        Plan::Transcode { reasons }
    }
}

/// What `ffmpeg` makes of a file that needs a transcode: H.264 and AAC (REQ-MED-010), in the device's H.264 limits
/// and the user's limit (REQ-MED-013).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Output {
    /// Copy the H.264 stream as it is: only the container or the audio is wrong.
    pub copy_video: bool,
    /// Copy the AAC stream as it is.
    pub copy_audio: bool,
    /// The width and height of the encoded video: even, in the limits. `None` when no video is encoded.
    pub size: Option<(u32, u32)>,
    /// Lower the frame rate to this value. `None` keeps the frame rate.
    pub fps: Option<u32>,
    /// Bits per second of the encoded video.
    pub video_bitrate: u64,
}

/// Bits per second of the encoded AAC audio.
pub const AUDIO_BITRATE: u64 = 192_000;
const VIDEO_BITRATE: u64 = 8_000_000;
const MIN_VIDEO_BITRATE: u64 = 500_000;

/// The largest mode of the device, of `codec` or of each codec, as (long side, short side, fps).
fn largest(caps: &Capabilities, codec: Option<VideoCodec>) -> (u32, u32, u32) {
    caps.video
        .iter()
        .filter(|m| codec.is_none_or(|c| m.codec == c))
        .max_by_key(|m| (m.max_width * m.max_height, m.max_fps))
        .map_or(P1080_30, |m| (m.max_width, m.max_height, m.max_fps))
}

/// The box (long side, short side) that an image must fit in: the largest video mode, which is the screen
/// of the device (REQ-MED-030).
pub fn image_box(caps: &Capabilities) -> (u32, u32) {
    let (long, short, _) = largest(caps, None);
    (long, short)
}

/// The output for a file that `plan` sent to transcode for `reasons`.
pub fn output(
    probe: &Probe,
    caps: &Capabilities,
    limit: &DeviceLimit,
    reasons: &[Reason],
) -> Output {
    // The largest H.264 mode of the device limits the output.
    let (max_long, max_short, max_fps) = largest(caps, Some(VideoCodec::H264));
    let max_short = limit.max_height.map_or(max_short, |h| h.min(max_short));
    let encode = [
        Reason::Video,
        Reason::ResolutionLimit,
        Reason::BitrateLimit,
        Reason::BurnIn,
    ];
    let copy_video = probe
        .video
        .as_ref()
        .is_some_and(|s| s.codec == VideoCodec::H264)
        && !reasons.iter().any(|r| encode.contains(r));
    let (mut size, mut fps) = (None, None);
    if let Some(s) = probe.video.as_ref().filter(|_| !copy_video) {
        let (long, short) = (s.width.max(s.height), s.width.min(s.height));
        let f = (f64::from(max_long) / f64::from(long.max(1)))
            .min(f64::from(max_short) / f64::from(short.max(1)));
        // H.264 4:2:0 needs even sizes.
        let even = |x: u32| {
            if f < 1.0 {
                ((f64::from(x) * f / 2.0).round() as u32).max(1) * 2
            } else {
                (x & !1).max(2)
            }
        };
        size = Some((even(s.width), even(s.height)));
        fps = (s.fps > max_fps).then_some(max_fps);
    }
    Output {
        copy_video,
        copy_audio: probe.audio == Some(AudioCodec::Aac) && !reasons.contains(&Reason::Audio),
        size,
        fps,
        video_bitrate: limit
            .max_bitrate
            .map_or(VIDEO_BITRATE, |b| b.saturating_sub(AUDIO_BITRATE))
            .clamp(MIN_VIDEO_BITRATE, VIDEO_BITRATE),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
    WebP,
    Gif,
    Heic,
    Avif,
    Tiff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImagePlan {
    Direct,
    ConvertToJpeg,
}

/// REQ-MED-030: JPEG, PNG and WebP go as they are when they fit in the screen box. HEIC, AVIF and TIFF are converted
/// to JPEG. A `too_large` image is made smaller: a receiver shows nothing while it loads and decodes a photo of full
/// size. An image with an EXIF orientation other than "normal" (`oriented`) is converted too: the conversion turns
/// the pixels. A JPEG has no transparency: a transparent area becomes black. A GIF always goes as it is: it can be
/// animated.
pub fn plan_image(format: ImageFormat, oriented: bool, too_large: bool) -> ImagePlan {
    use ImageFormat::{Avif, Gif, Heic, Jpeg, Png, Tiff, WebP};
    match format {
        Gif => ImagePlan::Direct,
        Jpeg | Png | WebP if !oriented && !too_large => ImagePlan::Direct,
        Jpeg | Png | WebP | Heic | Avif | Tiff => ImagePlan::ConvertToJpeg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(
        codec: VideoCodec,
        profile: &str,
        level: u32,
        depth: u8,
        w: u32,
        h: u32,
        fps: u32,
    ) -> Probe {
        Probe {
            container: Container::Mp4,
            video: Some(VideoStream {
                codec,
                profile: Some(profile.into()),
                level: Some(level),
                bit_depth: depth,
                width: w,
                height: h,
                fps,
                duration: None,
            }),
            audio: Some(AudioCodec::Aac),
            subtitles: vec![],
            bitrate: Some(8_000_000),
            duration: None,
        }
    }

    fn plan_for(p: &Probe, m: DeviceModel) -> Plan {
        plan(p, &m.capabilities(), &DeviceLimit::default(), false)
    }

    fn transcode(reasons: &[Reason]) -> Plan {
        Plan::Transcode {
            reasons: reasons.to_vec(),
        }
    }

    #[test]
    fn ut_med_002_hevc_10bit_direct_on_google_tv_transcoded_on_gen3() {
        let p = video(VideoCodec::Hevc, "Main 10", 51, 10, 3840, 2160, 24);
        assert_eq!(
            plan_for(&p, DeviceModel::ChromecastWithGoogleTv),
            Plan::DirectPlay
        );
        assert_eq!(
            plan_for(&p, DeviceModel::ChromecastGen3),
            transcode(&[Reason::Video])
        );
    }

    #[test]
    fn ut_med_002_h264_limits_per_model() {
        let p1080_60 = video(VideoCodec::H264, "High", 42, 8, 1920, 1080, 60);
        assert_eq!(
            plan_for(&p1080_60, DeviceModel::ChromecastGen3),
            Plan::DirectPlay
        );
        assert_eq!(
            plan_for(&p1080_60, DeviceModel::ChromecastGen1Gen2),
            transcode(&[Reason::Video])
        );
        let p720_60 = video(VideoCodec::H264, "Main", 31, 8, 1280, 720, 60);
        assert_eq!(
            plan_for(&p720_60, DeviceModel::ChromecastGen1Gen2),
            Plan::DirectPlay
        );
        // Portrait 1080p plays where landscape 1080p plays.
        let portrait = video(VideoCodec::H264, "High", 42, 8, 1080, 1920, 60);
        assert_eq!(
            plan_for(&portrait, DeviceModel::ChromecastGen3),
            Plan::DirectPlay
        );
        let hi10 = video(VideoCodec::H264, "High 10", 41, 10, 1920, 1080, 24);
        assert_eq!(
            plan_for(&hi10, DeviceModel::GoogleTvStreamer),
            transcode(&[Reason::Video])
        );
        // No container is documented for AV1, so it is transcoded everywhere.
        let av1 = video(VideoCodec::Av1, "Main", 51, 10, 3840, 2160, 60);
        assert_eq!(
            plan_for(&av1, DeviceModel::GoogleTvStreamer),
            transcode(&[Reason::Video])
        );
        assert_eq!(
            plan_for(&av1, DeviceModel::ChromecastWithGoogleTv),
            transcode(&[Reason::Video])
        );
    }

    #[test]
    fn ut_med_002_container_and_audio() {
        let mut p = video(VideoCodec::H264, "High", 41, 8, 1920, 1080, 24);
        p.container = Container::Matroska;
        p.audio = Some(AudioCodec::Ac3);
        assert_eq!(
            plan_for(&p, DeviceModel::ChromecastUltra),
            transcode(&[Reason::Container, Reason::Audio])
        );
        let mut ts = video(VideoCodec::Hevc, "Main", 51, 8, 1920, 1080, 24);
        ts.container = Container::Mp2t;
        assert_eq!(
            plan_for(&ts, DeviceModel::ChromecastUltra),
            transcode(&[Reason::Container])
        );
        let mp3 = Probe {
            container: Container::Mp3,
            video: None,
            audio: Some(AudioCodec::Mp3),
            subtitles: vec![],
            bitrate: None,
            duration: None,
        };
        assert_eq!(
            plan_for(&mp3, DeviceModel::ChromecastGen1Gen2),
            Plan::DirectPlay
        );
    }

    #[test]
    fn ut_med_002_container_codec_pairs() {
        let caps = DeviceModel::ChromecastUltra.capabilities();
        let none = DeviceLimit::default();
        let mut mp4_vorbis = video(VideoCodec::H264, "High", 41, 8, 1920, 1080, 24);
        mp4_vorbis.audio = Some(AudioCodec::Vorbis);
        let mut webm_h264 = video(VideoCodec::H264, "High", 41, 8, 1920, 1080, 24);
        webm_h264.container = Container::WebM;
        webm_h264.audio = Some(AudioCodec::Vorbis);
        let mut ts_opus = video(VideoCodec::H264, "High", 41, 8, 1920, 1080, 24);
        ts_opus.container = Container::Mp2t;
        ts_opus.audio = Some(AudioCodec::Opus);
        for p in [&mp4_vorbis, &webm_h264, &ts_opus] {
            assert_ne!(plan(p, &caps, &none, false), Plan::DirectPlay, "{p:?}");
        }
        // Remux is enough: both codecs play, only the pair is wrong.
        assert_eq!(
            plan(&mp4_vorbis, &caps, &none, false),
            transcode(&[Reason::Container])
        );
        // Pairs from the page play direct.
        let mut webm_vp9 = video(VideoCodec::Vp9, "Profile 0", 41, 8, 1920, 1080, 24);
        webm_vp9.container = Container::WebM;
        webm_vp9.audio = Some(AudioCodec::Vorbis);
        assert_eq!(plan(&webm_vp9, &caps, &none, false), Plan::DirectPlay);
        let mp4_hevc = video(VideoCodec::Hevc, "Main", 51, 8, 1920, 1080, 24);
        assert_eq!(plan(&mp4_hevc, &caps, &none, false), Plan::DirectPlay);
    }

    #[test]
    fn ut_med_002_undocumented_audio_is_not_direct() {
        let audio_only = |container, codec| Probe {
            container,
            video: None,
            audio: Some(codec),
            subtitles: vec![],
            bitrate: None,
            duration: None,
        };
        let caps = DeviceModel::ChromecastWithGoogleTv.capabilities();
        let none = DeviceLimit::default();
        for (c, a, why) in [
            (
                Container::Flac,
                AudioCodec::Flac,
                vec![Reason::Container, Reason::Audio],
            ),
            (
                Container::Wav,
                AudioCodec::Pcm,
                vec![Reason::Container, Reason::Audio],
            ),
            (Container::WebM, AudioCodec::Opus, vec![Reason::Audio]),
            (Container::Ogg, AudioCodec::Vorbis, vec![Reason::Container]),
        ] {
            assert_eq!(
                plan(&audio_only(c, a), &caps, &none, false),
                transcode(&why)
            );
        }
        for (c, a) in [
            (Container::Mp3, AudioCodec::Mp3),
            (Container::Mp4, AudioCodec::Aac),
            (Container::WebM, AudioCodec::Vorbis),
        ] {
            assert_eq!(
                plan(&audio_only(c, a), &caps, &none, false),
                Plan::DirectPlay
            );
        }
    }

    #[test]
    fn ut_med_002_fcast_runtime_capabilities() {
        let caps = Capabilities {
            video: vec![v(VideoCodec::Hevc, &[], None, 10, K4_60)],
            video_pairs: vec![(Container::Matroska, VideoCodec::Hevc)],
            audio_pairs: vec![(Container::Matroska, AudioCodec::Ac3)],
        };
        let mut p = video(VideoCodec::Hevc, "Rext", 61, 10, 3840, 2160, 60);
        p.container = Container::Matroska;
        p.audio = Some(AudioCodec::Ac3);
        assert_eq!(
            plan(&p, &caps, &DeviceLimit::default(), false),
            Plan::DirectPlay
        );
    }

    #[test]
    fn ut_med_013_device_limit_forces_transcode() {
        let p = video(VideoCodec::Hevc, "Main", 51, 8, 3840, 2160, 30);
        let limit = DeviceLimit {
            max_height: Some(1080),
            max_bitrate: Some(5_000_000),
        };
        let caps = DeviceModel::ChromecastUltra.capabilities();
        assert_eq!(
            plan(&p, &caps, &limit, false),
            transcode(&[Reason::ResolutionLimit, Reason::BitrateLimit])
        );
        let loose = DeviceLimit {
            max_height: Some(2160),
            max_bitrate: None,
        };
        assert_eq!(plan(&p, &caps, &loose, false), Plan::DirectPlay);
    }

    fn output_for(p: &Probe, m: DeviceModel, limit: &DeviceLimit) -> Output {
        let caps = m.capabilities();
        match plan(p, &caps, limit, false) {
            Plan::Transcode { reasons } => output(p, &caps, limit, &reasons),
            Plan::DirectPlay => Output {
                copy_video: true,
                copy_audio: true,
                size: None,
                fps: None,
                video_bitrate: 0,
            },
        }
    }

    #[test]
    fn ut_med_010_output_in_the_h264_limits_of_the_device() {
        let none = DeviceLimit::default();
        let mut p = video(VideoCodec::Hevc, "Main 10", 51, 10, 3840, 2160, 24);
        p.container = Container::Matroska;
        p.audio = Some(AudioCodec::Ac3);
        let o = output_for(&p, DeviceModel::ChromecastGen3, &none);
        assert_eq!(
            o,
            Output {
                copy_video: false,
                copy_audio: false,
                size: Some((1920, 1080)),
                fps: None,
                video_bitrate: 8_000_000,
            }
        );
        // Gen 1 and 2: the largest H.264 mode is 1080p30.
        p.video = video(VideoCodec::Hevc, "Main 10", 51, 10, 2160, 3840, 60).video;
        let o = output_for(&p, DeviceModel::ChromecastGen1Gen2, &none);
        assert_eq!((o.size, o.fps), (Some((1080, 1920)), Some(30)));
        // A remux: H.264 plays, only the container and the audio are wrong.
        let mut mkv = video(VideoCodec::H264, "High", 41, 8, 1920, 1080, 24);
        mkv.container = Container::Matroska;
        let o = output_for(&mkv, DeviceModel::ChromecastGen3, &none);
        assert!(o.copy_video && o.copy_audio && o.size.is_none(), "{o:?}");
        mkv.audio = Some(AudioCodec::Flac);
        assert!(!output_for(&mkv, DeviceModel::ChromecastGen3, &none).copy_audio);
        // An odd size that needs no scale becomes even.
        let odd = video(VideoCodec::Other, "", 0, 8, 1001, 701, 25);
        let o = output_for(&odd, DeviceModel::ChromecastGen3, &none);
        assert_eq!((o.copy_video, o.size), (false, Some((1000, 700))));
    }

    #[test]
    fn ut_med_013_limit_scales_the_output() {
        let p = video(VideoCodec::H264, "High", 51, 8, 3840, 2160, 30);
        let limit = DeviceLimit {
            max_height: Some(1080),
            max_bitrate: Some(5_000_000),
        };
        let o = output_for(&p, DeviceModel::GoogleTvStreamer, &limit);
        assert_eq!(
            (o.copy_video, o.size, o.video_bitrate),
            (false, Some((1920, 1080)), 5_000_000 - AUDIO_BITRATE)
        );
        // An odd size stays even after the scale.
        let mut odd = video(VideoCodec::H264, "High", 51, 8, 1001, 701, 30);
        odd.bitrate = None;
        let small = DeviceLimit {
            max_height: Some(350),
            max_bitrate: Some(1),
        };
        let o = output_for(&odd, DeviceModel::ChromecastGen3, &small);
        assert_eq!((o.size, o.video_bitrate), (Some((500, 350)), 500_000));
    }

    #[test]
    fn ut_med_022_burn_in_picture_subtitles() {
        let mut p = video(VideoCodec::H264, "High", 41, 8, 1920, 1080, 24);
        let sub = |index, kind| Subtitle {
            index,
            kind,
            language: None,
            title: None,
        };
        p.subtitles = vec![sub(0, SubtitleKind::Text), sub(2, SubtitleKind::Picture)];
        assert_eq!(burn_in_stream(&p), Some(2));
        let caps = DeviceModel::ChromecastGen3.capabilities();
        let none = DeviceLimit::default();
        assert_eq!(plan(&p, &caps, &none, true), transcode(&[Reason::BurnIn]));
        assert_eq!(plan(&p, &caps, &none, false), Plan::DirectPlay);
        p.subtitles = vec![sub(0, SubtitleKind::Text)];
        assert_eq!(burn_in_stream(&p), None);
        assert_eq!(plan(&p, &caps, &none, true), Plan::DirectPlay);
    }

    #[test]
    fn ut_med_030_images() {
        use ImagePlan::{ConvertToJpeg, Direct};
        for f in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
            assert_eq!(plan_image(f, false, false), Direct);
            assert_eq!(plan_image(f, true, false), ConvertToJpeg, "{f:?}");
            assert_eq!(plan_image(f, false, true), ConvertToJpeg, "{f:?}");
        }
        assert_eq!(plan_image(ImageFormat::Gif, false, true), Direct);
        for f in [ImageFormat::Heic, ImageFormat::Avif, ImageFormat::Tiff] {
            assert_eq!(plan_image(f, false, false), ConvertToJpeg);
        }
        let ultra = DeviceModel::ChromecastUltra.capabilities();
        assert_eq!(image_box(&ultra), (3840, 2160));
        assert_eq!(
            image_box(&DeviceModel::ChromecastGen3.capabilities()),
            (1920, 1080)
        );
    }
}
