#!/usr/bin/gawk -f
#
# renumber.awk - resolve lazy heading numbers and regenerate the TOC in a Markdown file.
#
# Usage:
#   gawk -f tools/renumber.awk doc.md > out.tmp && mv out.tmp doc.md   # rewrite in place
#   gawk -f tools/renumber.awk doc.md                                  # preview on stdout
#   gawk -v first=29 -f tools/renumber.awk part.md                     # a file holding section 29 onwards
#
# Do NOT use `gawk -i inplace` with this script. The inplace extension renames its temp
# file during ENDFILE, which gawk runs BEFORE END - and this script emits everything from
# END, because it needs the whole document buffered to resolve numbers and the TOC. The
# result is a zero-byte file and the real output dumped to stdout.
#
# Rules:
#   * h2/h3/h4 whose text starts with a numeric placeholder ("## 1.", "### 1.1",
#     "#### 1.1.1") are renumbered into the real sequence. The placeholder's value is
#     ignored - write "1." everywhere and let this resolve it.
#   * A heading WITHOUT a placeholder is skipped entirely: it keeps its text verbatim and
#     stays out of both the sequence and the TOC. That is how a "Contents" heading avoids
#     numbering itself.
#   * h2 carries a trailing dot ("2."); h3/h4 do not ("2.1", "2.1.3").
#   * h1 is never numbered - it is the document title.
#   * Headings inside ``` or ~~~ fenced blocks are ignored.
#   * If the file contains <!-- TOC --> ... <!-- /TOC --> that block is replaced by a
#     freshly generated list. Anchors are derived from the RESOLVED heading text, so the
#     links always match the numbers.

function slug(t,   s) {
    s = tolower(t)
    gsub(/[^a-z0-9 _-]/, "", s)
    gsub(/ /, "-", s)
    return s
}

# Rewrite in-document anchor links so they follow the resolved numbers. An anchor is
# matched by its text alone, ignoring any leading number, so "](#identify-the-device)" and
# "](#31-identify-the-device)" both resolve to whatever the section is numbered now.
function fix_links(s,   out, pre, anchor, bare) {
    out = ""
    while (match(s, /\]\(#[A-Za-z0-9_-]+\)/)) {
        pre    = substr(s, 1, RSTART - 1)
        anchor = substr(s, RSTART + 3, RLENGTH - 4)
        s      = substr(s, RSTART + RLENGTH)
        bare   = anchor
        sub(/^[0-9]+(-[0-9]+)*-/, "", bare)
        if (bare in anchormap) anchor = anchormap[bare]
        out = out pre "](#" anchor ")"
    }
    return out s
}

BEGIN { n = 0; fence = 0; toc_n = 0; c2 = (first > 0 ? first - 1 : 0); c3 = 0; c4 = 0 }

{ line[++n] = $0 }

END {
    # ---- pass 1: resolve heading numbers ----
    for (i = 1; i <= n; i++) {
        s = line[i]

        if (s ~ /^[ \t]*(```|~~~)/) { fence = !fence; continue }
        if (fence) continue

        if (match(s, /^#{2,4}[ \t]+/)) {
            prefix = substr(s, 1, RLENGTH)
            rest   = substr(s, RLENGTH + 1)
            hashes = prefix
            gsub(/[ \t]/, "", hashes)
            level = length(hashes)

            if (match(rest, /^[0-9]+(\.[0-9]+)*\.?[ \t]+/)) {
                text = substr(rest, RLENGTH + 1)

                if (level == 2)      { c2++; c3 = 0; c4 = 0; num = c2 "." }
                else if (level == 3) { c3++; c4 = 0;         num = c2 "." c3 }
                else                 { c4++;                 num = c2 "." c3 "." c4 }

                line[i] = hashes " " num " " text
                toc_n++
                toc_level[toc_n] = level
                toc_text[toc_n]  = num " " text
                anchormap[slug(text)] = slug(num " " text)
            }
        }
    }

    # ---- pass 2: emit, replacing any TOC block ----
    skipping = 0
    ofence = 0
    for (i = 1; i <= n; i++) {
        if (line[i] ~ /^[ \t]*<!--[ \t]*TOC[ \t]*-->/) {
            print line[i]
            for (j = 1; j <= toc_n; j++) {
                indent = ""
                for (k = 2; k < toc_level[j]; k++) indent = indent "  "
                printf "%s- [%s](#%s)\n", indent, toc_text[j], slug(toc_text[j])
            }
            skipping = 1
            continue
        }
        if (line[i] ~ /^[ \t]*<!--[ \t]*\/TOC[ \t]*-->/) { skipping = 0; print line[i]; continue }
        if (skipping) continue
        if (line[i] ~ /^[ \t]*(```|~~~)/) { ofence = !ofence; print line[i]; continue }
        print ofence ? line[i] : fix_links(line[i])
    }
}
