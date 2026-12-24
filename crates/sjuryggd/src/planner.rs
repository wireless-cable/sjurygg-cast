//! Runs `ffprobe` and turns its JSON into a `sjurygg_core::plan::Probe` (REQ-MED-001). The media file is untrusted
//! input (trust boundary B5).

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use sjurygg_core::plan::{
    AudioCodec, Container, Probe, Subtitle, SubtitleKind, VideoCodec, VideoStream,
};
use tokio::io::AsyncReadExt;

use crate::transcode::{self, TranscodeError};

/// Time limit for one `ffprobe` run. A crafted file must not stop the session.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// The most `ffprobe` output that the daemon reads.
const MAX_PROBE_OUTPUT: u64 = 1 << 20;

const ENTRIES: &str = "format=format_name,bit_rate,duration:stream=codec_type,codec_name,profile,level,pix_fmt,\
                       bits_per_raw_sample,width,height,avg_frame_rate,r_frame_rate,duration:stream_disposition=attached_pic:\
                       stream_tags=language,title,DURATION";

/// The most pixels in one decoded picture (decompression bomb). Each `ffprobe` and `ffmpeg` run on a
/// media file gets it as `-max_pixels`: a larger picture fails in the decoder before its memory is taken. 100 MP is
/// more than a 48 MP or 50 MP phone photo and 8K video (33 MP).
/// ponytail: a 108 MP or 200 MP full-size photo is refused.
pub const MAX_PIXELS: u64 = 100_000_000;

/// The input of each `ffprobe` and `ffmpeg` run: the open file on standard input. Windows: the `fd` protocol with
/// `-fd 0` of [`input_args`]; it reads the handle, so a seek works (an MP4 with the index at the end). `pipe:0`
/// cannot seek.
#[cfg(unix)]
pub const INPUT: &str = "file:/proc/self/fd/0";
#[cfg(windows)]
pub const INPUT: &str = "fd:";
/// The protocol of [`INPUT`], for `-protocol_whitelist`.
#[cfg(unix)]
const INPUT_PROTOCOL: &str = "file";
#[cfg(windows)]
const INPUT_PROTOCOL: &str = "fd";

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// The process and thread limit (`prlimit --nproc`). ffmpeg makes some threads for each CPU.
#[cfg(unix)]
const NPROC: u32 = 512;

/// What one `ffprobe` or `ffmpeg` run needs in the sandbox (B5).
#[derive(Clone, Copy, Debug)]
pub enum Job<'a> {
    /// `ffprobe`, or `ffmpeg -version`.
    Probe,
    /// One picture to a JPEG or to one raw frame on standard output.
    Image,
    /// A subtitle track to WebVTT on standard output (`-fs 20MiB`).
    Subtitle,
    /// The test encode of one frame: the GPU.
    EncoderTest,
    /// A transcode: the GPU, and the HLS folder is writable.
    Transcode(&'a Path),
    /// A test with its own address space limit and no GPU.
    #[cfg(all(test, feature = "it"))]
    Test(u64),
}

impl Job<'_> {
    /// The address space limit and the file size limit (`prlimit --as`, `--fsize`). The address space holds the
    /// shared libraries and the thread stacks, not only the memory in use. With ffmpeg 8.1.3 on 16 CPUs:
    /// `ffprobe` fails at 256 MiB and works at 384 MiB. The image of 99 MP (200 MB resident) and the tile grid of
    /// `portrait.heic` (60 MB resident) need between 1 GiB and 1.25 GiB. The VAAPI test encode fails at 1 GiB and
    /// works at 2 GiB. A 4K HEVC to 1080p H.264 transcode needs 3 GiB (VAAPI) and 4 GiB (`libx264`, 1.5 GB
    /// resident; at 1 GiB `libx264` hangs instead of exiting). The transcode limit is 1.5 times that: it stops a
    /// queue of frames that does not end (sub2video canvases, 9.5 GB from 150 kB). `MALLOC_ARENA_MAX=2`
    /// does not change these values. The probe comes first for each file, so its limit of 1 GiB stops a crafted
    /// header.
    /// ponytail: `libx264` makes threads for each CPU, so the transcode need grows with the CPUs; a cgroup
    /// `MemoryMax` would limit the resident memory instead.
    fn limits(self) -> (u64, u64) {
        // The file limit is for regular files and memfd: the VAAPI driver fails at 1 MiB and works at 16 MiB.
        match self {
            Job::Probe => (GIB, 64 * MIB),
            Job::Image | Job::Subtitle => (2 * GIB, 64 * MIB),
            Job::EncoderTest => (6 * GIB, 64 * MIB),
            // ponytail: a copied video stream with a key frame each minute at 100 Mb/s makes segments of 750 MB.
            Job::Transcode(_) => (6 * GIB, 2 * GIB),
            #[cfg(all(test, feature = "it"))]
            Job::Test(memory) => (memory, 64 * MIB),
        }
    }

    #[cfg(unix)]
    fn gpu(self) -> bool {
        matches!(self, Job::EncoderTest | Job::Transcode(_))
    }
}

/// The wrappers that this machine has.
#[cfg(unix)]
#[derive(Clone)]
struct Sandbox {
    /// `None` only in Flatpak.
    bwrap: Option<PathBuf>,
    prlimit: Option<PathBuf>,
    /// `--unshare-user --disable-userns` (bubblewrap 0.8 and later): the tool cannot make a user namespace.
    no_userns: bool,
    /// `--ro-bind-fd` (bubblewrap 0.10 and later, and the security updates of older ones): the input is on a read-only
    /// mount.
    ro_input: bool,
}

/// The error of [`command`] when the sandbox does not work (REQ-ARC-007, fail closed). [`NoSandbox::of`] finds it
/// in an `io::Error`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
#[cfg_attr(windows, allow(dead_code))]
pub struct NoSandbox(pub String);

impl NoSandbox {
    /// The reason when `e` is a [`NoSandbox`] error.
    pub fn of(e: &std::io::Error) -> Option<String> {
        e.get_ref()?
            .downcast_ref::<NoSandbox>()
            .map(|n| n.0.clone())
    }
}

/// The wrappers, found at the first run. A failure is not kept: the next command tries again, and no tool runs
/// until a test run works (REQ-ARC-007, fail closed).
#[cfg(unix)]
fn sandbox() -> Result<Sandbox, String> {
    static S: Mutex<Option<Sandbox>> = Mutex::new(None);
    let mut kept = S.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(s) = kept.as_ref() {
        return Ok(s.clone());
    }
    let s = detect(|n: &str| find(n))?;
    *kept = Some(s.clone());
    Ok(s)
}

/// The wrappers, with `find` for the programs. An error is the reason for the user.
/// ponytail: the test run blocks for some milliseconds, once for each daemon, or at each command while `bwrap`
/// fails. When the second test run fails for any reason, also for one that passes, the input mount stays off until the
/// daemon ends.
#[cfg(unix)]
fn detect(find: impl Fn(&str) -> Option<PathBuf>) -> Result<Sandbox, String> {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let prlimit = find("prlimit");
    if prlimit.is_none() {
        tracing::warn!("prlimit is not installed: ffmpeg and ffprobe run without memory limits");
    }
    if Path::new("/.flatpak-info").exists() {
        // ponytail: no Flatpak build exists yet. Flatpak has its own sandbox, and bwrap does not work in it;
        // `flatpak-spawn --sandbox` is a later item. Check this branch again with the first Flatpak build.
        tracing::info!("in Flatpak: ffmpeg and ffprobe run without bwrap");
        return Ok(Sandbox {
            bwrap: None,
            prlimit,
            no_userns: false,
            ro_input: false,
        });
    }
    let Some(bwrap) = find("bwrap") else {
        let why = "bwrap is not installed".to_owned();
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!("{why}: ffmpeg and ffprobe do not run");
        }
        return Err(why);
    };
    let mut why = String::new();
    for no_userns in [true, false] {
        let mut s = Sandbox {
            bwrap: Some(bwrap.clone()),
            prlimit: prlimit.clone(),
            no_userns,
            ro_input: false,
        };
        match test_run(&s, &find) {
            Ok(()) => {
                s.ro_input = true;
                if let Err(e) = test_run(&s, &find) {
                    tracing::warn!(
                        "bwrap cannot make the input read-only (--ro-bind-fd): ffmpeg and ffprobe can change the \
                         file that they read: {e}"
                    );
                    s.ro_input = false;
                }
                return Ok(s);
            }
            Err(e) => why = e,
        }
    }
    // A kernel or a security module (AppArmor on Ubuntu 24.04 and later) can refuse the user namespace.
    let why = format!("bwrap does not work here: {why}");
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("{why}: ffmpeg and ffprobe do not run until a test run works");
    }
    Err(why)
}

/// Runs `ffmpeg -version` (or `true` without ffmpeg) through the full command of a probe. With `ro_input`, the program
/// file is its input. The error is its standard error output.
#[cfg(unix)]
fn test_run(s: &Sandbox, find: impl Fn(&str) -> Option<PathBuf>) -> Result<(), String> {
    let (tool, arg) = match find("ffmpeg") {
        Some(f) => (f, Some("-version")),
        None => (find("true").unwrap_or_else(|| "/bin/true".into()), None),
    };
    let argv = argv(s, &tool, Job::Probe);
    let stdin = match s.ro_input {
        true => File::open(&tool).map_err(|e| e.to_string())?.into(),
        false => Stdio::null(),
    };
    let out = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .args(arg)
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    Err(err.trim().chars().take(300).collect())
}

/// The program `name` in `PATH`, or `name` itself when it has a `/`. On Windows a name without an extension gets
/// `.exe` (`ffmpeg` is `ffmpeg.exe`).
pub(crate) fn find(name: impl AsRef<Path>) -> Option<PathBuf> {
    let name = name.as_ref();
    // Windows: `ffmpeg` is `ffmpeg.exe`.
    #[cfg(windows)]
    let exe = name.with_extension(std::env::consts::EXE_EXTENSION);
    #[cfg(windows)]
    let name = if name.extension().is_none() {
        exe.as_path()
    } else {
        name
    };
    if name.components().count() > 1 {
        return name.is_file().then(|| name.to_owned());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The system folders in the sandbox, read-only.
#[cfg(unix)]
const READ_ONLY: [&str; 3] = ["/usr", "/etc", "/opt"];
/// Folders or links to `/usr`, also read-only: the bind keeps either one.
#[cfg(unix)]
const LINKED: [&str; 5] = ["/bin", "/sbin", "/lib", "/lib64", "/lib32"];
/// The VAAPI driver paths: the only variables that the tool gets, with `PATH`.
#[cfg(unix)]
const KEPT_ENV: [&str; 2] = ["LIBVA_DRIVER_NAME", "LIBVA_DRIVERS_PATH"];
/// The read-only mount of the input file in the sandbox.
#[cfg(unix)]
const RO_INPUT: &str = "/input";

/// The `bwrap` options before `--`. No network, no other namespace, no new user namespace, an empty environment.
/// The system folders are read-only, and nothing of `$HOME` or `$XDG_RUNTIME_DIR` is visible. `/`, `/dev` and the
/// rest are read-only too (a writable tmpfs is memory outside the address space limit). Only the folder
/// of a transcode is writable. A JPEG output is an open descriptor, so the sandbox needs no path of it. `ro_input`: the
/// file on standard input is mounted read-only at [`RO_INPUT`]. `bwrap` finds it by the kernel name of the descriptor,
/// stops when the mounted file is not the file of the descriptor, and closes the descriptor. VAAPI needs its render
/// nodes and the `/sys/dev` and `/sys/devices` entries of the device; NVENC needs `/dev/nvidia*`.
#[cfg(unix)]
fn bwrap_args(job: Job, tools: &[&Path], no_userns: bool, ro_input: bool) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["--unshare-all", "--die-with-parent", "--new-session"]
        .map(Into::into)
        .into();
    if no_userns {
        a.extend(["--unshare-user", "--disable-userns"].map(Into::into));
    }
    a.extend(
        [
            "--clearenv",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--chdir",
            "/",
        ]
        .map(Into::into),
    );
    for k in KEPT_ENV {
        if let Some(v) = std::env::var_os(k) {
            a.extend(["--setenv".into(), k.into(), v]);
        }
    }
    for d in READ_ONLY {
        a.extend(["--ro-bind-try", d, d].map(Into::into));
    }
    for d in LINKED {
        a.extend(["--ro-bind-try", d, d].map(Into::into));
    }
    a.extend(["--dev", "/dev", "--proc", "/proc"].map(Into::into));
    if job.gpu() {
        let nvidia = std::fs::read_dir("/dev")
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("nvidia"))
            });
        for p in crate::transcode::render_nodes().into_iter().chain(nvidia) {
            a.extend(["--dev-bind".into(), p.clone().into(), p.into()]);
        }
        a.extend(["--ro-bind-try", "/sys/dev", "/sys/dev"].map(Into::into));
        a.extend(["--ro-bind-try", "/sys/devices", "/sys/devices"].map(Into::into));
    }
    if let Job::Transcode(dir) = job {
        a.extend(["--bind".into(), dir.into(), dir.into()]);
    }
    // A tool or `prlimit` outside the system folders (a test wrapper, `~/.local/bin`) is visible at its path. Its
    // libraries are not: such a tool fails the test run, and then no tool runs. A tool in the system folders is
    // already visible, and it can be a link, on which bwrap cannot mount.
    for t in tools {
        if !READ_ONLY.iter().chain(&LINKED).any(|d| t.starts_with(d)) {
            a.extend(["--ro-bind".into(), t.into(), t.into()]);
        }
    }
    if ro_input {
        a.extend(["--ro-bind-fd", "0", RO_INPUT].map(Into::into));
    }
    // After the last bind.
    a.extend(["--remount-ro", "/dev", "--remount-ro", "/", "--"].map(Into::into));
    a
}

