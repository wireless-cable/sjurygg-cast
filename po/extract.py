"""Makes po/sjurygg.pot and merges it into each po/<lang>.po (REQ-L10N-001). Run from the repository root:

    python3 -I po/extract.py           # write sjurygg.pot, then msgmerge each language
    python3 -I po/extract.py --check   # exit 1 when a string is missing from the .pot or not translated

Rust: xgettext has no Rust lexer (gettext 0.23), and its C lexer reads a Rust string with a line continuation
(`\\` at the end of a line) with the spaces of the next line. So this file reads the Rust strings itself: the first
string argument of `tr(...)` and `n_(...)`, and the two strings of `dngettext(DOMAIN, ...)` and `ngettext(...)`. A call with no string
literal (`tr(NOT_RUNNING)`) needs `n_` on the literal of the constant. Python and the .desktop file: xgettext. The
Thunar .uca.xml file: xgettext with the ITS rules of po/its/ (GETTEXTDATADIRS=po).
"""

import os
import re
import subprocess
import sys
import tempfile

PO = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(PO)
POT = os.path.join(PO, "sjurygg.pot")
HEADER = '''msgid ""
msgstr ""
"Project-Id-Version: sjurygg\\n"
"Report-Msgid-Bugs-To: https://github.com/wireless-cable/sjurygg-cast/issues\\n"
"MIME-Version: 1.0\\n"
"Content-Type: text/plain; charset=UTF-8\\n"
"Content-Transfer-Encoding: 8bit\\n"
'''
CALL = re.compile(r"(?<![A-Za-z0-9_])(tr|n_|dngettext|ngettext)\(")
ESCAPES = {"n": "\n", "t": "\t", "r": "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'"}
FIELD = re.compile(r"\{[A-Za-z_]+\}")
# Strings that this file cannot read (a raw string, an unknown escape): "path:line: what". They stop the .pot.
ERRORS = []


class ExtractError(Exception):
    pass


def files(name, ext=""):
    """The lines of po/<name>, without comments; with `ext`, only the paths with that ending."""
    with open(os.path.join(PO, name), encoding="utf-8") as f:
        lines = [line.strip() for line in f if line.strip() and not line.startswith("#")]
    return [x for x in lines if x.endswith(ext)]


def rust_literal(text, i):
    """The Rust string literal that starts at text[i] (a `"`), and the index after it."""
    out, i = [], i + 1
    while text[i] != '"':
        c = text[i]
        if c != "\\":
            out.append(c)
            i += 1
            continue
        e = text[i + 1]
        if e == "\n":
            # Line continuation: Rust drops the line break and the white space after it.
            i += 2
            while text[i] in " \t\n\r":
                i += 1
        elif e == "u":
            close = text.index("}", i)
            out.append(chr(int(text[i + 3 : close], 16)))
            i = close + 1
        elif e == "x":
            out.append(chr(int(text[i + 2 : i + 4], 16)))
            i += 4
        elif e in ESCAPES:
            out.append(ESCAPES[e])
            i += 2
        else:
            raise ExtractError("unknown escape \\%s" % e)
    return "".join(out), i + 1


def skip_space(text, i):
    while text[i] in " \t\n\r":
        i += 1
    return i


def rust_strings(path):
    """[(line, msgid, msgid_plural or None)] of one Rust or QML file."""
    with open(os.path.join(ROOT, path), encoding="utf-8") as f:
        text = f.read()
    found = []
    for m in CALL.finditer(text):
        line = text.count("\n", 0, m.start()) + 1
        i = skip_space(text, m.end())
        try:
            if m.group(1) in ("dngettext", "ngettext"):
                if m.group(1) == "dngettext":
                    i = skip_space(text, text.index(",", i) + 1)
                raw(text, i)
                if text[i] != '"':
                    continue
                one, i = rust_literal(text, i)
                i = skip_space(text, text.index(",", i) + 1)
                raw(text, i)
                many, _ = rust_literal(text, i)
                found.append((line, one, many))
            else:
                raw(text, i)
                if text[i] == '"':
                    found.append((line, rust_literal(text, i)[0], None))
        except ExtractError as e:
            ERRORS.append("%s:%d: %s() %s" % (path, line, m.group(1), e))
    return found


def raw(text, i):
    """A raw string (`r"…"`, `r#"…"#`): this file does not read it. Use a normal string literal."""
    if text[i] == "r" and text[i + 1] in '"#':
        raise ExtractError("has a raw string: use a normal string literal")


