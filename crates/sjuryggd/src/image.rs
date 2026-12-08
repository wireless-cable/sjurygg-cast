//! Images in the queue (REQ-MED-030). The image file is untrusted input (trust boundary B5): `ffprobe` and `ffmpeg`
//! read the file that `sources` opened, with the input options of [`planner::input_args`] and a fixed demuxer. They
//! never open the path again.

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use sjurygg_core::plan::ImageFormat;

use crate::planner::{self, INPUT, MAX_PIXELS, ProbeError};
use crate::transcode::TranscodeError;

/// Time limit for one `ffmpeg` run on an image.
const TIMEOUT: Duration = Duration::from_secs(30);
/// A larger image file is refused before the probe.
pub const MAX_BYTES: u64 = 1 << 30;

/// The image format from the first bytes of the open file, or `None` for a file that is not an image of
/// REQ-MED-030. It reads with `pread`, so the file offset does not move.
pub fn sniff(file: &File) -> Option<ImageFormat> {
    let mut b = [0u8; 64];
    let n = crate::platform::read_at(file, &mut b, 0).ok()?;
    let all = &b[..n];
    Some(match all {
        [0xff, 0xd8, 0xff, ..] => ImageFormat::Jpeg,
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, ..] => ImageFormat::Png,
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => ImageFormat::Gif,
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => ImageFormat::WebP,
        [b'I', b'I', 0x2a, 0x00, ..] | [b'M', b'M', 0x00, 0x2a, ..] => ImageFormat::Tiff,
        // ISO BMFF: the major brand of the `ftyp` box, and for the general HEIF brands the compatible brands.
        [s0, s1, s2, s3, b'f', b't', b'y', b'p', m0, m1, m2, m3, ..] => match &[*m0, *m1, *m2, *m3]
        {
            b"avif" | b"avis" => ImageFormat::Avif,
            b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" => ImageFormat::Heic,
            b"mif1" | b"msf1" => {
                let size = usize::try_from(u32::from_be_bytes([*s0, *s1, *s2, *s3])).ok()?;
                let compatible = all.get(16..size.min(all.len())).unwrap_or_default();
                if compatible
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|c| c == b"avif" || c == b"avis")
                {
                    ImageFormat::Avif
                } else {
                    ImageFormat::Heic
                }
            }
            _ => return None,
        },
        _ => return None,
    })
}

/// The MIME type of an image that can go as it is: JPEG, PNG, GIF and WebP.
pub fn direct_mime(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Gif => Some("image/gif"),
        ImageFormat::WebP => Some("image/webp"),
        ImageFormat::Tiff | ImageFormat::Heic | ImageFormat::Avif => None,
    }
}

/// The fixed demuxer of a format that sjurygg reads, one of [`planner::DEMUXERS`]. HEIF and AVIF are ISO BMFF:
/// `mov` reads them. PNG, GIF and WebP go as they are: sjurygg does not read them.
/// ponytail: an EXIF orientation in a PNG, GIF or WebP is not read. Add `png_pipe` and `webp_pipe` when one shows up.
fn demuxer(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Jpeg => Some("jpeg_pipe"),
        ImageFormat::Tiff => Some("tiff_pipe"),
        ImageFormat::Heic | ImageFormat::Avif => Some("mov"),
        ImageFormat::Png | ImageFormat::Gif | ImageFormat::WebP => None,
    }
}

/// What `ffprobe` found in an image.
#[derive(Debug, PartialEq, Eq)]
pub struct ImageProbe {
    /// The pixels of the largest picture or tile grid, as the file declares them. 0 when a picture has no size.
    pub pixels: u64,
    /// The number of streams: one for each picture or tile.
    pub streams: u64,
    /// The first picture has a display matrix that is not "normal" (EXIF orientation 2 to 8).
    pub oriented: bool,
    /// The image is a HEIF tile grid: ffmpeg puts it together from a stream group.
    pub grid: bool,
}

