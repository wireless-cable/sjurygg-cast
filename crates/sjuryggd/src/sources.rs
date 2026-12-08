//! Turns a queue item into something a receiver can fetch (ARCHITECTURE.md §3.7).
//!
//! ponytail: release 1 has one source, the local HTTP server. It serves a file or the HLS folder of a transcode. The
//! `ContentSource` trait of §3.7 comes with the second source (Companion, REQ-CST-011).

use std::fs::File;
use std::path::Path;

use sjurygg_core::plan::{self, ImageFormat, ImagePlan, Plan, Reason, Subtitle};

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

/// What an item becomes before it is published: the file as it is, an HLS transcode or a converted JPEG.
#[derive(Default)]
struct Planned {
    mime: &'static str,
    hls: Option<Hls>,
    jpeg: Option<File>,
    duration: Option<f64>,
    subtitles: Vec<Subtitle>,
    demuxer: Option<&'static str>,
}

/// Opens the file, probes it (REQ-MED-001), plans it for the device (REQ-MED-002, REQ-MED-030) and publishes it on
/// HTTP: the file, the HLS output of a transcode from `start` seconds on (REQ-MED-010, REQ-MED-011), or a converted
/// image. The error text names the reason for the user (REQ-CST-004).
pub async fn prepare(
    path: &Path,
    http: &HttpSession,
    cfg: &SessionConfig,
    start: f64,
) -> Result<Prepared, PrepareError> {
    let file = open_media(path)?;
    let format = image::sniff(&file);
    let planned = match format {
        Some(f) => plan_image(&file, f, cfg).await,
        None => plan_media(&file, cfg, start).await,
    };
    let mut p = match planned {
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
    let item = match (&p.hls, p.jpeg) {
        (Some(h), _) => http.publish_hls(h.dir(), h.vod()),
        (None, Some(jpeg)) => http.publish(jpeg, p.mime),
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

/// REQ-MED-030: the image as it is, or a JPEG of it. Only a JPEG, TIFF, HEIF or AVIF is read, with the limits of
/// [`image`].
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
        return Err(Fail::from("the image file is larger than 1 GiB".to_owned()));
    }
    let probe = match format {
        ImageFormat::Png | ImageFormat::Gif | ImageFormat::WebP => None,
        _ => Some(image::probe(file, format, &cfg.tools.ffprobe).await?),
    };
    let oriented = probe.as_ref().is_some_and(|p| p.oriented);
    match (
        plan::plan_image(format, oriented),
        image::direct_mime(format),
    ) {
        (ImagePlan::Direct, Some(mime)) => Ok(Planned {
            mime,
            ..Planned::default()
        }),
        _ => {
            let Some(probe) = probe.filter(|p| (1..=planner::MAX_PIXELS).contains(&p.pixels))
            else {
                return Err(Fail::from(planner::ProbeError::TooLarge.to_string()));
            };
            let jpeg = image::convert(
                file,
                format,
                &probe,
                plan::image_box(&cfg.caps),
                &cfg.tools.ffmpeg,
            )
            .await?;
            Ok(Planned {
                mime: "image/jpeg",
                jpeg: Some(jpeg),
                ..Planned::default()
            })
        }
    }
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
}
