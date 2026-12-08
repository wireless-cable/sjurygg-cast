#!/bin/sh
# Fails when a tracked file in the source, the tests or the documents has a process label: a review role, a
# private issue number, an evidence tag or a project phase. Write the technical reason in a comment, not who found it
# or where it was decided.
cd "$(dirname "$0")/.." || exit 2
git grep -n -I -i -E 'Thinker|Reviewer|issue #[0-9]|GitHub #[0-9]|Unverified|\(Verified|Spike ST-|phase [0-9]:' -- \
    crates po packaging integrations tests REQUIREMENTS.md ARCHITECTURE.md README.md DEVELOPING.md
case $? in
    0) echo "check-comments: remove the process labels above" >&2; exit 1 ;;
    1) exit 0 ;;
    *) echo "check-comments: git grep failed" >&2; exit 2 ;;
esac
