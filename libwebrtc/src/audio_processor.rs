// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

/// Custom audio processor invoked on 10 ms capture frames (e.g. 480 samples/ch
/// at 48 kHz) before Opus encoding.
///
/// When attached to a [`PlatformAudio`](https://docs.rs/livekit) device track,
/// it runs inside WebRTC's APM `SetCapturePostProcessing` hook (after AEC).
/// When attached to a `NativeAudioSource`, it runs inside `capture_frame`.
pub trait AudioTrackProcessor: Send + Sync + 'static {
    /// Called before the first frame and whenever sample rate or channel count changes.
    fn init(&mut self, _sample_rate: u32, _num_channels: u32) -> Result<(), String> {
        Ok(())
    }

    /// Process one 10 ms frame of interleaved `f32` samples in `[-1.0, 1.0]` in-place.
    fn process_f32(&mut self, samples: &mut [f32]) -> Result<(), String>;

    /// Called when the processor is detached or replaced.
    fn destroy(&mut self) {}
}

#[cfg(not(target_arch = "wasm32"))]
pub mod capture_post {
    use parking_lot::Mutex;
    use webrtc_sys::capture_post_processor as sys_cpp;

    use super::AudioTrackProcessor;

    struct Slot {
        processor: Box<dyn AudioTrackProcessor>,
        format: Option<(u32, u32)>,
    }

    static SLOT: Mutex<Option<Slot>> = Mutex::new(None);

    extern "C" fn on_init(sample_rate_hz: i32, num_channels: i32) {
        if sample_rate_hz <= 0 || num_channels <= 0 {
            return;
        }
        let sr = sample_rate_hz as u32;
        let ch = num_channels as u32;
        if let Some(mut guard) = SLOT.try_lock() {
            if let Some(slot) = guard.as_mut() {
                if slot.format != Some((sr, ch)) {
                    match slot.processor.init(sr, ch) {
                        Ok(()) => slot.format = Some((sr, ch)),
                        Err(e) => log::warn!("capture post processor init failed: {e}"),
                    }
                }
            }
        }
    }

    extern "C" fn on_process(
        interleaved: *mut f32,
        num_frames: usize,
        sample_rate_hz: i32,
        num_channels: i32,
    ) {
        if interleaved.is_null() || num_frames == 0 || sample_rate_hz <= 0 || num_channels <= 0 {
            return;
        }
        let sr = sample_rate_hz as u32;
        let ch = num_channels as u32;
        let len = num_frames.saturating_mul(ch as usize);
        let Some(mut guard) = SLOT.try_lock() else {
            return;
        };
        let Some(slot) = guard.as_mut() else {
            return;
        };
        if slot.format != Some((sr, ch)) {
            match slot.processor.init(sr, ch) {
                Ok(()) => slot.format = Some((sr, ch)),
                Err(e) => {
                    log::warn!("capture post processor init failed: {e}");
                    return;
                }
            }
        }
        let samples = unsafe { std::slice::from_raw_parts_mut(interleaved, len) };
        if let Err(e) = slot.processor.process_f32(samples) {
            log::warn!("capture post processor error: {e}");
        }
    }

    /// Install or replace the global WebRTC APM capture post-processor used by
    /// `PlatformAudio` (`RtcAudioSource::Device`) tracks.
    pub fn set_processor(processor: Option<Box<dyn AudioTrackProcessor>>) {
        let old = {
            let mut guard = SLOT.lock();
            let prev = guard.take();
            if let Some(p) = processor {
                *guard = Some(Slot { processor: p, format: None });
                sys_cpp::set_callbacks(Some(on_init), Some(on_process));
            } else {
                sys_cpp::clear_callbacks();
            }
            prev
        };
        if let Some(mut slot) = old {
            slot.processor.destroy();
        }
    }

    /// Remove any installed capture post-processor.
    pub fn clear_processor() {
        set_processor(None);
    }
}
