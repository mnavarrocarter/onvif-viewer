#!/bin/sh
# Regenerates the fixtures of this directory with ffmpeg (libx264, libx265) and
# python3. See README.md. Run it from this directory.
set -eu

SOURCE="-f lavfi -i testsrc=size=160x120:rate=10 -t 2 -pix_fmt yuv420p"
PORT=47555
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# packetize NAME INPUT-OPTIONS FILE: sends the pictures of FILE as RTP to a
# local port, records the packets in NAME.rtp and the description in NAME.sdp.
packetize() {
    name=$1 options=$2 file=$3
    python3 -I capture.py "$PORT" "$name.rtp" 1.5 &
    listener=$!
    sleep 1
    # shellcheck disable=SC2086
    ffmpeg -v error -y $options -i "$file" -c copy -f rtp \
        -pkt_size 400 -sdp_file "$name.sdp" "rtp://127.0.0.1:$PORT"
    wait "$listener"
}

# h264 NAME X264-PARAMS: NAME.h264 is the encoder's Annex-B stream.
h264() {
    ffmpeg -v error -y $SOURCE -c:v libx264 -crf 35 -preset veryfast -profile:v baseline \
        -x264-params "$2" -f h264 "$1.h264"
    packetize "$1" "-framerate 10 -f h264" "$1.h264"
}

# h265 NAME X265-PARAMS: NAME.h265 is the encoder's Annex-B stream. A raw
# H.265 file carries no timestamps, so the packets take them from a NUT file.
h265() {
    ffmpeg -v error -y $SOURCE -c:v libx265 -crf 35 -preset veryfast \
        -x265-params "$2:log-level=error" "$WORK/$1.nut"
    ffmpeg -v error -y -i "$WORK/$1.nut" -c copy -f hevc "$1.h265"
    packetize "$1" "-f nut" "$WORK/$1.nut"
}

# Whole IDR pictures every second.
h264 h264-idr keyint=10:scenecut=0:repeat-headers=1

# Periodic intra refresh: after the first picture there is no IDR, only
# pictures with a recovery point SEI.
h264 h264-refresh keyint=10:scenecut=0:intra-refresh=1:repeat-headers=1

# IDR pictures every second, without B pictures, so that decoding order is
# presentation order.
h265 h265-idr keyint=10:scenecut=0:open-gop=0:bframes=0:repeat-headers=1

# Open GOPs: CRA pictures with RASL pictures that precede them in output order.
h265 h265-cra keyint=10:min-keyint=10:scenecut=0:open-gop=1:bframes=3:repeat-headers=1
