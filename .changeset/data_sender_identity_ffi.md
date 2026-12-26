---
livekit-ffi: patch
---

Keep the data-received handler building after `RoomEvent::DataReceived` gained `participant_identity`. The new field is not forwarded.
