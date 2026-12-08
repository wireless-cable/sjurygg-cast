//! CI-ARC-005 (REQ-ARC-005): the built `sjuryggd` links no `libav*` library. It runs `ffmpeg` and `ffprobe` as child
//! processes. `ldd` shows also the libraries that the direct libraries link.
#![cfg(target_os = "linux")]

#[test]
fn ci_arc_005_sjuryggd_links_no_libav() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::process::Command::new("ldd")
        .arg(env!("CARGO_BIN_EXE_sjuryggd"))
        .output()?;
    assert!(
        out.status.success(),
        "ldd: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let libs = String::from_utf8(out.stdout)?;
    // The control: the probe reads the libraries of the binary.
    assert!(libs.contains("libc.so"), "ldd shows no libc:\n{libs}");
    let libav: Vec<&str> = libs
        .lines()
        .map(str::trim)
        .filter(|l| {
            l.starts_with("libav") || l.starts_with("libsw") || l.starts_with("libpostproc")
        })
        .collect();
    assert!(libav.is_empty(), "sjuryggd links {libav:?}");
    Ok(())
}
