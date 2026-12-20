//! Images in the queue (REQ-MED-030). The image file is untrusted input (trust boundary B5): `ffprobe` and `ffmpeg`
//! read the file that `sources` opened, with the input options of [`planner::input_args`] and a fixed demuxer. They
//! never open the path again.

use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use sjurygg_core::plan::ImageFormat;

use crate::planner::{self, INPUT, MAX_PIXELS, ProbeError};
use crate::sources;
use crate::transcode::{Tools, TranscodeError};

/// Time limit for one `ffmpeg` run on an image.
const TIMEOUT: Duration = Duration::from_secs(30);
/// A larger image file is refused before the probe.
pub const MAX_BYTES: u64 = 1 << 30;
pub const TOO_MANY_BYTES: &str = "the image file is larger than 1 GiB";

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

/// The fixed demuxer of a format that sjurygg reads, one of [`planner::DEMUXERS`] or [`planner::IMAGE_DEMUXERS`]. HEIF
/// and AVIF are ISO BMFF: `mov` reads them.
/// ponytail: an EXIF orientation in a PNG or WebP is not read, and an animated PNG that is larger than the screen
/// becomes a still picture. Read the frame side data, and look for `acTL`, when one shows up.
fn demuxer(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "jpeg_pipe",
        ImageFormat::Tiff => "tiff_pipe",
        ImageFormat::Heic | ImageFormat::Avif => "mov",
        ImageFormat::Png => "png_pipe",
        ImageFormat::WebP => "webp_pipe",
        ImageFormat::Gif => "gif_pipe",
    }
}

