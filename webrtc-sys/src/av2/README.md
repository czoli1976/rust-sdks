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

`LK_AV2_PRESET` (default 9, over 360p 12) changes the encoder's speed.

Threads and tiles follow WebRTC's libaom encoder: 4 threads from 640x360 with
more than 4 cores, 8 over 1280x720 with more than 8 cores, and one tile per
thread. SVT-AV2 has at least 3 main threads. `LK_AV2_THREADS`,
`LK_AV2_TILE_COLS` and `LK_AV2_TILE_ROWS` (log2) override this. Tiles need an
SVT-AV2 with working tiles: others ignore the setting.

    LK_AV2_DIR=... cargo run --release -p libwebrtc --example codec_loopback -- CLIP.y4m AV2X
