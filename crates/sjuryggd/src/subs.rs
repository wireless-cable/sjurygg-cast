//! Text subtitles (REQ-MED-020, REQ-MED-021): the tracks of an item and their conversion to WebVTT.
//!
//! A side-car file is a new path from the file system (trust boundary B1): it is a regular file in the folder of
//! the media file, opened once with the rules of [`sources::open_media`]. Its contents and the embedded tracks are
//! untrusted input (B5): `ffmpeg` reads them with the input options of [`planner::input_args`] and a fixed demuxer.
//! Track labels come from file names and tags: they are cleaned before a client sees them (B3).

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sjurygg_core::device::sanitize_device_text;
use sjurygg_core::plan::{Subtitle, SubtitleKind};

use crate::planner::{self, INPUT, MAX_PIXELS};
use crate::sources;
use crate::transcode;

/// The most tracks of one item.
const MAX_TRACKS: usize = 32;
/// A larger side-car file is refused before the conversion.
const MAX_SIDE_CAR: u64 = 10 << 20;
/// `-fs`: ffmpeg stops a WebVTT output at this size.
const MAX_VTT: u64 = 20 << 20;
/// An embedded track needs a read of the whole media file.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The most folder entries that the side-car search reads.
const MAX_ENTRIES: usize = 10_000;

/// Where a track comes from. The selection of the user is kept as a `Source`: the ID can change when the list is
/// made again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `N` of `0:s:N` in the media file.
    Embedded(u32),
    /// A file next to the media file, with its demuxer.
    SideCar(PathBuf, &'static str),
}

/// A text track that the user can select.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// From 1, in the order of the list. The `TextTracks` property shows it.
    pub id: u32,
    /// Cleaned (B3).
    pub label: String,
    /// BCP 47, from the `language` tag of an embedded stream. `None` for a side-car file.
    pub language: Option<String>,
    pub source: Source,
}

/// The BCP 47 tag of a `language` tag (ISO 639-2, as Matroska and MP4 store it). The common codes become their
/// two-letter form; another tag of 2 to 8 ASCII letters stays as it is; anything else is `None` ("und" on the wire).
fn bcp47(tag: &str) -> Option<String> {
    let two = match tag.to_ascii_lowercase().as_str() {
        "eng" => "en",
        "ger" | "deu" => "de",
        "fre" | "fra" => "fr",
        "spa" => "es",
        "ita" => "it",
        "por" => "pt",
        "dut" | "nld" => "nl",
        "swe" => "sv",
        "nor" => "no",
        "dan" => "da",
        "fin" => "fi",
        "pol" => "pl",
        "cze" | "ces" => "cs",
        "hun" => "hu",
        "gre" | "ell" => "el",
        "tur" => "tr",
        "rus" => "ru",
        "ukr" => "uk",
        "ara" => "ar",
        "heb" => "he",
        "hin" => "hi",
        "jpn" => "ja",
        "kor" => "ko",
        "chi" | "zho" => "zh",
        "tha" => "th",
        "vie" => "vi",
        "ind" => "id",
        "und" => return None,
        t if (2..=8).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_lowercase()) => {
            return Some(t.to_owned());
        }
        _ => return None,
    };
    Some(two.to_owned())
}

/// The demuxer of a side-car name, one of [`planner::SUBTITLE_DEMUXERS`].
fn side_car_demuxer(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "srt" => "srt",
        "vtt" => "webvtt",
        "ass" => "ass",
        _ => return None,
    })
}