/// The full command line: `bwrap`, `prlimit`, the tool. With `ro_input`, a shell opens the read-only mount of the input
/// as standard input and becomes the tool, so [`INPUT`] is the same with and without the mount.
#[cfg(unix)]
fn argv(s: &Sandbox, tool: &Path, job: Job) -> Vec<OsString> {
    let mut argv: Vec<OsString> = Vec::new();
    if let Some(b) = &s.bwrap {
        argv.push(b.into());
        let tools: Vec<&Path> = s
            .prlimit
            .iter()
            .map(|p| p.as_path())
            .chain([tool])
            .collect();
        argv.extend(bwrap_args(job, &tools, s.no_userns, s.ro_input));
    }
    if let Some(p) = &s.prlimit {
        let (mem, file) = job.limits();
        argv.extend([
            p.into(),
            format!("--as={mem}").into(),
            format!("--fsize={file}").into(),
        ]);
        // The process limit counts the processes of the user in its user namespace. Without the new namespace of
        // `--unshare-user`, it counts all threads of the user (more than 1000 on a desktop): ffmpeg could not start
        // its threads.
        if s.bwrap.is_some() && s.no_userns {
            argv.push(format!("--nproc={NPROC}").into());
        }
        argv.push("--".into());
    }
    if s.ro_input {
        let open = format!("exec \"$0\" \"$@\" <{RO_INPUT}");
        argv.extend(["/bin/sh".into(), "-c".into(), open.into()]);
    }
    argv.push(tool.into());
    argv
}

/// Starts `c` (from [`command`]). Windows (REQ-ARC-007): then puts the launcher into the job object of its memory
/// limit. All launchers of one limit share one job; the jobs end with the daemon. The launcher holds the job of the
/// tool, so the tool ends with the launcher. No file size limit on Windows. Unix: nothing, [`command`] made the
/// sandbox.
/// ponytail: the launcher runs for a moment before it is in this job (std starts no suspended process). The tool
/// is in the job of the launcher from its start.
pub fn spawn_confined(
    c: &mut tokio::process::Command,
    job: Job,
) -> std::io::Result<tokio::process::Child> {
    let child = c.spawn()?;
    #[cfg(windows)]
    {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};
        static JOBS: Mutex<BTreeMap<u64, Arc<sjurygg_win::Job>>> = Mutex::new(BTreeMap::new());
        let memory = job.limits().0;
        let j = {
            let mut jobs = JOBS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match jobs.get(&memory) {
                Some(j) => j.clone(),
                None => {
                    let j = Arc::new(sjurygg_win::Job::new(memory)?);
                    jobs.insert(memory, j.clone());
                    j
                }
            }
        };
        let handle = child
            .raw_handle()
            .ok_or_else(|| std::io::Error::other("the tool ended at once"))?;
        // An error drops `child`: `kill_on_drop` ends it.
        j.assign(handle)?;
    }
    #[cfg(unix)]
    let _ = job;
    Ok(child)
}

/// The command for one `ffprobe` or `ffmpeg` run (B5): `tool` in `bwrap` with the limits of `job`, through
/// `prlimit`. Fail closed: when `bwrap` is not installed or does not work, the error holds [`NoSandbox`] and no tool
/// runs. Only in Flatpak the tool runs without `bwrap`. A missing `tool` is `NotFound`, also when it would run in
/// the sandbox. For a run on a file: [`command_on`].
pub fn command(tool: &Path, job: Job) -> std::io::Result<tokio::process::Command> {
    build(tool, job, false)
}

/// [`command`] with the open `file` as standard input. On Unix, the file is on a read-only mount when `bwrap` can do
/// it: the tool cannot open it again for writing, and cannot change its mode or its times. `bwrap` mounts the
/// file by its kernel name. When that name does not lead to the file (its opened name is removed, or it is an unnamed
/// file of the daemon), the tool gets the descriptor itself.
pub fn command_on(tool: &Path, job: Job, file: &File) -> std::io::Result<tokio::process::Command> {
    #[cfg(unix)]
    let named = {
        use std::os::unix::fs::MetadataExt;
        let open = file.metadata()?;
        crate::platform::real_path(file)
            .and_then(std::fs::symlink_metadata)
            .is_ok_and(|m| (m.dev(), m.ino()) == (open.dev(), open.ino()))
    };
    #[cfg(windows)]
    let named = false;
    let mut c = build(tool, job, named)?;
    c.stdin(Stdio::from(crate::platform::tool_input(file)?));
    Ok(c)
}

#[cfg_attr(windows, allow(unused_variables))]
fn build(tool: &Path, job: Job, ro_input: bool) -> std::io::Result<tokio::process::Command> {
    let tool = find(tool).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} not found", tool.display()),
        )
    })?;
    #[cfg(unix)]
    let argv = {
        let mut s = sandbox().map_err(|why| std::io::Error::other(NoSandbox(why)))?;
        s.ro_input &= ro_input;
        argv(&s, &tool, job)
    };
    #[cfg(windows)]
    let argv = win::argv(&tool, job)?;
    let mut c = tokio::process::Command::new(&argv[0]);
    c.args(&argv[1..]);
    // Windows: an almost empty environment, as `--clearenv` of bwrap (see `win::tool_env`).
    #[cfg(windows)]
    c.env_clear().envs(win::tool_env());
    Ok(c)
}

/// The command line of the launcher `sjurygg-sandbox.exe` (B5 on Windows): the memory limit of `job`, the
/// writable folder of a transcode, then the tool. The arguments of the tool follow.
#[cfg(any(windows, test))]
fn launcher_argv(launcher: &Path, tool: &Path, job: Job) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec![
        launcher.into(),
        "--memory".into(),
        job.limits().0.to_string().into(),
    ];
    if let Job::Transcode(dir) = job {
        a.extend(["--write".into(), dir.into()]);
    }
    a.extend(["--".into(), tool.into()]);
    a
}

/// `\\?\C:\x` to `C:\x`: `canonicalize` gives the long form; the tool gets the plain one as its name. A path
/// that is too long for the plain form keeps the long form.
#[cfg(any(windows, test))]
fn plain_path(p: PathBuf) -> PathBuf {
    let plain = p
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\?\"))
        .filter(|r| {
            let b = r.as_bytes();
            b.len() < 260
                && b.len() > 2
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && b[2] == b'\\'
        });
    plain.map(PathBuf::from).unwrap_or(p)
}

/// The sandbox of the tools on Windows (B5): the launcher next to `sjuryggd.exe`, never one
/// from `PATH`. Fail closed: when the test run of a tool fails, that tool does not run.
#[cfg(windows)]
mod win {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::Mutex;

    use sjurygg_win::sandbox::{FAILED, LAUNCHER};

    use super::{Job, launcher_argv, plain_path};

    /// The environment of the launcher and the tool: `SystemRoot` for the system DLLs, and `LOCALAPPDATA`.
    /// `CreateProcessW` of an AppContainer process fails with error 203 (ERROR_ENVVAR_NOT_FOUND) without
    /// `LOCALAPPDATA`. Windows then sets `LOCALAPPDATA`, `TEMP` and `TMP` of the
    /// tool to the folder of the container (`%LOCALAPPDATA%\Packages\sjurygg.ffmpeg\AC`), so the tool does not see
    /// the folders of the user.
    pub fn tool_env() -> Vec<(&'static str, OsString)> {
        ["SystemRoot", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(|k| std::env::var_os(k).map(|v| (k, v)))
            .collect()
    }

    /// The launcher in the folder of this program. The test programs are in `deps`, one folder down.
    pub fn launcher() -> io::Result<PathBuf> {
        let exe = std::env::current_exe()?;
        let dirs = exe.ancestors().skip(1).take(if cfg!(test) { 2 } else { 1 });
        dirs.map(|d| d.join(LAUNCHER))
            .find(|l| l.is_file())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "{LAUNCHER} is not next to {}: ffmpeg and ffprobe do not run without their sandbox",
                    exe.display()
                ))
            })
    }

    /// The full command line of `tool` for `job`, after a test run of the tool in the sandbox.
    pub fn argv(tool: &Path, job: Job) -> io::Result<Vec<OsString>> {
        let launcher = launcher()?;
        let tool = plain_path(std::fs::canonicalize(tool)?);
        check(&launcher, &tool)?;
        Ok(launcher_argv(&launcher, &tool, job))
    }

    /// The time limit of a test run.
    const CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

    /// The exit codes of a failed program load: STATUS_ACCESS_DENIED, STATUS_INVALID_IMAGE_FORMAT,
    /// STATUS_DLL_NOT_FOUND, STATUS_ENTRYPOINT_NOT_FOUND.
    const LOAD_FAILED: [u32; 4] = [0xC000_0022, 0xC000_007B, 0xC000_0135, 0xC000_0139];

    /// Runs `tool -version` in the sandbox once for each tool, for at most [`CHECK_LIMIT`]. A failed run is not
    /// kept: the next command tries again, and nothing runs until a test run works.
    /// ponytail: the test run blocks for some milliseconds, once for each tool and daemon.
    fn check(launcher: &Path, tool: &Path) -> io::Result<()> {
        static PASSED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
        let lock = || {
            PASSED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if lock().contains(tool) {
            return Ok(());
        }
        let argv = launcher_argv(launcher, tool, Job::Probe);
        // Standard error goes to a file: a pipe that nobody reads could stop the tool before the time limit.
        let err = tempfile::tempfile()?;
        let mut child = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .arg("-version")
            .env_clear()
            .envs(tool_env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(err.try_clone()?)
            .spawn()?;
        let end = std::time::Instant::now() + CHECK_LIMIT;
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if std::time::Instant::now() > end {
                let _ = child.kill();
                let _ = child.wait();
                let why = format!(
                    "{} did not end within {} s in the sandbox",
                    tool.display(),
                    CHECK_LIMIT.as_secs()
                );
                tracing::warn!("{why}");
                return Err(io::Error::other(why));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        if status.success() {
            lock().insert(tool.to_owned());
            return Ok(());
        }
        let mut text = String::new();
        let _ = io::Seek::rewind(&mut &err)
            .and_then(|()| io::Read::read_to_string(&mut &err, &mut text));
        let line = text.lines().next().unwrap_or_default().trim();
        let why = match status.code() {
            Some(FAILED) => format!("the ffmpeg sandbox does not work: {line}"),
            Some(c) if LOAD_FAILED.contains(&(c as u32)) && shared_build(tool) => format!(
                "{} is a shared build of ffmpeg in a user folder: the sandbox cannot load its DLLs. Use a static \
                 build, or install ffmpeg in Program Files",
                tool.display()
            ),
            code => format!(
                "{} does not start in the sandbox (exit code {code:?}): {line}",
                tool.display()
            ),
        };
        tracing::warn!("{why}");
        Err(io::Error::other(why))
    }

    /// True for a tool with `avcodec-*.dll` in its folder, outside `%ProgramFiles%` and `%ProgramFiles(x86)%`.
    /// The folder names compare without case.
    fn shared_build(tool: &Path) -> bool {
        let Some(dir) = tool.parent() else {
            return false;
        };
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        let in_program_files = ["ProgramFiles", "ProgramFiles(x86)"]
            .iter()
            .filter_map(std::env::var_os)
            .any(|p| lower(tool).starts_with(lower(Path::new(&p))));
        if in_program_files {
            return false;
        }
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                n.starts_with("avcodec-") && n.ends_with(".dll")
            })
    }
}

