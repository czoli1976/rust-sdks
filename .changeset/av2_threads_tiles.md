---
webrtc-sys: patch
---

An AV2 folder with dav2d and no SVT-AV2 builds the decoder only, and a static dav2d is used when the folder has one. The encoder takes a preset, threads and tiles, and the call can read encoder and decoder CPU time.
