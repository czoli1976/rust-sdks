# AV2 (experimental)

SVT-AV2 as the encoder and dav2d as the decoder, for 8-bit 4:2:0 video without
simulcast or SVC.

AV2 has no RTP payload format and no registered SDP name yet. The codec is
offered as `AV2X` and uses WebRTC's generic payload format, so both ends need
this build.

It is built only when `LK_AV2_DIR` names a folder with

- `include/`: the headers of SVT-AV2 (`Source/API`) and `dav2d/`
- `lib/`: the shared libraries `svtav2` and `dav2d`. SVT-AV2 must be shared: a
  static one has symbols in common with libaom, which is in libwebrtc.

`LK_AV2_PRESET` (default 9, over 360p 10) and `LK_AV2_LP` (default up to 6)
change the encoder's speed and number of threads.

When built against SVT-AV2 headers that define `SVT_BUFFERFLAG_INPUT_NV12`,
`SvtAv2Encoder` advertises both `kNV12` and `kI420` in `preferred_pixel_formats`
and passes `NV12` frames directly to SVT-AV2 per frame without an intermediate
`ToI420()` conversion, falling back automatically to planar `I420` for all other
frame types or older SVT-AV2 runtimes.

    LK_AV2_DIR=... cargo run --release -p libwebrtc --example codec_loopback -- CLIP.y4m AV2X

## Rate-control safeguards

The experimental SVT controller is not declared trusted, so WebRTC keeps its
media-optimization input frame dropper enabled. Callback-requested drops,
paused inputs and inputs beyond the three-frame in-flight limit are reported
before entering SVT. Key requests remain pending across these skips. Encoded
reference frames are never discarded. The 300% intra budget limits a target,
not actual output bytes; encoder overshoot recovery is still required.

The native regression tests callback-directed skips, pause/resume, repeated
initialize/use/release and release with input in flight. On macOS, with matching
WebRTC and codec prebuilts:

```sh
LK_CUSTOM_WEBRTC=/path/to/webrtc LK_AV2_DIR=/path/to/codecs \
  python3 webrtc-sys/test/run_av2_encoder_test.py
```

This check does not establish behavior under network loss or congestion.