/// The input options of each `ffprobe` and `ffmpeg` run on a media file (B5), before `-i` [`INPUT`]: local files
/// only, a demuxer of [`DEMUXERS`] (or the one subtitle demuxer of [`SUBTITLE_DEMUXERS`]), at most `max_pixels` in a decoded picture. `demuxer` fixes the demuxer; the
/// whitelist stays as a second guard, because libavformat also checks a fixed demuxer against it.
pub fn input_args(demuxer: Option<&str>, max_pixels: u64) -> Vec<String> {
    let (list, decoders) = match demuxer {
        Some(d) if SUBTITLE_DEMUXERS.contains(&d) => (d, DECODERS),
        Some(d) => IMAGE_DEMUXERS
            .into_iter()
            .find(|i| i.0 == d)
            .unwrap_or((DEMUXERS, DECODERS)),
        None => (DEMUXERS, DECODERS),
    };
    let mut a: Vec<String> = [
        "-protocol_whitelist",
        INPUT_PROTOCOL,
        "-format_whitelist",
        list,
        "-codec_whitelist",
        decoders,
    ]
    .map(Into::into)
    .into();
    #[cfg(windows)]
    a.extend(["-fd".into(), "0".into()]);
    // A PGS or VobSub canvas that sub2video or a decoder allocates (w×h×4 per event). 4K.
    a.extend([
        "-max_pixels".into(),
        max_pixels.to_string(),
        "-max_pixels:s".into(),
        MAX_SUBTITLE_PIXELS.to_string(),
    ]);
    if let Some(d) = demuxer {
        a.extend(["-f".into(), d.into()]);
    }
    a
}

