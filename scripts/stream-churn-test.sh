#!/bin/sh
# Integration check for recycled PipeWire ids: churns through many short-lived playback streams,
# which makes binds race with global removals and recycles ids, then plays one steady stream that
# niri-vu must still meter. Run it inside a niri session with niri-vu running (or `niri-vu
# --dry-run` in another terminal): the last stream must show "plays on windows" in the niri-vu
# log, and niri-vu must still be running afterwards.
#
# Plays into a temporary null sink, so nothing is audible.
set -e
sink=$(pactl load-module module-null-sink sink_name=niri-vu-churn)
trap 'pactl unload-module "$sink"' EXIT
tone=$(mktemp --suffix=.wav)
trap 'pactl unload-module "$sink"; rm -f "$tone"' EXIT
ffmpeg -loglevel error -y -f lavfi -i "aevalsrc=0.5*sin(2*PI*330*t):s=48000:d=10" -ac 2 "$tone"

for i in $(seq 40); do
    pw-play --target niri-vu-churn "$tone" &
    pid=$!
    sleep "0.0$((i % 9))"
    kill "$pid"
done
sleep 1

echo "steady stream for 3 s: its window must show the meter"
timeout 3 pw-play --target niri-vu-churn "$tone" || true