/// The side-car files of `media`: `<name>.*.srt` and `<name>.srt` (also `.vtt`, `.ass`) in its folder, where
/// `<name>` is the media file name without its extension. Only regular files: a symbolic link is not followed. At
/// most [`MAX_ENTRIES`] folder entries are read. Sorted by name. This reads the folder: call it off the runtime
/// threads.
fn side_cars(media: &Path) -> Vec<(PathBuf, &'static str)> {
    let (Some(dir), Some(stem)) = (media.parent(), media.file_stem().and_then(|s| s.to_str()))
    else {
        return Vec::new();
    };
    let prefix = format!("{stem}.");
    let mut found: Vec<(PathBuf, &'static str)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .take(MAX_ENTRIES)
        .flatten()
        // `DirEntry::file_type` does not follow a symbolic link.
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let demuxer = side_car_demuxer(&name).filter(|_| name.starts_with(&prefix))?;
            Some((dir.join(name), demuxer))
        })
        .collect();
    found.sort();
    found.truncate(MAX_TRACKS);
    found
}

/// The label of an embedded track: its title and language tags, or its number.
fn embedded_label(s: &Subtitle) -> String {
    match (&s.title, &s.language) {
        (Some(t), Some(l)) => format!("{t} ({l})"),
        (Some(t), None) => t.clone(),
        (None, Some(l)) => l.clone(),
        (None, None) => format!("Subtitle {}", s.index + 1),
    }
}

/// The text tracks of the media file at `media` (REQ-MED-020): the embedded text streams of the probe, then the
/// side-car files. This reads the folder: call it off the runtime threads.
pub fn list(media: &Path, embedded: &[Subtitle]) -> Vec<Track> {
    let embedded = embedded
        .iter()
        .filter(|s| s.kind == SubtitleKind::Text)
        .map(|s| {
            let lang = s.language.as_deref().and_then(bcp47);
            (embedded_label(s), lang, Source::Embedded(s.index))
        });
    let side = side_cars(media).into_iter().map(|(p, d)| {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        (name, None, Source::SideCar(p, d))
    });
    embedded
        .chain(side)
        .take(MAX_TRACKS)
        .zip(1..)
        .map(|((label, language, source), id)| Track {
            id,
            label: sanitize_device_text(&label),
            language,
            source,
        })
        .collect()
}

