# Writes the contents list of a Markdown file with headings that have no numbers. tools/renumber.awk lists only
# numbered headings, so DEVELOPING.md uses this script. It replaces the lines between <!-- TOC --> and <!-- /TOC -->
# with a link to each h2 and h3 heading outside code blocks, with the anchors of GitHub. Usage:
#   gawk -f tools/toc.awk DEVELOPING.md > DEVELOPING.md.tmp && mv DEVELOPING.md.tmp DEVELOPING.md
function slug(t,   s) {
    s = tolower(t)
    gsub(/[^a-z0-9 _-]/, "", s)
    gsub(/ /, "-", s)
    if (s in seen) { seen[s]++; return s "-" seen[s] }
    seen[s] = 0
    return s
}
{ line[++n] = $0 }
/^[ \t]*(```|~~~)/ { fence = !fence; next }
!fence && /^###? / {
    level = index($0, " ") - 1
    text = substr($0, level + 2)
    toc[++t] = sprintf("%s- [%s](#%s)", level == 3 ? "  " : "", text, slug(text))
}
END {
    for (i = 1; i <= n; i++) {
        if (line[i] ~ /^<!-- TOC -->/) {
            print line[i]
            for (j = 1; j <= t; j++) print toc[j]
            skip = 1
            continue
        }
        if (line[i] ~ /^<!-- \/TOC -->/) skip = 0
        if (!skip) print line[i]
    }
}
