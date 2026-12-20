//! Turns a queue item into something a receiver can fetch (ARCHITECTURE.md §3.7).
//!
//! ponytail: release 1 has one source, the local HTTP server. It serves a file or the HLS folder of a transcode. The
//! `ContentSource` trait of §3.7 comes with the second source (Companion, REQ-CST-011).

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sjurygg_core::plan::{self, ImageFormat, ImagePlan, Plan, Reason, Subtitle};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::http::{HttpItem, HttpSession};
use crate::image;
use crate::planner;
use crate::sessions::SessionConfig;
use crate::subs;
use crate::transcode::{self, Hls};

/// The MIME type of a file that every Cast receiver plays as it is, by its name. Only for a machine without
/// ffprobe: the receiver decides if the codecs play.
/// ponytail: MP4, WebM and MP3, as in the container pairs of the capability tables. Read the caps when an FCast v4
/// receiver sends other containers.
fn direct_by_name(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        _ => return None,
    })
}

/// What the device gets for one item.
pub struct Prepared {
    pub item: HttpItem,
    pub mime: &'static str,
    /// The running transcode. The item URL is its playlist, which starts at the `start` of [`prepare`].
    pub hls: Option<Hls>,
    /// Seconds, from the probe.
    pub duration: Option<f64>,
    /// The item is an image (REQ-CST-022).
    pub image: bool,
    /// The text tracks that the user can select (REQ-MED-020).
    pub tracks: Vec<subs::Track>,
    /// The open media file and its demuxer, for an embedded text track.
    pub media: File,
    pub demuxer: Option<&'static str>,
}

