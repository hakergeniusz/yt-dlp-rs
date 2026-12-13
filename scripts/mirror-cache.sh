#!/bin/sh
# Mirror the local live cargo target to the machine-specific remote cache.
# Direct cargo builds on the sshfs mount lose executable bits on build
# scripts, so we keep the live target local and rsync it here afterwards.
set -eu
SRC=/var/cache/zstd5/yt-dlp-rs-target
DST=/mnt/remote-cache/yt-dlp-rs
mkdir -p "$DST"
exec nice -n 19 ionice -c 3 rsync -a --delete --exclude='*.d' "$SRC/" "$DST/"