/// Runs `ffprobe` on the open image file. Only a JPEG is decoded, for its EXIF orientation, with the limit of
/// [`MAX_PIXELS`]. For the other formats, `-skip_frame all` decodes nothing (a tile grid has one decoder
/// for each tile): the sizes are the declared ones. [`convert`] makes the decoder check the real sizes.
pub async fn probe(
    file: &File,
    format: ImageFormat,
    ffprobe: &Path,
) -> Result<ImageProbe, ProbeError> {
    let demuxer = demuxer(format).ok_or(ProbeError::Failed)?;
    let mut args = planner::input_args(Some(demuxer), MAX_PIXELS);
    let mut entries =
        "stream=width,height:stream_group_component=coded_width,coded_height".to_owned();
    if format == ImageFormat::Jpeg {
        args.extend(["-read_intervals", "%+#1"].map(Into::into));
        entries.push_str(":frame_side_data=displaymatrix");
    } else {
        args.extend(["-skip_frame", "all"].map(Into::into));
    }
    args.extend(["-print_format", "json", "-show_entries", &entries].map(Into::into));
    parse(&planner::run_ffprobe(file, ffprobe, &args).await?)
}

/// Parses the JSON of [`probe`].
pub fn parse(json: &str) -> Result<ImageProbe, ProbeError> {
    let v: Value = serde_json::from_str(json).map_err(|e| ProbeError::Parse(e.to_string()))?;
    let list = |v: &Value, key: &str| v[key].as_array().cloned().unwrap_or_default();
    let size =
        |v: &Value, w: &str, h: &str| v[w].as_u64().unwrap_or(0) * v[h].as_u64().unwrap_or(0);
    let streams = list(&v, "streams");
    let mut sizes: Vec<u64> = streams.iter().map(|s| size(s, "width", "height")).collect();
    let groups = list(&v, "stream_groups");
    for g in &groups {
        for c in list(g, "components") {
            sizes.push(size(&c, "coded_width", "coded_height"));
        }
    }
    let pixels = if sizes.contains(&0) {
        0
    } else {
        sizes.into_iter().max().unwrap_or(0)
    };
    let oriented = list(&v, "frames")
        .first()
        .map(|f| list(f, "side_data_list"))
        .unwrap_or_default()
        .iter()
        .filter_map(|d| d["displaymatrix"].as_str())
        .any(|m| !is_identity(m));
    Ok(ImageProbe {
        pixels,
        streams: streams.len() as u64,
        oriented,
        grid: !groups.is_empty(),
    })
}

/// True for the display matrix of "no turn, no mirror". ffprobe prints it as three rows `0000000n: a b c`.
fn is_identity(matrix: &str) -> bool {
    let n: Vec<&str> = matrix
        .split_whitespace()
        .filter(|t| !t.ends_with(':'))
        .collect();
    n == ["65536", "0", "0", "0", "65536", "0", "0", "0", "1073741824"]
}

