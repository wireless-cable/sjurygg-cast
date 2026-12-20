#!/bin/sh
# ffmpeg that cannot encode a slideshow.
case "$*" in *"-readrate "*) exit 1 ;; esac
exec ffmpeg "$@"
