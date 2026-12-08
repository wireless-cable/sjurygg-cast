//! The texts of the daemon in the language of its environment (REQ-L10N-001): the notifications and the Dolphin menu.
//! It reads `sjurygg.mo` itself. glibc gettext needs `setlocale`, which is `unsafe` in a program with threads, and
//! the workspace forbids `unsafe`. Only `msgid` to `msgstr`: the daemon has no plural text.

use std::collections::HashMap;
use std::path::Path;

/// A `.mo` file larger than this is not read. The sjurygg catalog has about 8 KiB.
const MAX_MO: u64 = 1 << 20;

/// The translation of `s`, or `s`. Plural forms are not supported: the daemon has no plural text. A text with a
/// number uses a `{n}` field.
#[cfg(not(test))]
pub fn tr(s: &str) -> String {
    static CATALOG: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    CATALOG
        .get_or_init(|| {
            let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
            load(&sjurygg_dbus::locale_dir(), &languages(get))
        })
        .get(s)
        .cloned()
        .unwrap_or_else(|| s.to_owned())
}

/// Tests get the English text: the language and the `.mo` files of the test machine do not change them.
#[cfg(test)]
pub fn tr(s: &str) -> String {
    s.to_owned()
}

/// The languages to try, in order, as gettext picks them: `LANGUAGE` (a list), else the first of `LC_ALL`,
/// `LC_MESSAGES` and `LANG`. `de_DE.UTF-8@euro` gives `de_DE`, then `de`. The `C` and `POSIX` locales give none.
fn languages(get: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(&get);
    if locale
        .as_deref()
        .is_none_or(|l| l == "C" || l == "POSIX" || l.starts_with("C."))
    {
        return Vec::new();
    }
    let list = get("LANGUAGE").or(locale).unwrap_or_default();
    let mut out = Vec::new();
    for item in list.split(':') {
        let base = item.split(['.', '@']).next().unwrap_or("");
        for l in [base, base.split('_').next().unwrap_or("")] {
            // The name is a folder name: never a path (`/`, `..`) from the environment.
            if !l.is_empty() && !l.contains(['/', '\\']) && l != ".." && !out.iter().any(|o| o == l)
            {
                out.push(l.to_owned());
            }
        }
    }
    out
}

/// The catalog of the first language with a `sjurygg.mo` in `dir`. Empty when none has one, it is larger than
/// [`MAX_MO`], or it does not parse.
fn load(dir: &Path, languages: &[String]) -> HashMap<String, String> {
    languages
        .iter()
        .find_map(|l| {
            let path = dir.join(l).join("LC_MESSAGES/sjurygg.mo");
            let size = std::fs::metadata(&path).ok()?.len();
            if size > MAX_MO {
                tracing::warn!(
                    "{} is larger than 1 MiB: the texts stay English",
                    path.display()
                );
                return None;
            }
            std::fs::read(path).ok()
        })
        .and_then(|b| parse(&b))
        .unwrap_or_default()
}

/// A GNU `.mo` file: the `msgid` (the singular of a plural entry) to the first `msgstr`.
fn parse(b: &[u8]) -> Option<HashMap<String, String>> {
    let word = |at: usize, le: bool| -> Option<usize> {
        let w: [u8; 4] = b.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(w)
        } else {
            u32::from_be_bytes(w)
        } as usize)
    };
    let le = match word(0, true)? {
        0x9504_12de => true,
        0xde12_0495 => false,
        _ => return None,
    };
    let (n, ids, strs) = (word(8, le)?, word(12, le)?, word(16, le)?);
    let text = |table: usize, i: usize| -> Option<&str> {
        let entry = i.checked_mul(8)?.checked_add(table)?;
        let (len, at) = (word(entry, le)?, word(entry.checked_add(4)?, le)?);
        std::str::from_utf8(b.get(at..at.checked_add(len)?)?).ok()
    };
    let mut map = HashMap::new();
    for i in 0..n {
        let id = text(ids, i)?.split('\0').next()?;
        let s = text(strs, i)?.split('\0').next()?;
        if !id.is_empty() && !s.is_empty() {
            map.insert(id.to_owned(), s.to_owned());
        }
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn l10n_001_languages_follow_gettext() {
        assert_eq!(languages(env(&[("LANG", "de_DE.UTF-8")])), ["de_DE", "de"]);
        assert_eq!(languages(env(&[("LANG", "zh_TW.UTF-8")])), ["zh_TW", "zh"]);
        assert_eq!(
            languages(env(&[("LANG", "en_US.UTF-8"), ("LANGUAGE", "zh_TW:de")])),
            ["zh_TW", "zh", "de"]
        );
        assert_eq!(
            languages(env(&[("LC_ALL", "C"), ("LANGUAGE", "de")])),
            Vec::<String>::new()
        );
        assert_eq!(languages(env(&[])), Vec::<String>::new());
        assert_eq!(
            languages(env(&[
                ("LANG", "de_DE.UTF-8"),
                ("LANGUAGE", "../../x:a/b:de")
            ])),
            ["de"],
            "no path from the environment"
        );
    }

    /// A `.mo` file of `msgfmt` (when it is installed) gives the translations, also the singular of a plural entry.
    #[test]
    fn l10n_001_reads_a_mo_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let po = dir.path().join("x.po");
        std::fs::write(
            &po,
            "msgid \"\"\nmsgstr \"Content-Type: text/plain; charset=UTF-8\\nPlural-Forms: nplurals=2; plural=(n != 1);\\n\"\n\n\
             msgid \"Stop\"\nmsgstr \"Stopp\"\n\n\
             msgid \"{n} file\"\nmsgid_plural \"{n} files\"\nmsgstr[0] \"{n} Datei\"\nmsgstr[1] \"{n} Dateien\"\n\n\
             msgid \"Next\"\nmsgstr \"\"\n",
        )?;
        let mo = dir.path().join("de/LC_MESSAGES/sjurygg.mo");
        std::fs::create_dir_all(mo.parent().ok_or("no parent")?)?;
        match std::process::Command::new("msgfmt")
            .arg("-o")
            .arg(&mo)
            .arg(&po)
            .status()
        {
            Ok(s) if s.success() => {}
            _ => {
                eprintln!("SKIP l10n_001_reads_a_mo_file: no msgfmt");
                return Ok(());
            }
        }
        let map = load(dir.path(), &["xx".into(), "de".into()]);
        assert_eq!(map.get("Stop").map(String::as_str), Some("Stopp"));
        assert_eq!(map.get("{n} file").map(String::as_str), Some("{n} Datei"));
        assert_eq!(map.get("Next"), None, "an empty msgstr is no translation");
        assert!(load(dir.path(), &["fr".into()]).is_empty());
        assert_eq!(parse(b"not a mo file"), None);
        // A table offset at the end of the address space: no overflow, no panic.
        let mut bad = vec![0xde, 0x12, 0x04, 0x95, 0, 0, 0, 0, 1, 0, 0, 0];
        bad.extend([0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(parse(&bad), None);
        std::fs::write(&mo, vec![0u8; (MAX_MO + 1) as usize])?;
        assert!(load(dir.path(), &["de".into()]).is_empty(), "over 1 MiB");
        Ok(())
    }
}