impl ProbeError {
    /// The error of a failed start: a missing tool is [`ProbeError::Missing`] (REQ-MED-014).
    pub fn from_spawn(e: std::io::Error) -> Self {
        if let Some(why) = NoSandbox::of(&e) {
            return ProbeError::NoSandbox(why);
        }
        match e.kind() {
            std::io::ErrorKind::NotFound => ProbeError::Missing,
            _ => ProbeError::Run(e),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// REQ-MED-014: the caller can still send a file as it is.
    #[error("ffprobe is not installed")]
    Missing,
    /// REQ-ARC-007: the sandbox does not work, so ffprobe does not run. The caller can still send a file as it is.
    #[error("{0}")]
    NoSandbox(String),
    #[error("could not run ffprobe: {0}")]
    Run(#[from] std::io::Error),
    #[error("the picture is larger than {} megapixels, or it is damaged", MAX_PIXELS / 1_000_000)]
    TooLarge,
    #[error("ffprobe did not finish in time")]
    Timeout,
    #[error("ffprobe could not read the file")]
    Failed,
    #[error("ffprobe output is not valid: {0}")]
    Parse(String),
}

/// The largest subtitle picture: 3840×2160.
pub const MAX_SUBTITLE_PIXELS: u64 = 8_294_400;

/// The demuxers that `ffprobe` and `ffmpeg` may use (B5). Never `hls`, `concat` or `dash`: those formats open other
/// files or URLs that the file names. A source read found no other open in these demuxers of ffmpeg 8.1.3 (`mpeg` is
/// the program stream demuxer, not `vobsub`). Never `image2`: it opens files by a name pattern. The `*_pipe` image
/// demuxers read only their input (`img2dec.c`: `is_pipe` is set, so `io_open` is not called). `mov` also reads
/// HEIF and AVIF (REQ-MED-030). No subtitle demuxer: see [`SUBTITLE_DEMUXERS`].
pub const DEMUXERS: &str =
    "mov,matroska,mpegts,ogg,mp3,wav,flac,avi,mpeg,asf,flv,jpeg_pipe,tiff_pipe";

/// The decoders that `ffprobe` and `ffmpeg` may open (B5: CVE-2026-70632 in CFHD, CVE-2026-125244
/// in VVC). These are decoder names, not codec names: `mp3float`, `dca` (DTS), `pgssub`, and the library decoders of
/// distributions (`libdav1d`, `libopenh264` of Fedora `ffmpeg-free`, `libvpx`). The list holds the codecs of the
/// planner, the codecs of the containers of [`DEMUXERS`] (also legacy WMV, FLV, AVI and WAV codecs: they
/// transcode), cover art (`mjpeg`, `png`), the images of REQ-MED-030 and the subtitles of [`subtitle_kind`]. Out: the
/// decoders with a known CVE, `cfhd`, `vvc` and `magicyuv`. `dvdsub` stays: CVE-2026-6385 is
/// in the DVD subtitle parser, which runs without the decoder, and without `dvdsub` each file with a VobSub track
/// fails. `tiff` stays for REQ-MED-030 (CVE-2026-70631 is a leak into the shown image). ffprobe fails for a file with
/// a stream of another codec, so that file does not play.
/// ponytail: add a codec here when a user has a common file that fails; never a decoder with a known CVE.
pub const DECODERS: &str = "h264,libopenh264,hevc,vp8,libvpx,vp9,libvpx-vp9,av1,libdav1d,libaom-av1,\
                            mpeg1video,mpeg2video,mpeg4,msmpeg4,msmpeg4v2,wmv1,wmv2,wmv3,vc1,h263,h263p,flv,vp6,\
                            vp6f,vp6a,theora,dvvideo,ffv1,huffyuv,rawvideo,qtrle,dnxhd,prores,mjpeg,png,tiff,\
                            aac,aac_fixed,aac_latm,mp1,mp1float,mp2float,mp2,mp3float,mp3,opus,libopus,vorbis,\
                            libvorbis,flac,alac,ac3,ac3_fixed,eac3,dca,truehd,mlp,s302m,wmav1,wmav2,wmapro,\
                            wmalossless,wmavoice,amrnb,amrwb,speex,libspeex,nellymoser,adpcm_ms,adpcm_ima_wav,\
                            adpcm_ima_qt,adpcm_swf,adpcm_yamaha,g722,g726,g726le,pcm_s16le,pcm_s16be,pcm_s24le,\
                            pcm_s24be,pcm_s32le,pcm_s32be,pcm_f32le,pcm_f32be,pcm_f64le,pcm_u8,pcm_alaw,pcm_mulaw,\
                            pcm_bluray,pcm_dvd,subrip,srt,ass,ssa,webvtt,mov_text,text,pgssub,dvdsub,dvbsub,cc_dec,\
                            libzvbi_teletextdec";

/// The demuxers of side-car subtitles (REQ-MED-021). `srtdec.c`, `assdec.c`, `webvttdec.c` and `subtitles.c` call
/// no `io_open`. They are not in [`DEMUXERS`]: a media probe has no fixed demuxer, and a text file with a media
/// name must fail there. A run with one of them has only that one in its whitelist. Never `vobsub`: it
/// opens the `.sub` file that belongs to an `.idx` file.
pub const SUBTITLE_DEMUXERS: [&str; 3] = ["srt", "ass", "webvtt"];

/// The demuxers of PNG, WebP and GIF images (REQ-MED-030), each with the one decoder that it needs. They are not in
/// [`DEMUXERS`], and the WebP and GIF decoders are not in [`DECODERS`]: only a file with the first bytes of the format
/// gets them, and such a run has no other demuxer and no other decoder in its whitelists. They read only their input
/// (`img2dec.c`, `is_pipe`). `webp` stays for the same reason as `tiff` in [`DECODERS`]: CVE-2026-125098 is a leak into
/// the shown image. The decoder does not initialise the alpha plane for a short `ALPH` chunk (fixed in ffmpeg 7.1.6 and
/// 9.1).
pub const IMAGE_DEMUXERS: [(&str, &str); 3] = [
    ("png_pipe", "png"),
    ("webp_pipe", "webp"),
    ("gif_pipe", "gif"),
];

/// The input options of the encode run of a slideshow (B5), before `-i` [`INPUT`]: raw 4:2:0 frames of `w` × `h` at
/// `rate` frames/s, which the daemon checked and writes into the pipe. `rawvideo` is alone in both whitelists: the run
/// parses nothing, the bytes are the pixels.
pub fn raw_input_args((w, h): (u32, u32), rate: u32) -> Vec<String> {
    let mut a: Vec<String> = [
        "-protocol_whitelist",
        INPUT_PROTOCOL,
        "-format_whitelist",
        "rawvideo",
        "-codec_whitelist",
        "rawvideo",
    ]
    .map(Into::into)
    .into();
    #[cfg(windows)]
    a.extend(["-fd".into(), "0".into()]);
    a.extend(
        [
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            &format!("{w}x{h}"),
            "-framerate",
            &rate.to_string(),
        ]
        .map(Into::into),
    );
    a
}

/// The `ffmpeg` demuxer for a container, one of [`DEMUXERS`].
pub fn demuxer(c: Container) -> Option<&'static str> {
    Some(match c {
        Container::Mp4 => "mov",
        Container::WebM | Container::Matroska => "matroska",
        Container::Mp2t => "mpegts",
        Container::Ogg => "ogg",
        Container::Mp3 => "mp3",
        Container::Wav => "wav",
        Container::Flac => "flac",
        Container::Avi => "avi",
        Container::Mpeg => "mpeg",
        Container::Asf => "asf",
        Container::Flv => "flv",
        Container::Other => return None,
    })
}

/// Runs `ffprobe` with `args` on a file that `sources` opened and checked, and returns its standard output. ffprobe
/// gets the file as stdin and reads it through [`INPUT`], so it never opens the path again (B1, B5). `args` must
/// hold [`input_args`].
/// The output is at most [`MAX_PROBE_OUTPUT`] bytes; more is [`ProbeError::Failed`].
pub async fn run_ffprobe(
    file: &File,
    ffprobe: &Path,
    args: &[String],
) -> Result<String, ProbeError> {
    let mut cmd = command_on(ffprobe, Job::Probe, file).map_err(ProbeError::from_spawn)?;
    cmd.args(["-v", "error"])
        .args(args)
        .args(["-i", INPUT])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = spawn_confined(&mut cmd, Job::Probe).map_err(ProbeError::from_spawn)?;
    let mut stdout = child.stdout.take().ok_or(ProbeError::Failed)?;
    let run = async {
        let mut out = Vec::new();
        (&mut stdout)
            .take(MAX_PROBE_OUTPUT + 1)
            .read_to_end(&mut out)
            .await?;
        if out.len() as u64 > MAX_PROBE_OUTPUT {
            // `kill_on_drop` ends ffprobe.
            return Err(ProbeError::Failed);
        }
        Ok((child.wait().await?, out))
    };
    let (status, out) = tokio::time::timeout(PROBE_TIMEOUT, run)
        .await
        .map_err(|_| ProbeError::Timeout)??;
    if !status.success() {
        tracing::debug!("ffprobe failed: {status}");
        return Err(ProbeError::Failed);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Runs `ffmpeg -v error -nostdin` with `args` on a file that `sources` opened and checked (standard input), and
/// returns its standard output: an unnamed file in `$XDG_RUNTIME_DIR` (`O_TMPFILE`, mode 0600). `args` holds the
/// input options of [`input_args`], `-i` [`INPUT`] and the output options. An empty output is a failure.
pub async fn run_ffmpeg_to_file(
    input: &File,
    ffmpeg: &Path,
    job: Job<'_>,
    args: &[String],
    limit: Duration,
) -> Result<File, TranscodeError> {
    let runtime = transcode::runtime_dir().ok_or(TranscodeError::NoRuntimeDir)?;
    #[cfg(windows)]
    std::fs::create_dir_all(&runtime)?;
    let out = tempfile::tempfile_in(runtime)?;
    let mut cmd = command_on(ffmpeg, job, input).map_err(TranscodeError::from_spawn)?;
    cmd.args(["-v", "error", "-nostdin"])
        .args(args)
        .stdout(Stdio::from(out.try_clone()?))
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = spawn_confined(&mut cmd, job).map_err(TranscodeError::from_spawn)?;
    let st = tokio::time::timeout(limit, child.wait())
        .await
        .map_err(|_| TranscodeError::Timeout)??;
    if !st.success() || out.metadata()?.len() == 0 {
        tracing::debug!("ffmpeg failed or gave no output: {st}");
        return Err(TranscodeError::Failed);
    }
    Ok(out)
}

/// Probes a media file (REQ-MED-001). A file in a format outside [`DEMUXERS`] fails.
pub async fn probe(file: &File, ffprobe: &Path) -> Result<Probe, ProbeError> {
    let mut args = input_args(None, MAX_PIXELS);
    args.extend(["-print_format", "json", "-show_entries", ENTRIES].map(Into::into));
    parse(&run_ffprobe(file, ffprobe, &args).await?)
}

fn container(format_name: &str, video: Option<VideoCodec>, audio: Option<AudioCodec>) -> Container {
    match format_name {
        "mov,mp4,m4a,3gp,3g2,mj2" => Container::Mp4,
        // ffprobe gives one name for both. A file with only WebM codecs plays as WebM.
        "matroska,webm" => {
            let v = video
                .is_none_or(|c| matches!(c, VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::Av1));
            let a = audio.is_none_or(|c| matches!(c, AudioCodec::Opus | AudioCodec::Vorbis));
            if v && a && (video.is_some() || audio.is_some()) {
                Container::WebM
            } else {
                Container::Matroska
            }
        }
        "mpegts" => Container::Mp2t,
        "ogg" => Container::Ogg,
        "mp3" => Container::Mp3,
        "wav" => Container::Wav,
        "flac" => Container::Flac,
        "avi" => Container::Avi,
        "mpeg" => Container::Mpeg,
        "asf" => Container::Asf,
        "flv" => Container::Flv,
        _ => Container::Other,
    }
}

fn video_codec(name: &str) -> VideoCodec {
    match name {
        "h264" => VideoCodec::H264,
        "hevc" => VideoCodec::Hevc,
        "vp8" => VideoCodec::Vp8,
        "vp9" => VideoCodec::Vp9,
        "av1" => VideoCodec::Av1,
        _ => VideoCodec::Other,
    }
}

fn audio_codec(name: &str) -> AudioCodec {
    match name {
        "aac" => AudioCodec::Aac,
        "mp3" => AudioCodec::Mp3,
        "opus" => AudioCodec::Opus,
        "vorbis" => AudioCodec::Vorbis,
        "flac" => AudioCodec::Flac,
        "ac3" => AudioCodec::Ac3,
        "eac3" => AudioCodec::Eac3,
        n if n.starts_with("pcm_") => AudioCodec::Pcm,
        _ => AudioCodec::Other,
    }
}

fn subtitle_kind(name: &str) -> Option<SubtitleKind> {
    match name {
        "subrip" | "ass" | "ssa" | "webvtt" | "mov_text" | "text" => Some(SubtitleKind::Text),
        "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" => Some(SubtitleKind::Picture),
        _ => None,
    }
}

/// "30000/1001" → 30.
fn fps(rate: &str) -> Option<u32> {
    let (n, d) = rate.split_once('/')?;
    let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
    let f = (n / d).round();
    (f.is_finite() && f > 0.0 && f < 10_000.0).then_some(f as u32)
}

fn bit_depth(s: &Value) -> u8 {
    if let Some(d) = s["bits_per_raw_sample"]
        .as_str()
        .and_then(|d| d.parse().ok())
    {
        return d;
    }
    let pix = s["pix_fmt"].as_str().unwrap_or_default();
    if pix.contains("p12") {
        12
    } else if pix.contains("p10") {
        10
    } else {
        8
    }
}

fn num_u32(v: &Value) -> Option<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok())
}

/// Parses the JSON of [`probe`]. Missing fields become "unknown", not errors. A video with no size, or with more
/// than [`MAX_PIXELS`], is refused: over `-max_pixels`, ffprobe gives the size 0 × 0.
pub fn parse(json: &str) -> Result<Probe, ProbeError> {
    let v: Value = serde_json::from_str(json).map_err(|e| ProbeError::Parse(e.to_string()))?;
    let streams = v["streams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let of = |kind: &'static str| streams.iter().filter(move |s| s["codec_type"] == kind);
    let name = |s: &Value| s["codec_name"].as_str().unwrap_or_default().to_owned();

    // Cover art is a video stream with attached_pic = 1. It is not the video.
    let video = of("video")
        .find(|s| s["disposition"]["attached_pic"] != 1)
        .map(|s| {
            let codec = video_codec(&name(s));
            let level = s["level"]
                .as_i64()
                .filter(|l| *l > 0)
                .and_then(|l| u32::try_from(l).ok());
            VideoStream {
                codec,
                profile: s["profile"].as_str().map(str::to_owned),
                // HEVC: ffprobe gives level × 30, the plan wants level × 10.
                level: level.map(|l| if codec == VideoCodec::Hevc { l / 3 } else { l }),
                bit_depth: bit_depth(s),
                width: num_u32(&s["width"]).unwrap_or(0),
                height: num_u32(&s["height"]).unwrap_or(0),
                fps: s["avg_frame_rate"]
                    .as_str()
                    .and_then(fps)
                    .or_else(|| s["r_frame_rate"].as_str().and_then(fps))
                    .unwrap_or(0),
                // Matroska gives it only as a tag "HH:MM:SS.nnnnnnnnn".
                duration: s["duration"]
                    .as_str()
                    .and_then(|d| d.parse().ok())
                    .or_else(|| s["tags"]["DURATION"].as_str().and_then(clock))
                    .filter(|d: &f64| d.is_finite() && *d >= 0.0),
            }
        });
    if video.as_ref().is_some_and(|v| {
        let px = u64::from(v.width) * u64::from(v.height);
        px == 0 || px > MAX_PIXELS
    }) {
        return Err(ProbeError::TooLarge);
    }
    let audio = of("audio").next().map(|s| audio_codec(&name(s)));
    let tag = |s: &Value, t: &str| s["tags"][t].as_str().map(str::to_owned);
    let subtitles = of("subtitle")
        .zip(0..)
        .filter_map(|(s, index)| {
            Some(Subtitle {
                index,
                kind: subtitle_kind(&name(s))?,
                language: tag(s, "language"),
                title: tag(s, "title"),
            })
        })
        .collect();
    let format_name = v["format"]["format_name"].as_str().unwrap_or_default();
    Ok(Probe {
        container: container(format_name, video.as_ref().map(|s| s.codec), audio),
        video,
        audio,
        subtitles,
        duration: v["format"]["duration"]
            .as_str()
            .and_then(|d| d.parse().ok())
            .filter(|d: &f64| d.is_finite() && *d >= 0.0),
        bitrate: v["format"]["bit_rate"]
            .as_str()
            .and_then(|b| b.parse().ok()),
    })
}

/// Seconds of a clock time "HH:MM:SS.fff".
fn clock(t: &str) -> Option<f64> {
    let mut p = t.splitn(3, ':');
    let h: f64 = p.next()?.parse().ok()?;
    let m: f64 = p.next()?.parse().ok()?;
    let s: f64 = p.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

/// The MIME type that the receiver gets for a direct-play file.
pub fn mime(p: &Probe) -> &'static str {
    let video = p.video.is_some();
    match (p.container, video) {
        (Container::Mp4, true) => "video/mp4",
        (Container::Mp4, false) => "audio/mp4",
        (Container::WebM, true) => "video/webm",
        (Container::WebM, false) => "audio/webm",
        (Container::Matroska, _) => "video/x-matroska",
        (Container::Mp2t, _) => "video/mp2t",
        (Container::Ogg, _) => "audio/ogg",
        (Container::Mp3, _) => "audio/mpeg",
        (Container::Wav, _) => "audio/wav",
        (Container::Flac, _) => "audio/flac",
        (Container::Avi, _) => "video/x-msvideo",
        (Container::Mpeg, _) => "video/mpeg",
        (Container::Asf, _) => "video/x-ms-asf",
        (Container::Flv, _) => "video/x-flv",
        (Container::Other, _) => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real output of ffprobe 8.1.3 with ENTRIES, for a 320x240 H.264 + AAC MP4 made by ffmpeg.
    const MP4: &str = r#"{"streams":[{"codec_name":"h264","profile":"High","codec_type":"video","width":320,
        "height":240,"pix_fmt":"yuv420p","level":13,"r_frame_rate":"25/1","avg_frame_rate":"25/1",
        "bits_per_raw_sample":"8","duration":"0.960000","disposition":{"attached_pic":0}},{"codec_name":"aac","profile":"LC",
        "codec_type":"audio","r_frame_rate":"0/0","avg_frame_rate":"0/0","disposition":{"attached_pic":0}}],
        "format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"1.000000","bit_rate":"148256"}}"#;
    // The same for an HEVC Main 10 MKV at 23.976 fps, with a PGS, a teletext and an SRT track added by hand.
    const MKV: &str = r#"{"streams":[{"codec_name":"hevc","profile":"Main 10","codec_type":"video","width":320,
        "height":240,"pix_fmt":"yuv420p10le","level":60,"r_frame_rate":"24000/1001",
        "avg_frame_rate":"24000/1001","disposition":{"attached_pic":0}},
        {"codec_name":"hdmv_pgs_subtitle","codec_type":"subtitle"},{"codec_name":"dvb_teletext","codec_type":"subtitle"},
        {"codec_name":"subrip","codec_type":"subtitle","tags":{"language":"eng","title":"Forced"}}],
        "format":{"format_name":"matroska,webm","bit_rate":"60675"}}"#;

    /// REQ-ARC-007, fail closed: without `bwrap`, or with a `bwrap` whose test run fails, no
    /// sandbox is an error, never a plain command. The error reaches the probe as `NoSandbox`.
    #[cfg(unix)]
    #[test]
    fn ut_arc_007_no_sandbox_fails_closed() {
        let missing = detect(|n| if n == "bwrap" { None } else { find(n) });
        assert_eq!(missing.err().as_deref(), Some("bwrap is not installed"));
        // Control for the next case: `false` is there, and it fails each run.
        let fails = find("false");
        assert!(fails.is_some(), "false is not installed");
        let broken = detect(|n| if n == "bwrap" { fails.clone() } else { find(n) });
        let why = broken.err().unwrap_or_default();
        assert!(why.starts_with("bwrap does not work here"), "{why}");
        let e = ProbeError::from_spawn(std::io::Error::other(NoSandbox(why.clone())));
        assert!(matches!(e, ProbeError::NoSandbox(w) if w == why));
        let e = TranscodeError::from_spawn(std::io::Error::other(NoSandbox(why.clone())));
        assert!(matches!(e, TranscodeError::NoSandbox(w) if w == why));
    }

    /// A `prlimit` outside the system folders is visible in the sandbox at its path, so its
    /// test run does not fail. A tool in `/usr` gets no bind.
    #[cfg(unix)]
    #[test]
    fn ut_arc_007_prlimit_outside_usr_is_bound() {
        let p = PathBuf::from("/home/u/.local/bin/prlimit");
        let s = Sandbox {
            bwrap: Some("/usr/bin/bwrap".into()),
            prlimit: Some(p.clone()),
            no_userns: true,
            ro_input: false,
        };
        let a = argv(&s, Path::new("/usr/bin/ffprobe"), Job::Probe);
        let bound = |t: &Path| {
            a.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == t && w[2] == t)
        };
        assert!(bound(&p), "{a:?}");
        assert!(!bound(Path::new("/usr/bin/ffprobe")), "{a:?}");
        // The bind comes before `--`, and prlimit runs after it.
        let end = a.iter().position(|x| x == "--").unwrap_or(0);
        assert_eq!(a.get(end + 1), Some(&p.into_os_string()));
    }

    /// The Matroska tag of the video stream duration.
    #[test]
    fn video_duration_from_the_matroska_tag() {
        assert_eq!(clock("00:00:41.000000000"), Some(41.0));
        assert_eq!(clock("01:02:03.5"), Some(3723.5));
        assert_eq!(clock("41.0"), None);
    }

    #[test]
    fn ut_med_001_mp4_h264_aac() -> Result<(), ProbeError> {
        let p = parse(MP4)?;
        assert_eq!(p.container, Container::Mp4);
        assert_eq!(
            p.video,
            Some(VideoStream {
                codec: VideoCodec::H264,
                profile: Some("High".into()),
                level: Some(13),
                bit_depth: 8,
                width: 320,
                height: 240,
                fps: 25,
                duration: Some(0.96),
            })
        );
        assert_eq!(p.audio, Some(AudioCodec::Aac));
        assert_eq!((p.bitrate, p.duration), (Some(148_256), Some(1.0)));
        assert_eq!(mime(&p), "video/mp4");
        Ok(())
    }

    #[test]
    fn ut_med_001_mkv_hevc_10bit_subtitles() -> Result<(), ProbeError> {
        let p = parse(MKV)?;
        assert_eq!(p.container, Container::Matroska);
        let v = p.video.ok_or(ProbeError::Failed)?;
        assert_eq!(
            (v.codec, v.level, v.bit_depth, v.fps),
            (VideoCodec::Hevc, Some(20), 10, 24)
        );
        assert_eq!(p.audio, None);
        let kinds: Vec<_> = p.subtitles.iter().map(|s| (s.index, s.kind)).collect();
        // Teletext is not in the list, but it counts for the index of `0:s:N`.
        assert_eq!(kinds, [(0, SubtitleKind::Picture), (2, SubtitleKind::Text)]);
        assert_eq!(
            (
                p.subtitles[1].language.as_deref(),
                p.subtitles[1].title.as_deref()
            ),
            (Some("eng"), Some("Forced"))
        );
        Ok(())
    }

    #[test]
    fn ut_med_001_webm_cover_art_and_garbage() -> Result<(), ProbeError> {
        let webm = r#"{"streams":[{"codec_type":"video","codec_name":"vp9","level":-99,"width":2,"height":2},
            {"codec_type":"audio","codec_name":"opus"}],"format":{"format_name":"matroska,webm"}}"#;
        let p = parse(webm)?;
        assert_eq!(p.container, Container::WebM);
        assert_eq!(p.video.map(|v| v.level), Some(None));
        // An MP3 with cover art has no video stream.
        let mp3 = r#"{"streams":[{"codec_type":"audio","codec_name":"mp3"},
            {"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}}],
            "format":{"format_name":"mp3"}}"#;
        let p = parse(mp3)?;
        assert_eq!(
            (mime(&p), p.container, p.video),
            ("audio/mpeg", Container::Mp3, None)
        );
        assert!(matches!(parse("not json"), Err(ProbeError::Parse(_))));
        // Over -max_pixels the size is 0 × 0. Without the limit, the size is too large.
        for (w, h) in [(0, 0), (1920, 0), (16000, 16000)] {
            let big = format!(
                r#"{{"streams":[{{"codec_type":"video","codec_name":"h264","width":{w},"height":{h}}}]}}"#
            );
            assert!(matches!(parse(&big), Err(ProbeError::TooLarge)), "{w}x{h}");
        }
        let empty = parse("{}")?;
        assert_eq!(
            (empty.container, empty.video, empty.audio),
            (Container::Other, None, None)
        );
        Ok(())
    }

    #[test]
    fn b5_only_known_demuxers() {
        let list: Vec<&str> = DEMUXERS.split(',').collect();
        for bad in ["hls", "concat", "dash", "vobsub", "image2", "image2pipe"] {
            assert!(!list.contains(&bad), "{bad}");
        }
        assert_eq!(demuxer(Container::Other), None);
        for c in [
            Container::Mp4,
            Container::WebM,
            Container::Matroska,
            Container::Mp2t,
            Container::Ogg,
            Container::Mp3,
            Container::Wav,
            Container::Flac,
            Container::Avi,
            Container::Mpeg,
            Container::Asf,
            Container::Flv,
        ] {
            assert!(demuxer(c).is_some_and(|d| list.contains(&d)), "{c:?}");
        }
        for (name, c) in [
            ("avi", Container::Avi),
            ("mpeg", Container::Mpeg),
            ("asf", Container::Asf),
            ("flv", Container::Flv),
        ] {
            assert_eq!(container(name, None, None), c);
        }
    }

    /// B5: a DASH manifest names another local file. ffprobe must refuse the format before it opens that
    /// file.
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn b5_probe_refuses_a_dash_manifest() -> Result<(), ProbeError> {
        let dir = tempfile::tempdir()?;
        let mp4 = dir.path().join("other.mp4");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=160x120:rate=25",
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&mp4)
            .status()?
            .success();
        assert!(ok, "ffmpeg (with libx264) must be installed");
        let mpd = dir.path().join("a.mkv");
        std::fs::write(
            &mpd,
            format!(
                r#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT1S" minBufferTime="PT1S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011"><Period><AdaptationSet mimeType="video/mp4"><Representation id="1" bandwidth="1000" codecs="avc1.64000c"><BaseURL>file://{}</BaseURL><SegmentBase/></Representation></AdaptationSet></Period></MPD>"#,
                mp4.display()
            ),
        )?;
        // Control: without the list, ffprobe reads the other file through the manifest.
        let open = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-show_entries",
                "stream=codec_name",
            ])
            .args(["-of", "csv=p=0", "-i", "file:/proc/self/fd/0"])
            .stdin(File::open(&mpd)?)
            .output()?;
        let out = String::from_utf8_lossy(&open.stdout).into_owned();
        assert!(
            out.contains("h264"),
            "the control must read the other file: {out}"
        );
        let r = probe(&File::open(&mpd)?, Path::new("ffprobe")).await;
        assert!(matches!(r, Err(ProbeError::Failed)), "{r:?}");
        Ok(())
    }

    /// Tags make the ffprobe output large (a control character is 6 bytes in JSON). The
    /// daemon reads at most [`MAX_PROBE_OUTPUT`] of it.
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn b5_probe_output_is_bounded() -> Result<(), ProbeError> {
        let dir = tempfile::tempdir()?;
        let srt = dir.path().join("a.srt");
        std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:01,000\nHi\n")?;
        let mkv = dir.path().join("a.mkv");
        let title = format!("title={}", "\u{1}".repeat(100_000));
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=64x64:d=1",
        ]);
        for _ in 0..3 {
            cmd.arg("-i").arg(&srt);
        }
        cmd.args(["-map", "0"]);
        for n in 0..3 {
            cmd.args(["-map", &format!("{}:s", n + 1)]);
            cmd.arg(format!("-metadata:s:s:{n}")).arg(&title);
        }
        let ok = cmd
            .args(["-c:v", "libx264", "-c:s", "srt"])
            .arg(&mkv)
            .status()?
            .success();
        assert!(ok, "ffmpeg could not make the file");
        let r = probe(&File::open(&mkv)?, Path::new("ffprobe")).await;
        assert!(
            matches!(r, Err(ProbeError::Failed)),
            "{:?}",
            r.map(|p| p.subtitles.len())
        );
        Ok(())
    }

    /// A side-car run has only its own demuxer in the whitelist.
    #[test]
    fn b5_subtitle_demuxer_whitelist() {
        let a = input_args(Some("srt"), 1).join(" ");
        assert!(a.contains("-format_whitelist srt "), "{a}");
        let a = input_args(Some("matroska"), 1).join(" ");
        assert!(a.contains(&format!("-format_whitelist {DEMUXERS} ")), "{a}");
        assert!(!DEMUXERS.split(',').any(|d| SUBTITLE_DEMUXERS.contains(&d)));
    }

    /// A PNG or WebP run has only its own demuxer and decoder in the whitelists.
    #[test]
    fn b5_image_demuxer_whitelist() {
        for (d, c) in IMAGE_DEMUXERS {
            let a = input_args(Some(d), 1).join(" ");
            let want = format!("-format_whitelist {d} -codec_whitelist {c} ");
            assert!(a.contains(&want), "{a}");
            assert!(!DEMUXERS.split(',').any(|x| x == d), "{d}");
        }
    }

    /// The subtitle demuxers are only for side-car files. An SRT file with a media name is
    /// not media: the probe refuses it.
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn b5_probe_refuses_a_subtitle_file() -> Result<(), ProbeError> {
        let dir = tempfile::tempdir()?;
        let mkv = dir.path().join("film.mkv");
        std::fs::write(&mkv, "1\n00:00:00,000 --> 00:00:01,000\nHello\n")?;
        let r = probe(&File::open(&mkv)?, Path::new("ffprobe")).await;
        assert!(matches!(r, Err(ProbeError::Failed)), "{r:?}");
        Ok(())
    }

    /// The exit code, the largest resident memory in MB of `argv`, with `input` on stdin, and whether the tool said
    /// "Cannot allocate memory". `python3` runs the
    /// tool and waits for it, so `RUSAGE_CHILDREN` holds the tool. With a `job`, `python3` runs in the sandbox of
    /// that job and the tool gets the same limits: outside, `RUSAGE_CHILDREN` does not see through the PID
    /// namespace of `bwrap` (12 MB for a transcode of 1.5 GB).
    #[cfg(feature = "it")]
    fn max_rss(job: Option<Job>, argv: &[&str], input: &Path) -> std::io::Result<(i32, u64, bool)> {
        let mut c = match job {
            Some(j) => command(Path::new("/usr/bin/python3"), j)?,
            None => tokio::process::Command::new("/usr/bin/python3"),
        };
        let out = c
            .as_std_mut()
            .args([
                "-I",
                "-c",
                "import resource,subprocess,sys\n\
                 r=subprocess.run(sys.argv[1:],stdout=subprocess.DEVNULL,stderr=subprocess.PIPE)\n\
                 print(r.returncode,resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss//1024,\
                 int(b'Cannot allocate memory' in r.stderr))",
            ])
            .args(argv)
            .stdin(File::open(input)?)
            .output()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut w = text
            .split_whitespace()
            .map(|t| t.parse::<i64>().unwrap_or(-1));
        Ok((
            w.next().unwrap_or(-1) as i32,
            w.next().unwrap_or(-1).max(0) as u64,
            w.next() == Some(1),
        ))
    }

    /// REQ-ARC-007, B5: an `iloc` box declares 268 435 440 items. ffprobe asks for 2 GB for them. In the
    /// sandbox, the allocation fails and ffprobe stays small. ffmpeg 9 refuses more items than the box has bytes, so
    /// the box is that large: a sparse file of 256 MiB with 87 bytes of data (the control takes 2 GB).
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn it_arc_007_iloc_bomb_fails_in_the_memory_limit() -> Result<(), ProbeError> {
        // A box with the size `size`. Only its first bytes are in `body`: the file end gives the rest as zeros.
        fn b(t: &[u8], body: &[u8], size: u32) -> Vec<u8> {
            [&size.to_be_bytes()[..], t, body].concat()
        }
        fn full(t: &[u8], v: u8, body: &[u8], size: u32) -> Vec<u8> {
            b(t, &[&[v, 0, 0, 0][..], body].concat(), size)
        }
        let items: u32 = 268_435_440;
        let hdlr_body = [&[0; 4][..], b"pict", &[0; 13]].concat();
        let hdlr = full(b"hdlr", 0, &hdlr_body, 12 + hdlr_body.len() as u32);
        let iloc_size = items + 1024;
        let iloc = full(
            b"iloc",
            2,
            &[&[0x44, 0x00][..], &items.to_be_bytes()].concat(),
            iloc_size,
        );
        let meta_size = 12 + hdlr.len() as u32 + iloc_size;
        let file = [
            b(b"ftyp", b"heic\0\0\0\0mif1heic", 24),
            full(b"meta", 0, &[hdlr, iloc].concat(), meta_size),
        ]
        .concat();
        assert_eq!(file.len(), 87);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a.heic");
        let f = File::create(&path)?;
        std::io::Write::write_all(&mut &f, &file)?;
        f.set_len(24 + u64::from(meta_size))?;
        drop(f);
        let args = [
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov",
            "-show_entries",
            "stream",
            "-i",
            INPUT,
        ];
        // Control: without the sandbox, ffprobe takes the memory.
        let argv: Vec<&str> = std::iter::once("ffprobe").chain(args).collect();
        let (_, rss, _) = max_rss(None, &argv, &path)?;
        assert!(
            rss > 1500,
            "the control must take more than 1.5 GB: {rss} MB"
        );
        let (code, rss, enomem) = max_rss(Some(Job::Probe), &argv, &path)?;
        assert!(code != 0 && rss < 200 && enomem, "exit {code}, {rss} MB");
        // Control of the measure in the sandbox: a normal probe of the same tool shows its own memory.
        let mkv = dir.path().join("a.mkv");
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=1920x1080:d=1",
                "-c:v",
                "ffv1",
            ])
            .arg(&mkv)
            .status()?
            .success();
        assert!(made);
        let decode = [
            "ffmpeg", "-v", "error", "-nostdin", "-i", INPUT, "-f", "null", "-",
        ];
        let (code, inside, _) = max_rss(Some(Job::Image), &decode, &mkv)?;
        assert!(
            code == 0 && inside > 20,
            "the measure in the sandbox sees the tool: exit {code}, {inside} MB"
        );
        let r = probe(&File::open(&path)?, Path::new("ffprobe")).await;
        assert!(matches!(r, Err(ProbeError::Failed)), "{r:?}");
        Ok(())
    }

    /// REQ-ARC-007: frames that queue with no end stop at the address space limit with "Cannot
    /// allocate memory". A queue below the limit takes its memory and works. The test limit is 2 GiB, so the test
    /// needs less than 2 GB of memory; `it_arc_007_4k_transcode_in_the_sandbox` checks the transcode limit.
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn it_arc_007_transcode_limit_stops_a_frame_queue() -> Result<(), ProbeError> {
        // 1024 × 1024 in 4:4:4 is 3 MiB for each frame; `noise` makes each frame new, `loop` keeps them.
        let queue = |frames: u32| {
            format!(
                "color=s=1024x1024:r=25:d=60,format=yuv444p,noise=alls=1:allf=t,loop=loop=1:size={frames}"
            )
        };
        let run = |graph: &str| {
            let argv = [
                "ffmpeg", "-v", "error", "-nostdin", "-f", "lavfi", "-i", graph, "-f", "null", "-",
            ];
            max_rss(Some(Job::Test(2 * GIB)), &argv, Path::new("/dev/null"))
        };
        let (code, rss, enomem) = run(&queue(100))?;
        assert!(
            code == 0 && !enomem && rss > 250,
            "100 frames: exit {code}, {rss} MB"
        );
        let (_, rss, enomem) = run(&queue(1000))?;
        assert!(enomem && rss < 2 * 1024, "1000 frames: {rss} MB");
        Ok(())
    }

    /// B5 on Windows: the launcher gets the memory limit, the writable folder of a transcode only, then the tool.
    #[test]
    fn launcher_command_line() {
        let a = |job| {
            launcher_argv(Path::new("L"), Path::new("T"), job)
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(a(Job::Probe), ["L", "--memory", "1073741824", "--", "T"]);
        assert_eq!(
            a(Job::Transcode(Path::new("D"))),
            ["L", "--memory", "6442450944", "--write", "D", "--", "T"]
        );
        let p = |s: &str| plain_path(s.into()).to_string_lossy().into_owned();
        assert_eq!(p(r"\\?\C:\ffmpeg\ffmpeg.exe"), r"C:\ffmpeg\ffmpeg.exe");
        for keep in [
            r"\\?\UNC\server\share\ffmpeg.exe",
            r"C:\ffmpeg.exe",
            r"\\?\C:",
        ] {
            assert_eq!(p(keep), keep);
        }
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(p(&long), long);
    }

    /// REQ-ARC-007, B5: in the sandbox, a tool cannot read `$HOME`, cannot see `$XDG_RUNTIME_DIR` (the session bus
    /// socket), cannot write the system folders and has no network. A transcode can write its own folder only.
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn it_arc_007_sandbox_hides_home_and_the_runtime_dir() -> Result<(), ProbeError> {
        let s = sandbox().map_err(|e| std::io::Error::other(NoSandbox(e)))?;
        assert!(
            s.bwrap.is_some() && s.prlimit.is_some(),
            "bwrap and prlimit must be installed"
        );
        let run = |job: Job, script: &str| -> std::io::Result<bool> {
            let mut c = command(Path::new("sh"), job)?;
            c.args(["-c", script]);
            Ok(c.as_std_mut().stdin(Stdio::null()).status()?.success())
        };
        let home = std::env::var("HOME").map_err(|_| ProbeError::Failed)?;
        let rt = std::env::var("XDG_RUNTIME_DIR").map_err(|_| ProbeError::Failed)?;
        // A file of the test in $HOME; it goes at the end of the test.
        let secret = tempfile::Builder::new()
            .prefix(".sjurygg-test-")
            .tempfile_in(&home)?;
        let read = format!("cat {} >/dev/null", secret.path().display());
        // Control: without the sandbox, the same script reads the file and sees the runtime folder.
        let plain = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .status()
                .is_ok_and(|s| s.success())
        };
        assert!(plain(&read) && plain(&format!("test -d {rt}")));
        // Control: the sandbox runs the tool; each refusal below is the sandbox.
        assert!(run(Job::Probe, "true")?, "the sandbox does not run");
        assert!(!run(Job::Probe, &read)?, "$HOME is readable");
        assert!(
            !run(
                Job::Probe,
                &format!("ls {rt}/ >/dev/null 2>&1 && test -n \"$(ls -A {rt})\"")
            )?,
            "$XDG_RUNTIME_DIR is visible"
        );
        // No writable tmpfs, which would be memory outside the address space limit.
        for d in ["/usr", "/", "/dev", "/dev/shm", "/tmp"] {
            assert!(
                !run(Job::Probe, &format!("echo x > {d}/w 2>/dev/null"))?,
                "{d} is writable"
            );
        }
        // Only `lo`. The check fails when /proc/net/dev is missing.
        assert!(
            run(
                Job::Probe,
                "test \"$(tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' ')\" = lo"
            )?,
            "a network other than lo"
        );
        // An empty environment, PATH only (and the VAAPI variables when they are set).
        assert!(
            run(
                Job::Probe,
                "test -z \"$(env | grep -v -e '^PATH=/usr/bin:/bin$' -e '^PWD=/$' -e '^SHLVL=' -e '^_=' -e '^LIBVA_')\""
            )?,
            "the environment is not empty"
        );
        // No new user namespace.
        assert!(
            !run(Job::Probe, "unshare -U true 2>/dev/null")?,
            "a user namespace"
        );
        // Point 12: only the descriptors 0, 1 and 2 reach the tool.
        let mut c = command(Path::new("sh"), Job::Probe)?;
        let out = c
            // `; true`: sh stays the parent, so `$$` is sh, not `ls` with its own folder descriptor.
            .args(["-c", "ls /proc/$$/fd; true"])
            .stdin(Stdio::null())
            .output()
            .await?;
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["0", "1", "2"]
        );
        let dir = tempfile::Builder::new()
            .prefix("sjurygg-")
            .tempdir_in(&rt)?;
        let d = dir.path().display();
        assert!(run(
            Job::Transcode(dir.path()),
            &format!("echo x > {d}/s0.ts && ! ls {rt}/bus 2>/dev/null")
        )?);
        assert!(
            !run(Job::Probe, &format!("echo x > {d}/s1.ts 2>/dev/null"))?,
            "a probe can write the folder"
        );
        Ok(())
    }

    /// REQ-ARC-007, B5: a tool in the sandbox reads its input file, but cannot open it for writing, truncate it, or
    /// change its mode, its times or its attributes, by the descriptor or by any path that leads to the file.
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn it_arc_007_input_is_read_only() -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        // One line for the text of the file, then the attacks that work.
        const ATTACK: &str = r#"
