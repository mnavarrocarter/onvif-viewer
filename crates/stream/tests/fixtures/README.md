# Capture fixtures

Short RTP captures of real encoders, replayed by `tests/capture.rs` through a
stand-in RTSP camera into `VideoStream`. Each clip is the 160x120 `testsrc`
pattern, 2 seconds at 10 pictures per second, encoded with ffmpeg 9.1 (libx264
and libx265) at a low quality to stay small.

| Name           | Encoder | What it covers                                                          |
| -------------- | ------- | ----------------------------------------------------------------------- |
| `h264-idr`     | x264    | IDR every second; single NAL units, STAP-A and FU-A packets             |
| `h264-refresh` | x264    | Periodic intra refresh: one IDR, then recovery point SEI, no more IDR   |
| `h265-idr`     | x265    | IDR every second, no B pictures; single NAL units, AP and FU packets    |
| `h265-cra`     | x265    | Open GOPs with B pictures: CRA keyframes followed by RASL pictures      |

Each name has three files:

- `NAME.rtp`: the RTP packets as the encoder's packetizer (libavformat, 400
  byte packets) sent them, each after its length as a 16-bit big-endian number.
- `NAME.sdp`: the session description it wrote, with `sprop-*` parameter sets.
- `NAME.h264` or `NAME.h265`: the encoder's own Annex-B stream of the same
  pictures. The tests compare the depacketized NAL units against it.

`./generate.sh` rebuilds all of them (it needs ffmpeg with libx264 and libx265,
and python3). The RTP timestamps and SSRC come from ffmpeg's random start, so
regenerating changes the `.rtp` and `.sdp` files, and x264 and x265 may choose
slightly different bits; the tests rely on the structure listed above and on the packet counts and
fragmentation of these exact captures, so look at them again after a rebuild.
Run `cargo test -p stream --test capture` afterwards.