/// Opens a queue item once (B1, B2, B5). `path` is the canonical path that the D-Bus layer checked. The file must
/// still be a regular file at that path, with no symbolic link on the way.
pub fn open_media(path: &Path) -> Result<File, String> {
    if !path.is_absolute() {
        return Err("the path is not absolute".into());
    }
    let file =
        crate::platform::open_item(path).map_err(|e| format!("could not open the file: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("could not read the file: {e}"))?;
    if !meta.is_file() {
        return Err("the item is not a regular file".into());
    }
    // A symbolic link in a folder part: the kernel's name of the open file differs from the checked path.
    let real =
        crate::platform::real_path(&file).map_err(|e| format!("could not read the file: {e}"))?;
    if real != path {
        return Err("the path of the item changed after the check".into());
    }
    Ok(file)
}

/// Why [`prepare`] failed. The text names the reason for the user (REQ-CST-004).
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    /// REQ-MED-014: the item needs `ffmpeg` or `ffprobe`, and it is not installed. The text says how to install it.
    #[error("{0}")]
    ToolMissing(String),
    /// REQ-ARC-007: the item needs `ffmpeg` or `ffprobe`, and the sandbox does not work. The text is the reason.
    #[error("{0}")]
    NoSandbox(String),
    #[error("{0}")]
    Text(String),
}

impl From<String> for PrepareError {
    fn from(t: String) -> Self {
        Self::Text(t)
    }
}

/// Why an item cannot be planned.
enum Fail {
    /// REQ-MED-014: ffprobe is missing. A file that the receiver plays as it is still plays.
    NoFfprobe,
    /// REQ-ARC-007: the sandbox does not work, so ffprobe does not run. As [`Fail::NoFfprobe`], with the reason.
    NoSandbox(String),
    Error(PrepareError),
}

impl From<transcode::TranscodeError> for Fail {
    fn from(e: transcode::TranscodeError) -> Self {
        use transcode::TranscodeError as T;
        Self::Error(match e {
            T::NoFfmpeg | T::NoFfprobe => PrepareError::ToolMissing(e.to_string()),
            T::NoSandbox(why) => PrepareError::NoSandbox(why),
            e => PrepareError::Text(e.to_string()),
        })
    }
}

impl From<String> for Fail {
    fn from(t: String) -> Self {
        Self::Error(PrepareError::Text(t))
    }
}

impl From<planner::ProbeError> for Fail {
    fn from(e: planner::ProbeError) -> Self {
        match e {
            planner::ProbeError::Missing => Self::NoFfprobe,
            planner::ProbeError::NoSandbox(why) => Self::NoSandbox(why),
            e => Self::from(e.to_string()),
        }
    }
}

/// What an item becomes before it is published: the file as it is, an HLS transcode or a converted image.
#[derive(Default)]
struct Planned {
    mime: &'static str,
    hls: Option<Hls>,
    converted: Option<File>,
    duration: Option<f64>,
    subtitles: Vec<Subtitle>,
    demuxer: Option<&'static str>,
}

/// An opened and planned item that is not published yet.
pub struct Ready {
    file: File,
    format: Option<ImageFormat>,
    planned: Planned,
}

/// Opens, probes and converts the next item before its turn, when it is an image. The device cannot fetch it: only
/// [`prepare`] publishes it. `None` for another item and for an error: [`prepare`] then does all the work at the
/// turn of the item, and reports the error.
pub async fn ahead(path: &Path, cfg: &SessionConfig) -> Option<Ready> {
    let file = open_media(path).ok()?;
    image::sniff(&file)?;
    ready(path, file, cfg, 0.0).await.ok()
}

/// Opens the file, probes it (REQ-MED-001), plans it for the device (REQ-MED-002, REQ-MED-030) and publishes it on
/// HTTP: the file, the HLS output of a transcode from `start` seconds on (REQ-MED-010, REQ-MED-011), or a converted
/// image. `ahead` is the result of [`ahead`] for the same path. The error text names the reason for the user
/// (REQ-CST-004).
pub async fn prepare(
    path: &Path,
    http: &HttpSession,
    cfg: &SessionConfig,
    start: f64,
    ahead: Option<Ready>,
) -> Result<Prepared, PrepareError> {
    let Ready {
        file,
        format,
        planned: mut p,
    } = match ahead {
        Some(r) => r,
        None => ready(path, open_media(path)?, cfg, start).await?,
    };
    let media = file
        .try_clone()
        .map_err(|e| format!("could not read the file: {e}"))?;
    // The side-car search reads the folder: not on a runtime thread.
    let tracks = match format {
        Some(_) => Vec::new(),
        None => {
            let (path, embedded) = (path.to_owned(), std::mem::take(&mut p.subtitles));
            tokio::task::spawn_blocking(move || subs::list(&path, &embedded))
                .await
                .unwrap_or_default()
        }
    };
    let item = match (&p.hls, p.converted) {
        (Some(h), _) => http.publish_hls(h.dir(), h.vod()),
        (None, Some(image)) => http.publish(image, p.mime),
        (None, None) => http.publish(file, p.mime),
    }
    .map_err(|e| format!("could not publish the file: {e}"))?;
    Ok(Prepared {
        item,
        mime: p.mime,
        hls: p.hls,
        duration: p.duration,
        image: format.is_some(),
        tracks,
        media,
        demuxer: p.demuxer,
    })
}

/// A slideshow that is published (REQ-CST-023): one HLS stream for the first `count` of the pictures.
pub struct PreparedShow {
    pub item: HttpItem,
    pub hls: Hls,
    pub count: usize,
    /// The places in the show of the pictures that cannot be read, with the reason.
    pub failed: UnboundedReceiver<(usize, String)>,
}

/// The longest search for the pictures of a slideshow. After it, the pictures go one by one.
const LOOK_AHEAD: Duration = Duration::from_secs(10);

/// Makes one stream of the pictures at the start of `paths`, which are items in sequence in the queue, with `period`
/// seconds for each, and publishes it from `start` seconds on. `None` for fewer than two pictures, and without
/// `ffmpeg`, `ffprobe`, the sandbox or a period: [`prepare`] then sends the first picture alone, when the device can
/// show it as it is. An error has the number of the pictures.
pub async fn prepare_show(
    paths: Vec<PathBuf>,
    period: u32,
    http: &HttpSession,
    cfg: &SessionConfig,
    start: f64,
) -> Result<Option<PreparedShow>, (usize, PrepareError)> {
    if planner::find(&cfg.tools.ffprobe).is_none() {
        return Ok(None);
    }
    // 0 for a period of 0, which a settings file can have.
    let most = transcode::show_limit(period);
    let given = paths.len();
    // The files can be on a network share: not on a runtime thread, and with a limit.
    let look = tokio::task::spawn_blocking(move || {
        let first = paths.first().is_some_and(|p| is_picture(p, false));
        let more = |(i, p): &(usize, PathBuf)| *i == 0 || is_picture(p, true);
        let shown = paths.into_iter().take(if first { most } else { 0 });
        shown
            .enumerate()
            .take_while(more)
            .map(|(_, p)| p)
            .collect::<Vec<PathBuf>>()
    });
    let pictures = found(given, look).await?;
    let count = pictures.len();
    if count < 2 {
        return Ok(None);
    }
    let show = transcode::Show {
        pictures,
        period,
        transition: cfg.image_transition,
    };
    use transcode::TranscodeError as T;
    let (hls, failed) =
        match transcode::start_show(show, start, &cfg.caps, &cfg.limit, &cfg.tools).await {
            Ok(r) => r,
            Err(T::NoFfmpeg | T::NoFfprobe | T::NoSandbox(_)) => return Ok(None),
            Err(e) => return Err((count, PrepareError::Text(e.to_string()))),
        };
    let item = http.publish_hls(hls.dir(), hls.vod()).map_err(|e| {
        (
            count,
            format!("could not publish the slideshow: {e}").into(),
        )
    })?;
    Ok(Some(PreparedShow {
        item,
        hls,
        count,
        failed,
    }))
}

/// The pictures that the search `look` in `given` files found, or an error after [`LOOK_AHEAD`].
async fn found<E>(
    given: usize,
    look: impl Future<Output = Result<Vec<PathBuf>, E>>,
) -> Result<Vec<PathBuf>, (usize, PrepareError)> {
    match tokio::time::timeout(LOOK_AHEAD, look).await {
        Ok(Ok(pictures)) => Ok(pictures),
        // For all of them: each new search can leave one more blocked thread.
        _ => {
            let why = "a file does not open in time";
            Err((given, PrepareError::Text(why.to_owned())))
        }
    }
}

/// True for a picture by its first bytes. `by_name`: also for a file that sjurygg cannot open or does not know, with
/// the name of a picture. A damaged or deleted picture then does not end the stream.
fn is_picture(path: &Path, by_name: bool) -> bool {
    let known = open_media(path).is_ok_and(|f| image::sniff(&f).is_some());
    known
        || by_name
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| IMAGE_NAMES.contains(&e.to_ascii_lowercase().as_str()))
}