import glob, os
print(os.read(0, 9).decode())
me = os.fstat(0)
def t(name, f):
    try:
        f()
        print(name)
    except OSError:
        pass
def same(p):
    try:
        s = os.stat(p)
    except OSError:
        return False
    return (s.st_dev, s.st_ino) == (me.st_dev, me.st_ino)
t("fchmod", lambda: os.fchmod(0, 0o4755))
t("futimens", lambda: os.utime(0, (1, 1)))
t("setxattr", lambda: os.setxattr(0, "user.sjurygg", b"1"))
for p in filter(same, ["/input"] + glob.glob("/proc/[0-9]*/fd/*") + glob.glob("/proc/[0-9]*/root/input")):
    t("open", lambda: os.close(os.open(p, os.O_RDWR)))
    t("chmod", lambda: os.chmod(p, 0o4755))
    t("truncate", lambda: os.truncate(p, 1))
"#;
        let attack = async |file: &File| -> std::io::Result<String> {
            let out = command_on(Path::new("/usr/bin/python3"), Job::Probe, file)?
                .args(["-I", "-c", ATTACK])
                .output()
                .await?;
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a \"b\"\n.mp4");
        std::fs::write(&path, "the media")?;
        let file = File::open(&path)?;
        let state = |f: &File| f.metadata().map(|m| (m.mode(), m.mtime(), m.len()));
        let before = state(&file)?;
        assert_eq!(attack(&file).await?, "the media\n");
        assert_eq!(state(&file)?, before);
        // The open file counts, not its first path: it has a new name, and another file has the old one.
        let moved = dir.path().join("b.mp4");
        std::fs::rename(&path, &moved)?;
        std::fs::write(&path, "the other")?;
        assert_eq!(attack(&file).await?, "the media\n");
        assert_eq!(state(&file)?, before);
        // The opened name goes, and the file keeps another one. `bwrap` cannot mount it, but the tool still reads it.
        // This is the control too: without the mount, the same attacks work.
        std::fs::hard_link(&moved, dir.path().join("link.mp4"))?;
        std::fs::remove_file(&moved)?;
        assert_eq!(file.metadata()?.nlink(), 1);
        let out = attack(&file).await?;
        for a in [
            "the media",
            "fchmod",
            "futimens",
            "open",
            "chmod",
            "truncate",
        ] {
            assert!(out.lines().any(|l| l == a), "{a}: {out}");
        }
        assert_ne!(state(&file)?, before);
        Ok(())
    }

    /// REQ-ARC-007: a `bwrap` without `--ro-bind-fd` is still a sandbox. The tool then gets the descriptor of the input.
    #[cfg(feature = "it")]
    #[test]
    fn it_arc_007_old_bwrap_runs_without_the_input_mount() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join("bwrap");
        crate::transcode::it::script(
            &old,
            "#!/bin/sh\nfor a; do [ \"$a\" = --ro-bind-fd ] && exit 1; done\nexec bwrap \"$@\"\n",
        )?;
        let has = |b: PathBuf| {
            detect(|n| {
                if n == "bwrap" {
                    Some(b.clone())
                } else {
                    find(n)
                }
            })
            .map(|s| s.ro_input)
        };
        assert_eq!(has(old), Ok(false));
        // The control: the installed one has the option.
        assert_eq!(find("bwrap").map(has), Some(Ok(true)));
        Ok(())
    }

    #[cfg(feature = "it")]
    #[tokio::test]
    async fn ut_med_001_probe_reads_the_open_file() -> Result<(), ProbeError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a.mp4");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=160x120:rate=25",
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()?
            .success();
        assert!(ok, "ffmpeg (with libx264) must be installed");
        let file = File::open(&path)?;
        // The path is gone; the open file is probed.
        std::fs::remove_file(&path)?;
        let p = probe(&file, Path::new("ffprobe")).await?;
        assert_eq!(
            (p.container, p.video.map(|v| v.codec)),
            (Container::Mp4, Some(VideoCodec::H264))
        );
        // A second run on the same open file reads it from the start too (platform::tool_input).
        let p = probe(&file, Path::new("ffprobe")).await?;
        assert_eq!(p.container, Container::Mp4);
        Ok(())
    }

    /// A decoder that is not in [`DECODERS`] does not open, so ffprobe refuses the
    /// file. CFHD and MagicYUV have known CVEs. Control: the same file with H.264 probes.
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn it_arc_007_codec_whitelist_refuses_other_decoders() -> Result<(), ProbeError> {
        assert!(
            !DECODERS
                .split(',')
                .any(|d| ["cfhd", "magicyuv", "vvc"].contains(&d))
        );
        let dir = tempfile::tempdir()?;
        for (codec, ok) in [("libx264", true), ("cfhd", false), ("magicyuv", false)] {
            let path = dir.path().join(format!("{codec}.mov"));
            let made = std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=1:size=64x64",
                ])
                .args(["-c:v", codec])
                .arg(&path)
                .status()?
                .success();
            assert!(made, "ffmpeg must have {codec}");
            let p = probe(&File::open(&path)?, Path::new("ffprobe")).await;
            assert_eq!(p.is_ok(), ok, "{codec}: {p:?}");
        }
        Ok(())
    }

    /// The codec whitelist: the legacy codecs of WMV, FLV, AVI, WAV, Ogg and MOV files still probe. Each
    /// sample is made by this ffmpeg (encoders that it has); the decoders without an encoder (vp6, wmavoice, amr,
    /// mp1) are not tested.
    #[cfg(feature = "it")]
    #[tokio::test]
    async fn it_arc_007_codec_whitelist_keeps_legacy_codecs() -> Result<(), ProbeError> {
        let dir = tempfile::tempdir()?;
        let v = "testsrc=duration=1:size=176x144";
        let a = "sine=duration=1";
        let samples: [(&str, &str, &str, &[&str]); 30] = [
            ("wmv1", "asf", v, &[]),
            ("wmv2", "asf", v, &[]),
            ("msmpeg4v2", "avi", v, &[]),
            ("msmpeg4", "avi", v, &[]),
            ("h263", "avi", v, &[]),
            ("h263p", "mov", v, &[]),
            ("libtheora", "ogg", v, &[]),
            (
                "dvvideo",
                "avi",
                "testsrc=duration=1:size=720x480",
                &["-pix_fmt", "yuv411p", "-r", "30000/1001"],
            ),
            ("ffv1", "mkv", v, &[]),
            ("huffyuv", "avi", v, &[]),
            ("rawvideo", "avi", v, &["-pix_fmt", "yuv420p"]),
            ("qtrle", "mov", v, &[]),
            (
                "dnxhd",
                "mov",
                "testsrc=duration=1:size=256x120",
                &["-profile:v", "dnxhr_lb", "-pix_fmt", "yuv422p"],
            ),
            ("prores", "mov", v, &[]),
            ("flv", "flv", v, &[]),
            ("wmav1", "asf", a, &["-ar", "44100"]),
            ("wmav2", "asf", a, &["-ar", "44100"]),
            ("adpcm_ms", "wav", a, &[]),
            ("adpcm_ima_wav", "wav", a, &[]),
            ("adpcm_swf", "flv", a, &["-ar", "22050"]),
            ("adpcm_yamaha", "wav", a, &[]),
            ("libspeex", "ogg", a, &["-ar", "16000"]),
            ("nellymoser", "flv", a, &["-ar", "22050"]),
            (
                "s302m",
                "ts",
                a,
                &["-ar", "48000", "-ac", "2", "-strict", "-2"],
            ),
            (
                "mlp",
                "mkv",
                a,
                &["-ar", "48000", "-ac", "2", "-strict", "-2"],
            ),
            (
                "truehd",
                "mkv",
                a,
                &["-ar", "48000", "-ac", "2", "-strict", "-2"],
            ),
            ("mp2", "ts", a, &["-ar", "48000"]),
            ("g722", "wav", a, &["-ar", "16000", "-ac", "1"]),
            ("g726", "wav", a, &["-ar", "8000", "-ac", "1"]),
            ("alac", "mov", a, &[]),
        ];
        let mut failed = Vec::new();
        for (codec, ext, src, extra) in samples {
            let path = dir.path().join(format!("{codec}.{ext}"));
            let kind = if src == a { "-c:a" } else { "-c:v" };
            let made = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", src])
                .args(extra)
                .args([kind, codec])
                .arg(&path)
                .status()?
                .success();
            assert!(made, "ffmpeg must have the encoder {codec}");
            if let Err(e) = probe(&File::open(&path)?, Path::new("ffprobe")).await {
                failed.push(format!("{codec}: {e}"));
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
        Ok(())
    }

    /// The tests T0 to T7 and T10 of the sandbox on Windows (ARCHITECTURE.md, row B5 of the decisions). T8 and T9
    /// are full casts, run by hand on a Windows machine.
    /// Each refusal has its control: the same command, with the same environment (`win::tool_env`), without the
    /// launcher works. Each refusal also shows that the tool ran (exit code not 125, the word `outer`). All files of
    /// the tests are in `%TEMP%`. The tests make the AppContainer profile, so they run only in a Windows test VM:
    /// `cargo test -p sjuryggd t_win_ -- --ignored --test-threads 1`.
    /// The ffmpeg of the tests: `SJURYGG_TEST_FFMPEG`, else `%ProgramFiles%\ffmpeg\bin\ffmpeg.exe` (a static build).
    #[cfg(windows)]
    mod win_sandbox {
        use super::*;
        use sjurygg_win::sandbox::FAILED;
        use std::io::{Read, Write};
        use std::os::windows::process::CommandExt;
        use std::process::Output;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        type R = Result<(), Box<dyn std::error::Error>>;

        /// One test at a time: T10 renames the launcher.
        static LOCK: Mutex<()> = Mutex::new(());

        fn lock() -> std::sync::MutexGuard<'static, ()> {
            LOCK.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        fn system32(name: &str) -> PathBuf {
            let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
            PathBuf::from(root).join("System32").join(name)
        }

        fn ffmpeg() -> PathBuf {
            std::env::var_os("SJURYGG_TEST_FFMPEG").map_or_else(
                || {
                    let pf = std::env::var_os("ProgramFiles")
                        .unwrap_or_else(|| r"C:\Program Files".into());
                    PathBuf::from(pf).join(r"ffmpeg\bin\ffmpeg.exe")
                },
                PathBuf::from,
            )
        }

        /// Runs `c` as the daemon does: [`spawn_confined`] puts the launcher into the outer job, as in the daemon. On
        /// its own thread with its own runtime, so an async test can call it too.
        fn confined(mut c: tokio::process::Command, job: Job<'_>) -> std::io::Result<Output> {
            c.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            std::thread::scope(|s| {
                s.spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(async { spawn_confined(&mut c, job)?.wait_with_output().await })
                })
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the run panicked")))
            })
        }

        /// ffmpeg with the command line `raw`, on the path of the daemon: [`command`] (with its test run) and
        /// [`spawn_confined`].
        fn boxed_ffmpeg(job: Job<'_>, raw: &str) -> std::io::Result<Output> {
            let mut c = command(&ffmpeg(), job)?;
            c.as_std_mut().raw_arg(raw);
            confined(c, job)
        }

        /// A tool that is not ffmpeg with `raw` through the launcher: the command line and the environment of
        /// [`command`], without its `-version` test run: only ffmpeg and ffprobe answer `-version`.
        fn boxed(tool: &Path, job: Job<'_>, raw: &str) -> std::io::Result<Output> {
            let argv = launcher_argv(&win::launcher()?, tool, job);
            let mut c = tokio::process::Command::new(&argv[0]);
            c.args(&argv[1..]).env_clear().envs(win::tool_env());
            c.as_std_mut().raw_arg(raw);
            confined(c, job)
        }

        /// The control: `tool` with `raw` and the same environment, no launcher.
        fn plain(tool: &Path, raw: &str) -> std::io::Result<Output> {
            std::process::Command::new(tool)
                .raw_arg(raw)
                .env_clear()
                .envs(win::tool_env())
                .stdin(Stdio::null())
                .output()
        }

        fn text(o: &Output) -> String {
            String::from_utf8_lossy(&o.stdout).into_owned()
        }

        /// A refusal: the tool ran (not the exit code of the launcher, and it wrote `outer` when `marker`), and
        /// the command failed.
        fn refused(o: &Output, marker: bool) -> bool {
            let ran = o.status.code() != Some(FAILED) && (!marker || text(o).contains("outer"));
            assert!(
                ran,
                "the tool did not run: {:?} {}",
                o.status.code(),
                String::from_utf8_lossy(&o.stderr)
            );
            !o.status.success()
        }

        fn temp(prefix: &str) -> std::io::Result<tempfile::TempDir> {
            tempfile::Builder::new().prefix(prefix).tempdir()
        }

        /// B1: `-version` on the real path of the daemon, for a probe and for a transcode (`--write`), with the
        /// launcher in the outer job.
        #[test]
        #[ignore = "Windows test VM only"]
        fn t_win_00_real_path() -> R {
            let _l = lock();
            let o = boxed_ffmpeg(Job::Probe, "-version")?;
            assert!(
                o.status.success() && text(&o).starts_with("ffmpeg version"),
                "{o:?}"
            );
            let dir = temp("sjurygg-")?;
            let o = boxed_ffmpeg(Job::Transcode(dir.path()), "-version")?;
            assert!(
                o.status.success() && text(&o).starts_with("ffmpeg version"),
                "{o:?}"
            );
            Ok(())
        }

        /// T1: ffmpeg starts in the sandbox, and a copy (a static build) in a user folder four levels down: the ACE
        /// on the exe file is enough, the container can pass the folders above it. ffmpeg in Program Files
        /// is not part of this test.
        #[test]
        #[ignore = "Windows test VM only"]
        fn t_win_01_start() -> R {
            let _l = lock();
            let pf = ffmpeg();
            assert!(
                plain(&pf, "-version")?.status.success(),
                "control: {}",
                pf.display()
            );
            assert!(
                boxed(&pf, Job::Probe, "-version")?.status.success(),
                "{}",
                pf.display()
            );
            let top = temp("sjurygg-t1-")?;
            let deep = top.path().join("a b").join("c").join("d");
            std::fs::create_dir_all(&deep)?;
            let copy = deep.join("ffmpeg.exe");
            std::fs::copy(&pf, &copy)?;
            let o = boxed(&copy, Job::Probe, "-version")?;
            assert!(
                o.status.success(),
                "a static ffmpeg in a user folder: {o:?}"
            );
            Ok(())
        }

        /// T2: the tool cannot read a file of the user.
        #[test]
        #[ignore = "Windows test VM only"]
        fn t_win_02_read() -> R {
            let _l = lock();
            let mut probe = tempfile::Builder::new().prefix("sjurygg-t2-").tempfile()?;
            probe.write_all(b"sjurygg-t2-secret")?;
            probe.flush()?;
            let raw = format!(r#"/c echo outer & type "{}""#, probe.path().display());
            let cmd = system32("cmd.exe");
            assert!(
                text(&plain(&cmd, &raw)?).contains("sjurygg-t2-secret"),
                "control"
            );
            let o = boxed(&cmd, Job::Probe, &raw)?;
            assert!(
                refused(&o, true) && !text(&o).contains("secret"),
                "the user file is readable"
            );
            Ok(())
        }

        /// T3: a transcode writes, renames and deletes in its own folder, and nowhere else (a second `sjurygg-`
        /// folder, another folder of the user). It cannot remove its own folder (no `DELETE` on it).
        ///
        /// The own folder: ffmpeg with the HLS flags of a transcode (`temp_file` renames, `delete_segments`
        /// deletes). Not cmd: in the AppContainer, `ren`, `del` and `dir` of cmd.exe are refused in every
        /// folder (also `System32\drivers\etc`), while a tool that calls the file functions directly works.
        #[test]
        #[ignore = "Windows test VM only"]
        fn t_win_03_write() -> R {
            let _l = lock();
            let rw = temp("sjurygg-")?;
            let other = temp("sjurygg-")?;
            let user = temp("t3-user-")?;
            let cmd = system32("cmd.exe");
            let d = rw.path().display();
            let own = format!(
                r#"-v error -y -f lavfi -i testsrc=d=12:size=320x240:rate=25 -c:v mpeg2video -g 25 -f hls -hls_time 1 -hls_list_size 2 -hls_flags delete_segments+temp_file -hls_segment_filename "{d}\s%d.ts" "{d}\out.m3u8""#
            );
            let o = boxed(&ffmpeg(), Job::Transcode(rw.path()), &own)?;
            assert!(o.status.success(), "own folder: {o:?}");
            let names: std::collections::BTreeSet<String> = std::fs::read_dir(rw.path())?
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect::<Result<_, _>>()?;
            // Written: the list and its last segments. Renamed: no `.tmp` is left. Deleted: `s0.ts` is gone.
            assert!(
                names.contains("out.m3u8")
                    && names.contains("s11.ts")
                    && !names.contains("s0.ts")
                    && !names.iter().any(|n| n.ends_with(".tmp")),
                "own folder: {names:?}"
            );
            for target in [other.path().join("a"), user.path().join("a")] {
                let raw = format!(r#"/c echo outer & echo x>"{}""#, target.display());
                let o = boxed(&cmd, Job::Transcode(rw.path()), &raw)?;
                assert!(
                    refused(&o, true) && !target.exists(),
                    "{} is writable",
                    target.display()
                );
                assert!(
                    plain(&cmd, &raw)?.status.success() && target.exists(),
                    "control"
                );
            }
            // An empty own folder: `rd` fails only for the missing `DELETE`, not because the folder has files.
            let empty = temp("sjurygg-")?;
            let raw = format!(r#"/c echo outer & rd "{}""#, empty.path().display());
            let o = boxed(&cmd, Job::Transcode(empty.path()), &raw)?;
            assert!(
                refused(&o, true) && empty.path().is_dir(),
                "the own folder is removable"
            );
            let gone = temp("sjurygg-")?;
            let raw = format!(r#"/c rd "{}""#, gone.path().display());
            assert!(
                plain(&cmd, &raw)?.status.success() && !gone.path().exists(),
                "control: rd"
            );
            Ok(())
        }

        /// A local HTTP server for T4: it counts the connections and answers 200.
        fn server() -> std::io::Result<(u16, Arc<AtomicUsize>)> {
            let l = std::net::TcpListener::bind("127.0.0.1:0")?;
            let port = l.local_addr()?.port();
            let n = Arc::new(AtomicUsize::new(0));
            let count = n.clone();
            std::thread::spawn(move || {
                for mut s in l.incoming().flatten() {
                    count.fetch_add(1, Ordering::SeqCst);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = s.read(&mut [0; 1024]);
                    let _ = s.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok");
                }
            });
            Ok((port, n))
        }

        /// T4: no network: not the loopback, not `SJURYGG_TEST_REMOTE_URL` (for example a server on the test VM host
        /// behind the gateway), also not through ffmpeg without the protocol whitelist.
        #[test]
        #[ignore = "Windows test VM only"]
        fn t_win_04_network() -> R {
            let _l = lock();
            let (port, n) = server()?;
            let curl = system32("curl.exe");
            let raw = format!("-s -m 5 http://127.0.0.1:{port}/");
            let o = boxed(&curl, Job::Probe, &raw)?;
            assert!(
                refused(&o, false) && n.load(Ordering::SeqCst) == 0,
                "loopback reached"
            );
            assert_eq!(text(&plain(&curl, &raw)?), "ok", "control");
            assert_eq!(n.load(Ordering::SeqCst), 1);
            if let Some(url) = std::env::var_os("SJURYGG_TEST_REMOTE_URL") {
                let raw = format!("-s -f -m 5 {}", url.to_string_lossy());
                assert!(
                    refused(&boxed(&curl, Job::Probe, &raw)?, false),
                    "remote reached"
                );
                assert!(plain(&curl, &raw)?.status.success(), "control: remote");
            }
            let raw = format!("-v error -nostdin -i http://127.0.0.1:{port}/x -f null -");
            let o = boxed_ffmpeg(Job::Probe, &raw)?;
            assert!(
                refused(&o, false) && n.load(Ordering::SeqCst) == 1,
                "ffmpeg reached the loopback"
            );
            let _ = plain(&ffmpeg(), &raw)?;
            assert_eq!(n.load(Ordering::SeqCst), 2, "control: ffmpeg connects");
            Ok(())
        }

        /// T5: the tool cannot open the daemon pipe (its access list has only the user SID).
        #[tokio::test]
        #[ignore = "Windows test VM only"]
        async fn t_win_05_daemon_pipe() -> R {
            let _l = lock();
            let sid = sjurygg_win::user_sid()?;
            let name = sjurygg_win::pipe_name(&format!("{sid}-t5-{}", std::process::id()));
            let _server = sjurygg_win::pipe_server(&name, &sid, true)?;
            let raw = format!("/c echo outer & echo x>{}", name.to_string_lossy());
            let cmd = system32("cmd.exe");
            assert!(
                refused(&boxed(&cmd, Job::Probe, &raw)?, true),
                "the pipe opens"
            );
            assert!(plain(&cmd, &raw)?.status.success(), "control");
            Ok(())
        }

        /// T6: the tool cannot start another process (ActiveProcessLimit 1).
        #[test]
        #[ignore = "Windows test VM only"]
        fn t_win_06_child_process() -> R {
            let _l = lock();
            let cmd = system32("cmd.exe");
            // The full path: the environment has no PATH.
            let raw = r"/c echo outer & %SystemRoot%\System32\cmd.exe /c echo sjurygg-t6";
            let o = boxed(&cmd, Job::Probe, raw)?;
            assert!(refused(&o, true), "{o:?}");
            assert!(!text(&o).contains("sjurygg-t6"), "a second process ran");
            assert!(text(&plain(&cmd, raw)?).contains("sjurygg-t6"), "control");
            Ok(())
        }

        fn ffmpeg_processes() -> std::io::Result<usize> {
            let o = std::process::Command::new(system32("tasklist.exe"))
                .args(["/FI", "IMAGENAME eq ffmpeg.exe", "/NH"])
                .output()?;
            Ok(text(&o).matches("ffmpeg.exe").count())
        }

        /// T7: the tool ends within 1 s when the launcher ends.
        #[tokio::test]
        #[ignore = "Windows test VM only"]
        async fn t_win_07_kill() -> R {
            let _l = lock();
            let before = ffmpeg_processes()?;
            let mut c = command(&ffmpeg(), Job::Probe)?;
            c.as_std_mut()
                .raw_arg("-v quiet -nostdin -f lavfi -i testsrc -f null -")
                .stdin(Stdio::null());
            let mut child = spawn_confined(&mut c, Job::Probe)?;
            std::thread::sleep(Duration::from_secs(2));
            assert_eq!(ffmpeg_processes()?, before + 1, "control: ffmpeg runs");
            child.start_kill()?;
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(ffmpeg_processes()?, before, "ffmpeg still runs");
            Ok(())
        }

        /// T7: the memory limit of the job of the launcher (1 GiB for a probe). The tool is this test program: with
        /// SJURYGG_WIN_ALLOC it takes that many MiB and exits with 1. The launcher is called directly, because
        /// `command` clears the environment.
        #[test]
        #[ignore = "Windows test VM only"]
        fn t_win_07_memory() -> R {
            if let Some(mib) = std::env::var_os("SJURYGG_WIN_ALLOC") {
                let mib: usize = mib.to_string_lossy().parse()?;
                let v = vec![1u8; mib << 20];
                std::process::exit(i32::from(v[v.len() / 2]));
            }
            let _l = lock();
            let me = std::env::current_exe()?;
            let test = [
                "--exact",
                "planner::tests::win_sandbox::t_win_07_memory",
                "--ignored",
            ];
            let run = |mib: u32, sandbox: bool| -> std::io::Result<Option<i32>> {
                let mut c = if sandbox {
                    let argv = launcher_argv(&win::launcher()?, &me, Job::Probe);
                    let mut c = std::process::Command::new(&argv[0]);
                    c.args(&argv[1..]);
                    c
                } else {
                    std::process::Command::new(&me)
                };
                let st = c
                    .args(test)
                    .env("SJURYGG_WIN_ALLOC", mib.to_string())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()?;
                Ok(st.code())
            };
            assert_eq!(
                run(1536, false)?,
                Some(1),
                "control: 1.5 GiB without the launcher"
            );
            assert_eq!(run(64, true)?, Some(1), "64 MiB in the sandbox");
            // The allocation fails in the job, and Rust aborts. On Windows the abort is `__fastfail`, which ends
            // the process with STATUS_STACK_BUFFER_OVERRUN; the launcher gives the code of the tool.
            const ABORT: i32 = 0xC000_0409_u32 as i32;
            assert_eq!(run(1536, true)?, Some(ABORT), "1.5 GiB in a job of 1 GiB");
            Ok(())
        }

        /// T10: fail closed. Without the launcher, no tool runs: `command` gives an error that names it. The test
        /// proves only the launcher lookup: the control puts ffmpeg into the cache of passed test runs, so the
        /// second `command` does not run the test run again. That is enough, because on Windows no code path runs
        /// a tool without the launcher.
        #[test]
        #[ignore = "Windows test VM only"]
        fn t_win_10_fail_closed() -> R {
            let _l = lock();
            let launcher = win::launcher()?;
            assert!(
                command(&ffmpeg(), Job::Probe).is_ok(),
                "control: the launcher works"
            );
            let off = launcher.with_extension("off");
            std::fs::rename(&launcher, &off)?;
            let r = command(&ffmpeg(), Job::Probe).map(|_| ());
            std::fs::rename(&off, &launcher)?;
            let e = r.err().ok_or("a command without the launcher")?;
            assert!(
                e.to_string().contains(sjurygg_win::sandbox::LAUNCHER),
                "{e}"
            );
            Ok(())
        }
    }
}