/// What `ffprobe` found in an image.
#[derive(Debug, PartialEq, Eq)]
pub struct ImageProbe {
    /// The pixels of the largest picture or tile grid, as the file declares them. 0 when a picture has no size.
    pub pixels: u64,
    /// The largest width and the largest height of the streams. 0 as for `pixels`.
    pub size: (u64, u64),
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
    let mut args = planner::input_args(Some(demuxer(format)), MAX_PIXELS);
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
    let side = |key: &str| streams.iter().filter_map(|s| s[key].as_u64()).max();
    Ok(ImageProbe {
        pixels,
        size: (side("width").unwrap_or(0), side("height").unwrap_or(0)),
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

/// Converts the open image file to one JPEG that fits in the landscape box `(long, short)` and is never made larger.
/// ffmpeg turns the picture by its display matrix (EXIF orientation, HEIF `irot` and `imir`) and writes no EXIF. A
/// transparent area of a PNG or WebP becomes black. Never use the PNG encoder here: it copies the EXIF data of the
/// input, with a heap write out of bounds in ffmpeg before 7.1.6 and up to 8.1.2 (CVE-2026-66040). The result is an
/// unnamed file in `$XDG_RUNTIME_DIR` (`O_TMPFILE`, mode 0600): it has no path, and it goes when the last handle
/// closes. `probe` comes from [`probe`]; the caller refuses a `pixels` of 0 or more than
/// [`MAX_PIXELS`].
pub async fn convert(
    file: &File,
    format: ImageFormat,
    probe: &ImageProbe,
    (long, short): (u32, u32),
    ffmpeg: &Path,
) -> Result<File, TranscodeError> {
    // The screen is landscape: a portrait image fits in the short side too. A JPEG with 4:2:0 and the full range.
    // ffmpeg writes other sampling factors than most programs for 4:2:2 and 4:4:4 (1x2 for each plane of 4:4:4), and
    // FCast Receiver Desktop 3.0.4 then shows a black screen.
    let fit = format!(
        "scale=w='min(iw,{long})':h='min(ih,{short})':force_original_aspect_ratio=decrease:out_range=pc,\
         format=yuv420p"
    );
    let output = ["-color_range", "pc", "-q:v", "3", "-f", "mjpeg"];
    run(file, format, probe, &fit, &output, ffmpeg).await
}

/// Converts the open image file to one raw 4:2:0 frame of `w` × `h` for a slideshow (REQ-CST-023): the picture as
/// large as it fits, on black, in BT.709 with the limited range. Only the first picture of an animated GIF. The frame
/// has exactly `w * h * 3 / 2` bytes: another size is an error. `probe` as for [`convert`].
/// ponytail: a picture more than about 2000 times as wide as it is high has no lines left after the scale, and fails.
async fn to_frame(
    file: &File,
    format: ImageFormat,
    probe: &ImageProbe,
    (w, h): (u32, u32),
    ffmpeg: &Path,
) -> Result<Vec<u8>, TranscodeError> {
    // Raw video has no range and no matrix of its own. Without `out_range`, the black of a JPEG and the bars are 0.
    let fit = format!(
        "scale=w={w}:h={h}:force_original_aspect_ratio=decrease:force_divisible_by=2:out_color_matrix=bt709:\
         out_range=tv,format=yuv420p,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black"
    );
    let mut out = run(file, format, probe, &fit, &["-f", "rawvideo"], ffmpeg).await?;
    let size = u64::from(w) * u64::from(h) * 3 / 2;
    if out.metadata()?.len() != size {
        return Err(TranscodeError::Failed);
    }
    let mut frame = Vec::new();
    out.rewind()?;
    out.take(size).read_to_end(&mut frame)?;
    if frame.len() as u64 != size {
        return Err(TranscodeError::Failed);
    }
    Ok(frame)
}

/// The picture at `path` as a frame of `size` ([`to_frame`]). It opens the file with the checks of
/// [`sources::open_media`] and finds the format again from the open file. The error text is for the user.
pub async fn frame(path: &Path, size: (u32, u32), tools: &Tools) -> Result<Vec<u8>, String> {
    let p = path.to_owned();
    let (file, format) = tokio::task::spawn_blocking(move || open(&p))
        .await
        .map_err(|e| e.to_string())??;
    let probe = probe(&file, format, &tools.ffprobe)
        .await
        .map_err(|e| e.to_string())?;
    if !(1..=MAX_PIXELS).contains(&probe.pixels) {
        return Err(ProbeError::TooLarge.to_string());
    }
    to_frame(&file, format, &probe, size, &tools.ffmpeg)
        .await
        .map_err(|e| e.to_string())
}

/// Opens an image file of at most [`MAX_BYTES`] and finds its format.
fn open(path: &Path) -> Result<(File, ImageFormat), String> {
    let file = sources::open_media(path)?;
    let format = sniff(&file).ok_or("the file is not an image that sjurygg knows")?;
    let size = file
        .metadata()
        .map_err(|e| format!("could not read the file: {e}"))?
        .len();
    if size > MAX_BYTES {
        return Err(TOO_MANY_BYTES.into());
    }
    Ok((file, format))
}

/// Runs `ffmpeg` on the open image file: the first picture, turned by its display matrix, black where it is
/// transparent, then the filters `fit`, then `output` to an unnamed file.
///
/// A tile grid has one decoder for each tile, and the declared sizes can be false. Each decoder gets
/// `MAX_PIXELS / streams` on the real bitstream, so all tiles together stay in [`MAX_PIXELS`]. One thread: ffmpeg
/// makes threads for each decoder.
async fn run(
    file: &File,
    format: ImageFormat,
    probe: &ImageProbe,
    fit: &str,
    output: &[&str],
    ffmpeg: &Path,
) -> Result<File, TranscodeError> {
    // The filters come after the turn. A tile grid is a filter graph of its own (`0:g:0`): `-vf` cannot follow it.
    let input = if probe.grid { "0:g:0" } else { "0:v:0" };
    // Multiplied with the alpha, the hidden colour of a transparent pixel is black. `gbrap` is the format of
    // `premultiply`: another one costs one more copy of the picture.
    let black = match format {
        ImageFormat::Png | ImageFormat::WebP | ImageFormat::Gif => {
            "format=gbrap,premultiply=inplace=1,"
        }
        _ => "",
    };
    let graph = format!("[{input}]{black}{fit}");
    let mut args: Vec<String> = ["-threads", "1", "-filter_complex_threads", "1"]
        .map(Into::into)
        .into();
    args.extend(planner::input_args(
        Some(demuxer(format)),
        MAX_PIXELS / probe.streams.max(1),
    ));
    args.extend(
        [
            "-i",
            INPUT,
            "-filter_complex",
            &graph,
            "-frames:v",
            "1",
            "-an",
            "-sn",
            "-dn",
            // The encoder too: its threads for each CPU take address space from a large picture.
            "-threads",
            "1",
        ]
        .map(Into::into),
    );
    args.extend(output.iter().chain(&["pipe:1"]).map(|s| (*s).to_owned()));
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

    /// B5: each image demuxer is one of DEMUXERS or IMAGE_DEMUXERS.
    #[test]
    fn b5_image_demuxers_are_known() {
        let list: Vec<&str> = planner::DEMUXERS.split(',').collect();
        for f in [
            ImageFormat::Jpeg,
            ImageFormat::Tiff,
            ImageFormat::Heic,
            ImageFormat::Avif,
        ] {
            assert!(list.contains(&demuxer(f)), "{f:?}");
        }
        for f in [ImageFormat::Png, ImageFormat::WebP, ImageFormat::Gif] {
            let d = demuxer(f);
            assert!(planner::IMAGE_DEMUXERS.iter().any(|i| i.0 == d));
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
                size: (300, 200),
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

/// IT-CST-023: the frames of a slideshow from real files.
#[cfg(all(test, unix, feature = "it"))]
mod it {
    use std::io;

    use sjurygg_core::settings::Gpu;

    use super::*;
    use crate::sessions::it::image_file;

    const SIZE: (u32, u32) = (320, 180);
    const BLACK: [u8; 3] = [16, 128, 128];
    const RED: [u8; 3] = [63, 102, 240];

    async fn make(path: &Path) -> Result<Vec<u8>, String> {
        frame(path, SIZE, &Tools::new(Gpu::CpuOnly)).await
    }

    /// Y, U and V at `x`, `y` of a frame.
    fn at(f: &[u8], x: usize, y: usize) -> [u8; 3] {
        let (w, h) = (SIZE.0 as usize, SIZE.1 as usize);
        let c = w * h + (y / 2) * (w / 2) + x / 2;
        [f[y * w + x], f[c], f[c + w * h / 4]]
    }

    #[track_caller]
    fn near(got: [u8; 3], want: [u8; 3]) {
        let ok = got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 12);
        assert!(ok, "{got:?}, not {want:?}");
    }

    /// Each format fits in the frame, upright, with black at the sides. Black is 16 and white 235, also from a JPEG
    /// with the full range. A transparent area is black, not its hidden colour.
    #[tokio::test]
    async fn it_cst_023_frames() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        // 300 × 200: the picture is 270 px wide, from x = 25 on. Its left top is white, and red is on blue.
        for name in ["land.jpg", "land.tiff", "land.avif"] {
            let f = make(&image_file(dir.path(), name)?).await;
            let f = f.map_err(|e| io::Error::other(format!("{name}: {e}")))?;
            near(at(&f, 4, 90), BLACK);
            near(at(&f, 316, 90), BLACK);
            near(at(&f, 40, 10), [235, 128, 128]);
            assert!(at(&f, 200, 10)[2] > 200, "{name}: red at the top");
            assert!(at(&f, 200, 170)[1] > 200, "{name}: blue at the bottom");
        }
        // Turned by 90°: 120 px wide, the white block at the right top.
        for name in ["rot6.jpg", "portrait.heic"] {
            let f = make(&image_file(dir.path(), name)?).await;
            let f = f.map_err(|e| io::Error::other(format!("{name}: {e}")))?;
            near(at(&f, 90, 90), BLACK);
            near(at(&f, 230, 90), BLACK);
            near(at(&f, 210, 10), [235, 128, 128]);
        }
        // The right half is a hidden green.
        for name in ["large.png", "large.webp"] {
            let f = make(&image_file(dir.path(), name)?).await;
            let f = f.map_err(|e| io::Error::other(format!("{name}: {e}")))?;
            near(at(&f, 100, 90), RED);
            near(at(&f, 240, 90), BLACK);
        }
        assert!(make(&image_file(dir.path(), "bomb.tiff")?).await.is_err());
        Ok(())
    }

    /// B5: a GIF gives its first picture on the canvas. A canvas over the pixel limit fails, and many pictures take no
    /// time.
    #[tokio::test]
    async fn b5_gif_frames() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().canonicalize()?.join("a.gif");
        // A palette of red and black, black as the background. One pixel at (0, 0).
        let gif = |w: u16, h: u16, colours: &[u8]| {
            let mut g = b"GIF89a".to_vec();
            g.extend(w.to_le_bytes());
            g.extend(h.to_le_bytes());
            g.extend([0x80, 1, 0, 255, 0, 0, 0, 0, 0]);
            for c in colours {
                g.extend([0x21, 0xf9, 4, 0, 0, 0, 0, 0]);
                g.extend([0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44 + 8 * c, 1, 0]);
            }
            g.push(0x3b);
            g
        };
        // The edge of the enlarged pixel makes it a little brighter.
        let red = |f: &[u8]| {
            assert!(
                matches!(at(f, 85, 15), [50..90, 80..110, 220..=255]),
                "{:?}",
                at(f, 85, 15)
            )
        };
        std::fs::write(&path, gif(4, 4, &[0]))?;
        let f = make(&path).await.map_err(io::Error::other)?;
        red(&f);
        near(at(&f, 200, 150), BLACK);
        // 4.6 MB of pictures: the first one is red, the others are black.
        let mut colours = vec![1; 200_000];
        colours[0] = 0;
        std::fs::write(&path, gif(4, 4, &colours))?;
        let t = std::time::Instant::now();
        let f = make(&path).await.map_err(io::Error::other)?;
        red(&f);
        assert!(t.elapsed() < TIMEOUT / 3, "{:?}", t.elapsed());
        std::fs::write(&path, gif(65535, 65535, &[0]))?;
        assert!(make(&path).await.is_err(), "a canvas of 4.3 gigapixels");
        Ok(())
    }
}