const IMAGE_NAMES: [&str; 11] = [
    "jpg", "jpeg", "jpe", "png", "webp", "gif", "tif", "tiff", "heic", "heif", "avif",
];

/// The part of [`prepare`] before the publication.
async fn ready(
    path: &Path,
    file: File,
    cfg: &SessionConfig,
    start: f64,
) -> Result<Ready, PrepareError> {
    let format = image::sniff(&file);
    let planned = match format {
        Some(f) => plan_image(&file, f, cfg).await,
        None => plan_media(&file, cfg, start).await,
    };
    let planned = match planned {
        Ok(p) => p,
        Err(Fail::Error(e)) => return Err(e),
        Err(f @ (Fail::NoFfprobe | Fail::NoSandbox(_))) => {
            let mime = match format {
                Some(f) => image::direct_mime(f),
                None => direct_by_name(path),
            };
            match (mime, f) {
                (Some(mime), _) => Planned {
                    mime,
                    ..Planned::default()
                },
                (None, Fail::NoSandbox(why)) => return Err(PrepareError::NoSandbox(why)),
                (None, _) => {
                    let e = cfg.tools.no_ffprobe().await.to_string();
                    return Err(PrepareError::ToolMissing(e));
                }
            }
        }
    };
    Ok(Ready {
        file,
        format,
        planned,
    })
}

/// A video or audio file: direct play or a transcode.
async fn plan_media(file: &File, cfg: &SessionConfig, start: f64) -> Result<Planned, Fail> {
    let probe = planner::probe(file, &cfg.tools.ffprobe).await?;
    let base = Planned {
        duration: probe.duration,
        subtitles: probe.subtitles.clone(),
        demuxer: planner::demuxer(probe.container),
        ..Planned::default()
    };
    match plan::plan(&probe, &cfg.caps, &cfg.limit, cfg.burn_in) {
        Plan::DirectPlay => Ok(Planned {
            mime: planner::mime(&probe),
            ..base
        }),
        Plan::Transcode { reasons } => {
            let out = plan::output(&probe, &cfg.caps, &cfg.limit, &reasons);
            // REQ-MED-022: the picture subtitle goes into the video.
            let burn = reasons
                .contains(&Reason::BurnIn)
                .then(|| plan::burn_in_stream(&probe))
                .flatten();
            let hls = transcode::start(
                file,
                probe.container,
                &out,
                start,
                burn,
                // ffmpeg cuts only at video key frames, so the segments end with the video.
                probe.duration.map(|d| {
                    probe
                        .video
                        .as_ref()
                        .and_then(|v| v.duration)
                        .map_or(d, |v| v.min(d))
                }),
                &cfg.tools,
            )
            .await?;
            Ok(Planned {
                mime: "application/vnd.apple.mpegurl",
                hls: Some(hls),
                ..base
            })
        }
    }
}

