//! `sjuryggd --version` prints the commit and exits with no bus. Another argument does not start the daemon.

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Runs sjuryggd with `args` and a session bus that is not there. Fails when it runs longer than 10 s.
fn run(args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_sjuryggd"))
        .args(args)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/sjurygg-test-bus",
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("sjuryggd does not start: {e}"));
    let start = Instant::now();
    while child.try_wait().ok().flatten().is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            panic!("sjuryggd {args:?} did not exit in 10 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("no output: {e}"))
}

/// The text after the name: `0.1.0 (` then 7 hex digits with an optional `-dirty`, or `unknown`, then `)`.
fn commit_ok(line: &str) -> bool {
    let Some(c) = line
        .strip_prefix(concat!("sjuryggd ", env!("CARGO_PKG_VERSION"), " ("))
        .and_then(|r| r.strip_suffix(")\n"))
    else {
        return false;
    };
    let hex = c.strip_suffix("-dirty").unwrap_or(c);
    c == "unknown"
        || (hex.len() == 7 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

#[test]
fn version_prints_the_commit_with_no_bus() {
    let out = run(&["--version"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(commit_ok(&text), "{text:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
}

#[test]
fn other_arguments_give_usage_and_exit_2() {
    for args in [&["--help"][..], &["--version", "x"], &["foo"]] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("usage: sjuryggd"),
            "{out:?}"
        );
        assert!(out.stdout.is_empty(), "{out:?}");
    }
}

#[test]
fn commit_check_is_strict() {
    let v = concat!("sjuryggd ", env!("CARGO_PKG_VERSION"));
    for ok in ["(cf13ab8)", "(cf13ab8-dirty)", "(unknown)"] {
        assert!(commit_ok(&format!("{v} {ok}\n")), "{ok}");
    }
    for bad in ["(cf13ab)", "(CF13AB8)", "(cf13ab8-x)", "(cf13ab8)x", "()"] {
        assert!(!commit_ok(&format!("{v} {bad}\n")), "{bad}");
    }
}
