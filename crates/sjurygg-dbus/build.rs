//! Puts the commit of the build in `SJURYGG_COMMIT`: 7 hex digits, `-dirty` when the tree has changes, `unknown`
//! when git or the repository is not there (a build from a tarball). A valid `SJURYGG_BUILD_COMMIT` comes first: the
//! package builds set it from the real checkout, because their build tree has no git history.

use std::process::Command;

#[path = "src/build_commit.rs"]
mod build_commit;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-env-changed=SJURYGG_BUILD_COMMIT");
    let from_env = std::env::var("SJURYGG_BUILD_COMMIT").unwrap_or_default();
    let commit = match git(&["rev-parse", "--short=7", "HEAD"]) {
        _ if build_commit::valid(&from_env) => from_env,
        Some(c) if c.len() == 7 && c.bytes().all(|b| b.is_ascii_hexdigit()) => {
            match git(&["status", "--porcelain"]) {
                Some(s) if s.is_empty() => c,
                _ => format!("{c}-dirty"),
            }
        }
        _ => "unknown".to_owned(),
    };
    println!("cargo:rustc-env=SJURYGG_COMMIT={commit}");
    // ponytail: the build script runs again when HEAD, a branch or the index changes, not for each edit of a file
    // that is not staged. A build after such an edit can show the old text without `-dirty`. Upgrade: rerun on
    // the full tree.
    println!("cargo:rerun-if-changed=build.rs");
    let mut paths = vec![
        "HEAD".to_owned(),
        "index".to_owned(),
        "packed-refs".to_owned(),
    ];
    paths.extend(git(&["symbolic-ref", "-q", "HEAD"]));
    for p in paths {
        // A path that is not there makes cargo run the script at each build.
        if let Some(f) =
            git(&["rev-parse", "--git-path", &p]).filter(|f| std::path::Path::new(f).exists())
        {
            println!("cargo:rerun-if-changed={f}");
        }
    }
}