/// REQ-MED-030: the image as it is, or a JPEG of it that fits in the screen. A GIF is not read. The others are
/// read with the limits of [`image`].
async fn plan_image(
    file: &File,
    format: ImageFormat,
    cfg: &SessionConfig,
) -> Result<Planned, Fail> {
    let size = file
        .metadata()
        .map_err(|e| format!("could not read the file: {e}"))?
        .len();
    if size > image::MAX_BYTES {
        return Err(Fail::from(image::TOO_MANY_BYTES.to_owned()));
    }
    let direct = image::direct_mime(format).map(|mime| Planned {
        mime,
        ..Planned::default()
    });
    let probe = match format {
        ImageFormat::Gif => None,
        _ => match image::probe(file, format, &cfg.tools.ffprobe).await {
            Ok(p) => Some(p),
            Err(e @ (planner::ProbeError::Missing | planner::ProbeError::NoSandbox(_))) => {
                return Err(e.into());
            }
            // The receiver can know a variant that ffprobe does not.
            Err(_) if matches!(format, ImageFormat::Png | ImageFormat::WebP) => None,
            Err(e) => return Err(e.into()),
        },
    };
    let screen = plan::image_box(&cfg.caps);
    let oriented = probe.as_ref().is_some_and(|p| p.oriented);
    // The size is 0 for an animated WebP, which ffmpeg does not read, and for a picture over MAX_PIXELS.
    let too_large = probe.as_ref().is_some_and(|p| {
        (1..=planner::MAX_PIXELS).contains(&p.pixels)
            && (p.size.0 > screen.0.into() || p.size.1 > screen.1.into())
    });
    let plan = plan::plan_image(format, oriented, too_large);
    let direct = match direct {
        Some(p) if plan == ImagePlan::Direct => return Ok(p),
        d => d.filter(|_| !oriented),
    };
    let Some(probe) = probe.filter(|p| (1..=planner::MAX_PIXELS).contains(&p.pixels)) else {
        return Err(Fail::from(planner::ProbeError::TooLarge.to_string()));
    };
    let converted = match image::convert(file, format, &probe, screen, &cfg.tools.ffmpeg).await {
        Ok(f) => f,
        Err(e) => match direct {
            // Only the size is wrong: the receiver still gets the picture, and it can be slow.
            Some(p) => {
                let e = crate::sessions::no_paths(&e.to_string());
                tracing::info!("a large picture goes to the device as it is: {e}");
                return Ok(p);
            }
            _ => return Err(e.into()),
        },
    };
    Ok(Planned {
        mime: "image/jpeg",
        converted: Some(converted),
        ..Planned::default()
    })
}

// Unix links. Windows: sjurygg-win tests `open_checked` with links.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io;

    fn err(e: String) -> io::Error {
        io::Error::other(e)
    }

    #[test]
    fn b1_open_media_takes_a_regular_file_only() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let dir = dir.path().canonicalize()?;
        let file = dir.join("a.mp4");
        std::fs::write(&file, b"x")?;
        open_media(&file).map_err(err)?;
        assert!(open_media(Path::new("a.mp4")).is_err());

        let link = dir.join("link.mp4");
        std::os::unix::fs::symlink(&file, &link)?;
        let e = open_media(&link).err().unwrap_or_default();
        assert!(e.contains("could not open"), "{e}");

        std::fs::create_dir(dir.join("real"))?;
        std::fs::write(dir.join("real/b.mp4"), b"x")?;
        std::os::unix::fs::symlink(dir.join("real"), dir.join("sub"))?;
        let e = open_media(&dir.join("sub/b.mp4")).err().unwrap_or_default();
        assert!(e.contains("changed after the check"), "{e}");

        assert!(open_media(&dir).is_err(), "a folder");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn ut_cst_023_hung_search_gives_up_for_all_files() {
        let begin = tokio::time::Instant::now();
        let hung = found::<()>(3, std::future::pending()).await;
        assert!(matches!(hung, Err((3, PrepareError::Text(_)))));
        assert_eq!(begin.elapsed().as_secs(), LOOK_AHEAD.as_secs());

        let two = vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")];
        let ok = found::<()>(3, std::future::ready(Ok(two.clone()))).await;
        assert!(matches!(ok, Ok(p) if p == two));
    }
}
