//! The check of `SJURYGG_BUILD_COMMIT`. `build.rs` includes this file, and the unit tests of the crate test it.

/// True when `v` is 7 hex digits (lower case) with an optional `-dirty`.
pub(crate) fn valid(v: &str) -> bool {
    let hex = v.strip_suffix("-dirty").unwrap_or(v);
    hex.len() == 7 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    #[test]
    fn env_value_is_checked() {
        for ok in ["4a160c8", "4a160c8-dirty"] {
            assert!(super::valid(ok), "{ok:?}");
        }
        for bad in [
            "",
            "unknown",
            "4a160c",
            "4a160c89",
            "4A160C8",
            "4a160c8-x",
            "4a160c8 ",
            "-dirty",
            "g4a160c",
        ] {
            assert!(!super::valid(bad), "{bad:?}");
        }
    }
}