/// Converts the open image file to one JPEG that fits in the landscape box `(long, short)` and is never made
/// larger. ffmpeg turns the picture by its display matrix (EXIF orientation, HEIF `irot` and `imir`) and writes no
/// EXIF. The JPEG is an unnamed file in `$XDG_RUNTIME_DIR` (`O_TMPFILE`, mode 0600): it has no path, and it goes
/// when the last handle closes. `probe` comes from [`probe`]; the caller refuses a `pixels` of 0 or more than
/// [`MAX_PIXELS`].
///
/// A tile grid has one decoder for each tile, and the declared sizes can be false. Each decoder gets
/// `MAX_PIXELS / streams` on the real bitstream, so all tiles together stay in [`MAX_PIXELS`]. One thread: ffmpeg
/// makes threads for each decoder.
pub async fn convert(
    file: &File,
    format: ImageFormat,
    probe: &ImageProbe,
    (long, short): (u32, u32),
    ffmpeg: &Path,
) -> Result<File, TranscodeError> {
    let demuxer = demuxer(format).ok_or(TranscodeError::Unsupported)?;
    // The screen is landscape: a portrait image fits in the short side too. The scale comes after the turn. A tile
    // grid is a filter graph of its own (`0:g:0`): `-vf` cannot follow it.
    let input = if probe.grid { "0:g:0" } else { "0:v:0" };
    let fit = format!(
        "[{input}]scale=w='min(iw,{long})':h='min(ih,{short})':force_original_aspect_ratio=decrease"
    );
    let mut args: Vec<String> = ["-threads", "1", "-filter_complex_threads", "1"]
        .map(Into::into)
        .into();
    args.extend(planner::input_args(
        Some(demuxer),
        MAX_PIXELS / probe.streams.max(1),
    ));
    args.extend(
        [
            "-i",
            INPUT,
            "-filter_complex",
            &fit,
            "-frames:v",
            "1",
            "-an",
            "-sn",
            "-dn",
            "-q:v",
            "3",
            "-f",
            "mjpeg",
            "pipe:1",
        ]
        .map(Into::into),
    );
    planner::run_ffmpeg_to_file(file, ffmpeg, planner::Job::Image, &args, TIMEOUT).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ut_med_030_sniff() -> std::io::Result<()> {
        let cases: [(&[u8], Option<ImageFormat>); 12] = [
            (b"\xff\xd8\xff\xe0\0\x10JFIF\0", Some(ImageFormat::Jpeg)),
            (b"\x89PNG\r\n\x1a\n\0\0\0\x0d", Some(ImageFormat::Png)),
            (b"GIF89a\x01\0\x01\0\0\0", Some(ImageFormat::Gif)),
            (b"RIFF\x10\0\0\0WEBP", Some(ImageFormat::WebP)),
            (b"II*\0\x08\0\0\0\0\0\0\0", Some(ImageFormat::Tiff)),
            (b"\0\0\0\x18ftypheic", Some(ImageFormat::Heic)),
            (b"\0\0\0\x1cftypavif", Some(ImageFormat::Avif)),
            (
                b"\0\0\0\x18ftypmif1\0\0\0\0mif1avif",
                Some(ImageFormat::Avif),
            ),
            (
                b"\0\0\0\x18ftypmif1\0\0\0\0mif1heic",
                Some(ImageFormat::Heic),
            ),
            (b"\0\0\0\x18ftypisom", None),
            (b"RIFF\x10\0\0\0AVI ", None),
            (b"\xff\xd8", None),
        ];
        let dir = tempfile::tempdir()?;
        for (bytes, want) in cases {
            let p = dir.path().join("f");
            std::fs::write(&p, bytes)?;
            assert_eq!(sniff(&File::open(&p)?), want, "{bytes:?}");
        }
        Ok(())
    }

    /// B5: each image demuxer is one of DEMUXERS.
    #[test]
    fn b5_image_demuxers_are_known() {
        let list: Vec<&str> = planner::DEMUXERS.split(',').collect();
        for f in [
            ImageFormat::Jpeg,
            ImageFormat::Tiff,
            ImageFormat::Heic,
            ImageFormat::Avif,
        ] {
            assert!(demuxer(f).is_some_and(|d| list.contains(&d)), "{f:?}");
        }
    }

    #[test]
    fn ut_med_030_parse_probe() -> Result<(), ProbeError> {
        let m = |a: &str| {
            format!(
                r#"{{"frames":[{{"side_data_list":[{{"displaymatrix":"\n00000000: {a}\n"}}]}}],"#
            )
        };
        // EXIF orientation 1 and 6, as ffprobe 8.1.3 prints them.
        let normal = m(r"65536 0 0\n00000001: 0 65536 0\n00000002: 0 0 1073741824");
        let turned = m(r"0 65536 0\n00000001: -65536 0 0\n00000002: 0 0 1073741824");
        let streams = r#""streams":[{"width":300,"height":200}]}"#;
        assert_eq!(
            parse(&format!("{normal}{streams}"))?,
            ImageProbe {
                pixels: 60_000,
                streams: 1,
                oriented: false,
                grid: false,
            }
        );
        assert!(parse(&format!("{turned}{streams}"))?.oriented);
        // A tile grid: the canvas counts, not the tile.
        let grid = r#"{"stream_groups":[{"components":[{"coded_width":1536,"coded_height":1024}]}],
            "streams":[{"width":512,"height":512},{"width":512,"height":512}]}"#;
        let g = parse(grid)?;
        assert_eq!((g.pixels, g.streams, g.grid), (1536 * 1024, 2, true));
        // Over -max_pixels, ffprobe gives the size 0.
        let bomb = r#"{"streams":[{"width":0,"height":0}]}"#;
        assert_eq!(parse(bomb)?.pixels, 0);
        assert_eq!(parse("{}")?.pixels, 0);
        Ok(())
    }
}
