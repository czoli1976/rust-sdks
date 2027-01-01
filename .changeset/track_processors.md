---
webrtc-sys: minor
libwebrtc: minor
livekit: minor
---

Add `VideoTrackProcessor` and `AudioTrackProcessor`. A track processor may remove or replace itself from its own callbacks. Microphone audio is processed with `PlatformAudio::set_capture_processor`, which all device tracks share.
