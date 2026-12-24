#!/bin/sh
# ffmpeg that never ends on a JPEG. No exec for the sleep: the tests find the shell by its command line.
case "$*" in *jpeg_pipe*) sleep 600 ;; esac
exec ffmpeg "$@"
