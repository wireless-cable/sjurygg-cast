//! CI-L10N-001 (REQ-L10N-001): each translatable string of the code is in `po/sjurygg.pot`, and `de.po` and
//! `zh_TW.po` translate each one. `po/extract.py --check` makes a new .pot from the code and compares.

use std::process::Command;

#[test]
fn ci_l10n_001_pot_and_translations_are_complete() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let tools = ["python3", "xgettext", "msgcat"];
    if let Some(t) = tools
        .iter()
        .find(|t| Command::new(t).arg("--version").output().is_err())
    {
        eprintln!("SKIP ci_l10n_001_pot_and_translations_are_complete: no {t}");
        return;
    }
    let out = Command::new("python3")
        .args(["-I", "po/extract.py", "--check"])
        .current_dir(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output();
    let out = match out {
        Ok(o) => o,
        Err(e) => panic!("python3 po/extract.py: {e}"),
    };
    assert!(
        out.status.success(),
        "po/ is not complete:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
