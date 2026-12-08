//! `sjurygg-sandbox.exe`: starts ffmpeg or ffprobe in an AppContainer and a job (B5 on Windows). See
//! `sjurygg_win::sandbox`.

fn main() {
    #[cfg(windows)]
    std::process::exit(sjurygg_win::sandbox::main());
    #[cfg(not(windows))]
    {
        eprintln!("sjurygg-sandbox: only for Windows");
        std::process::exit(125);
    }
}
