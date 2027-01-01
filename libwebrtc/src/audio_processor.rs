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

    /// Called when the processor is removed or replaced, or its source is dropped.
    fn destroy(&mut self) {}
}

/// The WebRTC audio processing hook for device (microphone) capture.
///
/// There is one hook for the whole process: WebRTC processes the microphone signal once, before it
/// is handed to the tracks, so a processor installed here affects every device track.
#[cfg(not(target_arch = "wasm32"))]
pub mod capture_post {
    use std::sync::atomic::{AtomicU64, Ordering};

    use webrtc_sys::capture_post_processor as sys_cpp;

    use super::AudioTrackProcessor;
    use crate::processor_cell::{ensure_init, Detach, ProcessorCell};

    struct Slot {
        processor: Box<dyn AudioTrackProcessor>,
        format: Option<(u32, u32)>,
    }

    impl Slot {
        fn ensure_init(&mut self, format: (u32, u32)) -> bool {
            let Self { processor, format: current } = self;
            ensure_init(current, format, || processor.init(format.0, format.1))
        }
    }

    impl Detach for Slot {
        fn detach(&mut self) {
            self.processor.destroy();
        }
    }

    static SLOT: ProcessorCell<Slot> = ProcessorCell::new();
    /// Id of the [`CaptureProcessorOwner`] whose processor is in `SLOT`, or 0. Only changed while
    /// `SLOT` is locked.
    static CURRENT_OWNER: AtomicU64 = AtomicU64::new(0);
    static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

    extern "C" fn on_init(sample_rate_hz: i32, num_channels: i32) {
        if sample_rate_hz <= 0 || num_channels <= 0 {
            return;
        }
        SLOT.try_run(|slot, _| slot.ensure_init((sample_rate_hz as u32, num_channels as u32)));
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
        let len = num_frames.saturating_mul(num_channels as usize);
        SLOT.try_run(|slot, is_attached| {
            if !slot.ensure_init((sample_rate_hz as u32, num_channels as u32)) || !is_attached() {
                return;
            }
            // SAFETY: the caller passes `num_frames * num_channels` samples that stay valid and
            // unaliased for the duration of this call.
            let samples = unsafe { std::slice::from_raw_parts_mut(interleaved, len) };
            if let Err(e) = slot.processor.process_f32(samples) {
                log::warn!("capture post processor error: {e}");
            }
        });
    }

    /// Owns the processor it installs on the process-wide capture hook.
    ///
    /// Clearing or dropping an owner only removes its own processor. Installing one takes the hook
    /// over from any previous owner.
    pub struct CaptureProcessorOwner {
        id: u64,
    }

    impl CaptureProcessorOwner {
        #[allow(clippy::new_without_default)]
        pub fn new() -> Self {
            Self { id: NEXT_OWNER.fetch_add(1, Ordering::Relaxed) }
        }

        /// Install, replace, or remove this owner's processor.
        ///
        /// May be called from the processor's own callbacks; the change then takes effect when the
        /// callback returns.
        pub fn set_processor(&self, processor: Option<Box<dyn AudioTrackProcessor>>) {
            match processor {
                Some(processor) => {
                    SLOT.replace_if(Some(Slot { processor, format: None }), || {
                        CURRENT_OWNER.store(self.id, Ordering::Relaxed);
                        sys_cpp::set_callbacks(Some(on_init), Some(on_process));
                        true
                    });
                }
                None => SLOT.replace_if(None, || {
                    if CURRENT_OWNER.load(Ordering::Relaxed) != self.id {
                        return false;
                    }
                    CURRENT_OWNER.store(0, Ordering::Relaxed);
                    sys_cpp::clear_callbacks();
                    true
                }),
            }
        }

        /// Remove this owner's processor, if it is the installed one.
        pub fn clear_processor(&self) {
            self.set_processor(None);
        }
    }