def po_string(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n").replace("\t", "\\t") + '"'


def rust_pot():
    entries = {}
    # QML files: the same reader finds `player.tr("…")`. A QML string literal in double quotes has the escapes of Rust.
    for path in files("POTFILES", ".rs") + files("POTFILES", ".qml"):
        for line, one, many in rust_strings(path):
            refs, plural = entries.setdefault(one, ([], many))
            refs.append("%s:%d" % (path, line))
    parts = [HEADER]
    for one, (refs, many) in entries.items():
        parts.append("\n#: " + " ".join(refs) + "\n")
        if "{" in one:
            parts.append("#. Keep each {name} field as it is: the program puts a value in its place.\n")
        parts.append("msgid %s\n" % po_string(one))
        if many is None:
            parts.append('msgstr ""\n')
        else:
            parts.append('msgid_plural %s\nmsgstr[0] ""\nmsgstr[1] ""\n' % po_string(many))
    return "".join(parts)


def make_pot(out):
    with tempfile.TemporaryDirectory() as tmp:
        rust = os.path.join(tmp, "rust.pot")
        text = rust_pot()
        if ERRORS:
            raise ExtractError("\n".join(ERRORS))
        with open(rust, "w", encoding="utf-8") as f:
            f.write(text)
        python = os.path.join(tmp, "python.pot")
        desktop = os.path.join(tmp, "desktop.pot")
        x = ["xgettext", "--no-wrap", "--from-code=UTF-8", "--directory", ROOT]
        subprocess.run(x + ["-L", "Python", "--keyword=_", "-o", python] + files("POTFILES", ".py"), check=True)
        subprocess.run(x + ["-L", "Desktop", "-o", desktop] + files("POTFILES", ".desktop"), check=True)
        uca = os.path.join(tmp, "uca.pot")
        subprocess.run(x + ["-o", uca] + files("POTFILES", ".uca.xml"), check=True,
                       env=dict(os.environ, GETTEXTDATADIRS=PO))
        parts = [rust] + [p for p in (python, desktop, uca) if os.path.exists(p)]
        subprocess.run(["msgcat", "--no-wrap", "--use-first", "-o", out] + parts, check=True)


def entries(path):
    """{msgid: [msgstr...]} of a .po or .pot file, and the set of fuzzy msgids."""
    result, fuzzy = {}, set()
    with open(path, encoding="utf-8") as f:
        blocks = f.read().split("\n\n")
    for block in blocks:
        fields, key, is_fuzzy = {}, None, False
        for line in block.splitlines():
            if line.startswith("#,") and "fuzzy" in line:
                is_fuzzy = True
            if line.startswith("#~") or line.startswith("#"):
                continue
            m = re.match(r'^(msgid|msgid_plural|msgstr(?:\[\d\])?) (".*")$', line)
            if m:
                key = m.group(1)
                fields[key] = ""
                line = m.group(2)
            if key and line.startswith('"'):
                fields[key] += unescape(line[1:-1])
        if "msgid" in fields and fields["msgid"]:
            result[fields["msgid"]] = fields
            if is_fuzzy:
                fuzzy.add(fields["msgid"])
    return result, fuzzy


def unescape(s):
    return re.sub(r'\\(.)', lambda m: {"n": "\n", "t": "\t"}.get(m.group(1), m.group(1)), s)


def check():
    """Exit 1 with a list when the .pot misses a string of the code, or a language misses a translation."""
    problems = []
    with tempfile.TemporaryDirectory() as tmp:
        fresh = os.path.join(tmp, "fresh.pot")
        try:
            make_pot(fresh)
        except ExtractError as e:
            print(e, file=sys.stderr)
            return 1
        want, _ = entries(fresh)
    have, _ = entries(POT)
    for msgid in want:
        if msgid not in have:
            problems.append("missing from po/sjurygg.pot: %r (run python3 -I po/extract.py)" % msgid)
    for msgid in have:
        if msgid not in want:
            problems.append("po/sjurygg.pot has a string that the code does not use: %r" % msgid)
    # A Rust or QML file with a translatable string that is not in POTFILES.rust.
    listed = set(files("POTFILES", ".rs") + files("POTFILES", ".qml"))
    for top, _dirs, names in os.walk(os.path.join(ROOT, "crates")):
        for n in names:
            path = os.path.relpath(os.path.join(top, n), ROOT)
            if n.endswith((".rs", ".qml")) and path not in listed and rust_strings(path):
                problems.append("%s has translatable strings and is not in po/POTFILES" % path)
    problems.extend(e for e in ERRORS if e not in problems)
    for lang in files("LINGUAS"):
        path = os.path.join(PO, lang + ".po")
        tr, _ = entries(path)
        with open(path, encoding="utf-8") as f:
            m = re.search(r"nplurals=(\d+)", f.read())
        nplurals = int(m.group(1)) if m else 2
        for msgid, src in want.items():
            strs = {k: v for k, v in tr.get(msgid, {}).items() if k.startswith("msgstr")}
            if not strs or not all(strs.values()):
                problems.append("po/%s.po: no translation for %r" % (lang, msgid))
                continue
            # Each translation has the {fields} of its English text: the program fills only those. A plural form
            # n > 0, and form 0 of a language with one form, follow msgid_plural.
            for key, text in strs.items():
                english = msgid
                if "msgid_plural" in src and (key != "msgstr[0]" or nplurals == 1):
                    english = src["msgid_plural"]
                if set(FIELD.findall(text)) != set(FIELD.findall(english)):
                    problems.append("po/%s.po: %s of %r has the fields %s, not %s" % (
                        lang, key, msgid, sorted(set(FIELD.findall(text))), sorted(set(FIELD.findall(english)))))
    for p in problems:
        print(p, file=sys.stderr)
    return 1 if problems else 0


def main():
    if sys.argv[1:] == ["--check"]:
        sys.exit(check())
    try:
        make_pot(POT)
    except ExtractError as e:
        sys.exit(str(e))
    for lang in files("LINGUAS"):
        po = os.path.join(PO, lang + ".po")
        if os.path.exists(po):
            subprocess.run(["msgmerge", "--quiet", "--no-wrap", "--update", "--backup=none", po, POT], check=True)
        else:
            subprocess.run(["msginit", "--no-translator", "--no-wrap", "-l", lang + ".UTF-8", "-i", POT, "-o", po],
                           check=True)


if __name__ == "__main__":
    main()
