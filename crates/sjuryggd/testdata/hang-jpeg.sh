#!/bin/sh
# ffmpeg that never ends on a JPEG.
case "$*" in *jpeg_pipe*) exec sleep 600 ;; esac
exec ffmpeg "$@"