    impl Drop for CaptureProcessorOwner {
        fn drop(&mut self) {
            self.clear_processor();
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::{Arc, Weak};

        use parking_lot::Mutex;

        use super::*;

        /// The hook is process-wide, so tests that use it take turns.
        static SERIAL: Mutex<()> = Mutex::new(());

        #[derive(Clone, Copy, PartialEq)]
        enum ClearIn {
            Never,
            Init,
            Process,
        }

        struct Proc {
            gain: f32,
            log: Arc<Mutex<Vec<String>>>,
            owner: Weak<CaptureProcessorOwner>,
            clear_in: ClearIn,
        }

        impl AudioTrackProcessor for Proc {
            fn init(&mut self, sample_rate: u32, _num_channels: u32) -> Result<(), String> {
                self.log.lock().push(format!("init {sample_rate}"));
                if self.clear_in == ClearIn::Init {
                    self.owner.upgrade().unwrap().clear_processor();
                }
                if sample_rate == 16_000 {
                    return Err("unsupported".to_owned());
                }
                Ok(())
            }

            fn process_f32(&mut self, samples: &mut [f32]) -> Result<(), String> {
                if self.clear_in == ClearIn::Process {
                    self.owner.upgrade().unwrap().clear_processor();
                }
                samples.iter_mut().for_each(|s| *s *= self.gain);
                Ok(())
            }

            fn destroy(&mut self) {
                self.log.lock().push("destroy".to_owned());
            }
        }

        fn install(
            owner: &Arc<CaptureProcessorOwner>,
            gain: f32,
            clear_in: ClearIn,
        ) -> Arc<Mutex<Vec<String>>> {
            let log = Arc::new(Mutex::new(Vec::new()));
            owner.set_processor(Some(Box::new(Proc {
                gain,
                log: log.clone(),
                owner: Arc::downgrade(owner),
                clear_in,
            })));
            log
        }

        fn capture(sample_rate: i32) -> f32 {
            let mut samples = vec![1.0f32; sample_rate as usize / 100];
            on_process(samples.as_mut_ptr(), samples.len(), sample_rate, 1);
            samples[0]
        }

        #[test]
        fn processor_can_remove_itself_while_processing() {
            let _serial = SERIAL.lock();
            let owner = Arc::new(CaptureProcessorOwner::new());
            let log = install(&owner, 0.5, ClearIn::Process);

            assert_eq!(capture(48_000), 0.5);
            assert_eq!(*log.lock(), ["init 48000", "destroy"]);
            assert_eq!(capture(48_000), 1.0);
        }

        #[test]
        fn processor_can_remove_itself_during_init() {
            let _serial = SERIAL.lock();
            let owner = Arc::new(CaptureProcessorOwner::new());
            let log = install(&owner, 0.5, ClearIn::Init);

            on_init(48_000, 1);
            assert_eq!(*log.lock(), ["init 48000", "destroy"]);
            assert_eq!(capture(48_000), 1.0);
        }

        #[test]
        fn failed_format_change_forces_a_new_init() {
            let _serial = SERIAL.lock();
            let owner = Arc::new(CaptureProcessorOwner::new());
            let log = install(&owner, 0.5, ClearIn::Never);

            assert_eq!(capture(48_000), 0.5);
            assert_eq!(capture(16_000), 1.0);
            assert_eq!(capture(48_000), 0.5);
            assert_eq!(*log.lock(), ["init 48000", "init 16000", "init 48000"]);
        }

        #[test]
        fn only_the_current_owner_can_remove_the_processor() {
            let _serial = SERIAL.lock();
            let first = Arc::new(CaptureProcessorOwner::new());
            let second = Arc::new(CaptureProcessorOwner::new());

            let first_log = install(&first, 0.5, ClearIn::Never);
            second.clear_processor();
            assert_eq!(capture(48_000), 0.5);

            install(&second, 0.25, ClearIn::Never);
            assert_eq!(first_log.lock().last().unwrap(), "destroy");
            drop(first);
            assert_eq!(capture(48_000), 0.25);

            drop(second);
            assert_eq!(capture(48_000), 1.0);
        }
    }
}