/// Converts `track` to WebVTT (REQ-MED-021). `media` is the open media file and `demuxer` its demuxer, for an
/// embedded track. The WebVTT is an unnamed file in `$XDG_RUNTIME_DIR` (`O_TMPFILE`, mode 0600).
pub async fn to_webvtt(
    track: &Track,
    media: &File,
    demuxer: Option<&'static str>,
    ffmpeg: &Path,
) -> Result<File, String> {
    let (input, demuxer, stream) = match &track.source {
        Source::Embedded(n) => (
            media.try_clone().map_err(|e| e.to_string())?,
            demuxer.ok_or("the media file has no known demuxer")?,
            *n,
        ),
        Source::SideCar(path, demuxer) => {
            let f = sources::open_media(path)?;
            let size = f.metadata().map_err(|e| e.to_string())?.len();
            if size > MAX_SIDE_CAR {
                return Err(format!(
                    "the subtitle file is larger than {} MiB",
                    MAX_SIDE_CAR >> 20
                ));
            }
            (f, *demuxer, 0)
        }
    };
    let mut args = planner::input_args(Some(demuxer), MAX_PIXELS);
    let map = format!("0:s:{stream}");
    let fs = MAX_VTT.to_string();
    args.extend(
        [
            "-i", INPUT, "-map", &map, "-c:s", "webvtt", "-fs", &fs, "-f", "webvtt", "pipe:1",
        ]
        .map(Into::into),
    );
    let mut vtt =
        planner::run_ffmpeg_to_file(&input, ffmpeg, planner::Job::Subtitle, &args, TIMEOUT)
            .await
            .map_err(|e| e.to_string())?;
    let mut text = String::new();
    vtt.rewind()
        .and_then(|()| vtt.take(MAX_VTT).read_to_string(&mut text))
        .map_err(|e| format!("the WebVTT is not valid: {e}"))?;
    let runtime = transcode::runtime_dir().ok_or(transcode::NO_RUNTIME_DIR)?;
    #[cfg(windows)]
    std::fs::create_dir_all(&runtime).map_err(|e| e.to_string())?;
    let mut out = tempfile::tempfile_in(runtime).map_err(|e| e.to_string())?;
    out.write_all(escape_cues(&text).as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// The tags that ffmpeg writes into WebVTT cue text. Other `<` is text.
const CUE_TAGS: [&str; 6] = ["<b>", "</b>", "<i>", "</i>", "<u>", "</u>"];

/// Is `t` a WebVTT time, `[<hours>:]MM:SS.mmm`, with 2 or more digits for the hours?
fn is_time(t: &str) -> bool {
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let Some((clock, ms)) = t.split_once('.') else {
        return false;
    };
    let parts: Vec<&str> = clock.split(':').collect();
    let (hours, rest) = match parts[..] {
        [h, m, s] => (h, [m, s]),
        [m, s] => ("00", [m, s]),
        _ => return false,
    };
    ms.len() == 3
        && digits(ms)
        && hours.len() >= 2
        && digits(hours)
        && rest.iter().all(|p| p.len() == 2 && digits(p))
}

/// Splits a WebVTT timing line after its two times. `None`: not a timing line.
fn timing(line: &str) -> Option<(&str, &str)> {
    let (start, rest) = line.split_once(" --> ")?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    (is_time(start) && is_time(&rest[..end])).then(|| line.split_at(line.len() - rest.len() + end))
}

/// ffmpeg copies `<`, `&`, `-->` and blank lines of ASS text into the cue text as they are, so `<script>` reaches the
/// receiver as a tag. This escapes each line, and keeps the tags of [`CUE_TAGS`]. Only the two times of a timing line
/// stay as they are, and only when no cue is open.
fn escape_cues(vtt: &str) -> String {
    let mut out = String::with_capacity(vtt.len());
    let mut in_cue = false;
    for line in vtt.split_inclusive('\n') {
        let mut rest = line;
        if line.trim().is_empty() {
            in_cue = false;
        } else if let Some((times, settings)) = timing(line).filter(|_| !in_cue) {
            in_cue = true;
            out.push_str(times);
            rest = settings;
        }
        while let Some(c) = rest.chars().next() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => match CUE_TAGS.iter().find(|t| rest.starts_with(*t)) {
                    Some(t) => {
                        out.push_str(t);
                        rest = &rest[t.len()..];
                        continue;
                    }
                    None => out.push_str("&lt;"),
                },
                '>' => out.push_str("&gt;"),
                c => out.push(c),
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The language of a Cast text track.
    #[test]
    fn ut_med_021_language_tags() {
        let got: Vec<_> = [
            "eng",
            "GER",
            "fra",
            "und",
            "tlh",
            "pt-BR",
            "x\u{1b}y",
            "",
            "abcdefghi",
        ]
        .map(bcp47)
        .into();
        let want = [
            Some("en"),
            Some("de"),
            Some("fr"),
            None,
            Some("tlh"),
            None,
            None,
            None,
            None,
        ];
        assert_eq!(got, want.map(|w| w.map(str::to_owned)));
    }

    /// `<` and `&` of ASS text are escaped in the cue text.
    #[test]
    fn b5_cue_text_is_escaped() {
        let vtt = "WEBVTT\n\n00:00.000 --> 00:01.000\n<i>Hi</i> <script>x</script> a<b & c > d\n\n\
                   00:01.000 --> 00:02.000 align:start\n<b>ok</b>\n";
        assert_eq!(
            escape_cues(vtt),
            "WEBVTT\n\n00:00.000 --> 00:01.000\n<i>Hi</i> &lt;script&gt;x&lt;/script&gt; a&lt;b &amp; c &gt; d\n\n\
             00:01.000 --> 00:02.000 align:start\n<b>ok</b>\n"
        );
    }

    /// Only a line with two times where no cue is open is a timing line. Each other line is escaped: a text line with
    /// `-->`, a text line after a blank line, an identifier, and the settings after the times.
    #[test]
    fn b5_only_timing_lines_stay() {
        for (line, want) in [
            // After the timing line of an open cue.
            (
                "a\n<img src=x> -->\n<s>",
                "a\n&lt;img src=x&gt; --&gt;\n&lt;s&gt;",
            ),
            (
                "00:00.000 --> 00:01.000\n<s>",
                "00:00.000 --&gt; 00:01.000\n&lt;s&gt;",
            ),
            // After a blank line.
            (
                "a\n\n<s>x</s>\n\n& <s>",
                "a\n\n&lt;s&gt;x&lt;/s&gt;\n\n&amp; &lt;s&gt;",
            ),
            ("a\n\n<s> -->\n<s>", "a\n\n&lt;s&gt; --&gt;\n&lt;s&gt;"),
            (
                "\n<s> 00:00.000 --> 00:01.000",
                "\n&lt;s&gt; 00:00.000 --&gt; 00:01.000",
            ),
            (
                "\n00:00.000 --> 00:01.000<s>",
                "\n00:00.000 --&gt; 00:01.000&lt;s&gt;",
            ),
            ("\n0:00.000 --> 00:01.000", "\n0:00.000 --&gt; 00:01.000"),
            ("\n00:00.000 --> 00:01", "\n00:00.000 --&gt; 00:01"),
            // A new cue, with an identifier and settings.
            (
                "a\n\n<s>\n100:00:00.000 --> 1234:00:01.000 align:start line:-1 <s>\r\n<s>",
                "a\n\n&lt;s&gt;\n100:00:00.000 --> 1234:00:01.000 align:start line:-1 &lt;s&gt;\r\n&lt;s&gt;",
            ),
        ] {
            let head = "WEBVTT\n\n00:00.000 --> 00:01.000\n";
            assert_eq!(
                escape_cues(&format!("{head}{line}\n")),
                format!("{head}{want}\n")
            );
        }
    }

    // Unix links, modes or sysfs.
    #[cfg(unix)]
    #[test]
    fn ut_med_020_list_tracks() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path();
        for n in [
            "film.mkv",
            "film.srt",
            "film.en.SRT",
            "film.de.vtt",
            "film.ass",
            "film.txt",
            "other.srt",
            "film.\u{1b}[2J.srt",
            // The stem of "film2.mkv", not a side-car of "film.mkv".
            "film2.srt",
        ] {
            std::fs::write(d.join(n), "x")?;
        }
        std::os::unix::fs::symlink(d.join("other.srt"), d.join("film.link.srt"))?;
        std::fs::create_dir(d.join("film.dir.srt"))?;
        let embedded = [
            Subtitle {
                index: 0,
                kind: SubtitleKind::Picture,
                language: None,
                title: None,
            },
            Subtitle {
                index: 1,
                kind: SubtitleKind::Text,
                language: Some("eng".into()),
                title: Some("Forced".into()),
            },
            Subtitle {
                index: 2,
                kind: SubtitleKind::Text,
                language: None,
                title: None,
            },
        ];
        let tracks = list(&d.join("film.mkv"), &embedded);
        let got: Vec<(u32, &str)> = tracks.iter().map(|t| (t.id, t.label.as_str())).collect();
        assert_eq!(
            got,
            [
                (1, "Forced (eng)"),
                (2, "Subtitle 3"),
                // B3: the escape character is gone. It sorts first.
                (3, "film.[2J.srt"),
                (4, "film.ass"),
                (5, "film.de.vtt"),
                (6, "film.en.SRT"),
                (7, "film.srt"),
            ]
        );
        assert_eq!(tracks[0].source, Source::Embedded(1));
        assert_eq!(tracks[0].language.as_deref(), Some("en"));
        assert_eq!(tracks[1].language, None);
        assert_eq!(tracks[2].language, None);
        assert_eq!(
            tracks[5].source,
            Source::SideCar(d.join("film.en.SRT"), "srt")
        );
        assert_eq!(
            tracks[4].source,
            Source::SideCar(d.join("film.de.vtt"), "webvtt")
        );
        Ok(())
    }
}

/// IT-MED-021 with the real `ffmpeg`.
#[cfg(all(test, feature = "it"))]
mod it {
    use super::*;
    use std::io::{self, Read, Seek};

    const SRT: &str = "1\n00:00:00,500 --> 00:00:01,000\nHello\n";

    fn vtt(mut f: File) -> io::Result<String> {
        let mut s = String::new();
        f.rewind()?;
        f.read_to_string(&mut s)?;
        Ok(s)
    }

    fn ffmpeg() -> &'static Path {
        Path::new("ffmpeg")
    }

    /// An embedded SRT track is read from the open MKV with its index `0:s:N`.
    #[tokio::test]
    async fn it_med_021_embedded_track_to_webvtt() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let src = crate::sessions::it::media(dir.path(), &["a.mp4"])?;
        for (n, text) in [
            ("one.srt", SRT),
            ("two.srt", &SRT.replace("Hello", "Second")),
        ] {
            std::fs::write(dir.path().join(n), text)?;
        }
        let mkv = dir.path().join("a.mkv");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&src[0])
            .arg("-i")
            .arg(dir.path().join("one.srt"))
            .arg("-i")
            .arg(dir.path().join("two.srt"))
            .args([
                "-map", "0", "-map", "1", "-map", "2", "-c:v", "copy", "-c:a", "copy",
            ])
            .args(["-c:s", "srt", "-metadata:s:s:1", "language=ger"])
            .arg(&mkv)
            .status()?
            .success();
        assert!(ok, "ffmpeg could not make the MKV");
        let file = sources::open_media(&mkv).map_err(io::Error::other)?;
        let probe = planner::probe(&file, Path::new("ffprobe"))
            .await
            .map_err(|e| io::Error::other(format!("{e:?}")))?;
        let tracks = list(&mkv, &probe.subtitles);
        let labels: Vec<_> = tracks.iter().map(|t| t.label.as_str()).collect();
        // `one.srt` and `two.srt` do not start with "a": they are not side-cars of `a.mkv`.
        assert_eq!(labels, ["Subtitle 1", "ger"]);
        assert_eq!(tracks[1].language.as_deref(), Some("de"));
        let demuxer = planner::demuxer(probe.container);
        let out = to_webvtt(&tracks[1], &file, demuxer, ffmpeg())
            .await
            .map_err(io::Error::other)?;
        let text = vtt(out)?;
        assert!(
            text.starts_with("WEBVTT") && text.contains("Second"),
            "{text}"
        );
        // The cue keeps the time line of the MKV, which starts a few milliseconds late for the AAC priming.
        assert!(
            text.contains("00:00.5") && text.contains(" --> 00:01.0"),
            "{text}"
        );
        Ok(())
    }

    /// An ASS side-car goes through the `ass` demuxer; its `<script>` text is escaped, its italic stays.
    #[tokio::test]
    async fn it_med_021_ass_side_car() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path();
        std::fs::write(d.join("a.mkv"), "x")?;
        std::fs::write(
            d.join("a.ass"),
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, \
             MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\i1}Hi{\\i0} \
             <script>x</script>\n",
        )?;
        let tracks = list(&d.join("a.mkv"), &[]);
        let out = to_webvtt(&tracks[0], &File::open(d.join("a.mkv"))?, None, ffmpeg()).await;
        let text = vtt(out.map_err(io::Error::other)?)?;
        assert!(
            text.contains("<i>Hi</i> &lt;script&gt;x&lt;/script&gt;"),
            "{text}"
        );
        Ok(())
    }

    /// The real output of `ffmpeg` for each side-car type: the timing lines stay, also with more than 99 hours, and no
    /// markup of the file passes.
    #[tokio::test]
    async fn it_med_021_only_timing_lines_stay() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path();
        let ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, \
                   MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,a\\N<img src=x> -->\\Nb\\N\\N<s>c</s>\n\
                   Dialogue: 0,100:00:01.00,100:00:02.00,Default,,0,0,0,,{\\i1}d{\\i0}\n";
        let srt = "1\n00:00:00,500 --> 00:00:01,000 X1:10 X2:20 Y1:1 Y2:2\na <script>b</script> -->\n\n\
                   2\n100:00:01,000 --> 100:00:02,000\n<i>d</i>\n";
        let web = "WEBVTT\n\nSTYLE\n::cue(b) { color: red }\n\nNOTE <s>\n\nid <s>\n\
                   00:00.500 --> 00:01.000 align:start line:-1\na &lt;s&gt; <v Bob>b</v>\n\n\
                   100:00:01.000 --> 100:00:02.000\n<i>d</i>\n";
        std::fs::write(d.join("a.mkv"), "x")?;
        for (n, text) in [("a.ass", ass), ("a.srt", srt), ("a.vtt", web)] {
            std::fs::write(d.join(n), text)?;
        }
        let media = File::open(d.join("a.mkv"))?;
        let mut got = Vec::new();
        for t in list(&d.join("a.mkv"), &[]) {
            let out = to_webvtt(&t, &media, None, ffmpeg()).await;
            got.push(vtt(out.map_err(io::Error::other)?)?);
        }
        assert_eq!(got.len(), 3);
        for (text, start) in got.iter().zip(["00:00.000", "00:00.500", "00:00.500"]) {
            assert!(
                text.contains(&format!("\n\n{start} --> 00:01.000\na")),
                "{text}"
            );
            let late = "\n\n100:00:01.000 --> 100:00:02.000\n<i>d</i>\n";
            assert!(text.ends_with(late), "{text}");
            assert_eq!(text.matches("-->").count(), 2, "{text}");
            let tags = text.replace("<i>", "").replace("</i>", "");
            assert!(!tags.contains('<'), "{text}");
        }
        assert!(
            got[0].contains("a\n&lt;img src=x&gt; --&gt;\nb\n\n&lt;s&gt;c&lt;/s&gt;\n"),
            "{}",
            got[0]
        );
        Ok(())
    }

    /// B1: a side-car is opened once at conversion time. A file that became a symbolic link and a large file give
    /// an error.
    #[tokio::test]
    async fn it_med_021_side_car_rules() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path();
        std::fs::write(d.join("a.mkv"), "x")?;
        std::fs::write(d.join("secret"), SRT)?;
        for n in ["a.1.srt", "a.2.srt", "a.3.srt"] {
            std::fs::write(d.join(n), SRT)?;
        }
        let tracks = list(&d.join("a.mkv"), &[]);
        assert_eq!(tracks.len(), 3);
        let media = File::open(d.join("a.mkv"))?;
        let out = to_webvtt(&tracks[0], &media, None, ffmpeg()).await;
        let text = vtt(out.map_err(io::Error::other)?)?;
        assert!(text.contains("Hello"), "{text}");
        // Swapped for a link after the list.
        std::fs::remove_file(d.join("a.2.srt"))?;
        std::os::unix::fs::symlink(d.join("secret"), d.join("a.2.srt"))?;
        assert!(to_webvtt(&tracks[1], &media, None, ffmpeg()).await.is_err());
        let big = File::create(d.join("a.3.srt"))?;
        big.set_len(MAX_SIDE_CAR + 1)?;
        let e = to_webvtt(&tracks[2], &media, None, ffmpeg()).await;
        assert!(e.as_ref().is_err_and(|e| e.contains("larger")), "{e:?}");
        Ok(())
    }
}
