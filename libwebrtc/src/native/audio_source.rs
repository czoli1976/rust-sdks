// Copyright 2025 LiveKit, Inc.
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

use std::sync::Arc;

use cxx::SharedPtr;
use parking_lot::Mutex;
use tokio::sync::oneshot;
use webrtc_sys::audio_track as sys_at;

use crate::{
    audio_frame::AudioFrame,
    audio_processor::AudioTrackProcessor,
    audio_source::AudioSourceOptions,
    processor_cell::{ensure_init, Detach, ProcessorCell},
    RtcError, RtcErrorType,
};

struct AudioProcessorSlot {
    processor: Box<dyn AudioTrackProcessor>,
    format: Option<(u32, u32)>,
    f32_buf: Vec<f32>,
}

impl AudioProcessorSlot {
    fn ensure_init(&mut self, format: (u32, u32)) -> bool {
        let Self { processor, format: current, .. } = self;
        ensure_init(current, format, || processor.init(format.0, format.1))
    }
}

impl Detach for AudioProcessorSlot {
    fn detach(&mut self) {
        self.processor.destroy();
    }
}

/// Captured samples that do not fill a 10 ms block yet, waiting for the processor.
#[derive(Default)]
struct Pending {
    samples: Vec<i16>,
    /// Number of `clear_buffer` calls, to notice one made while the samples are being processed.
    clears: u64,
}

#[derive(Clone)]
pub struct NativeAudioSource {
    sys_handle: SharedPtr<sys_at::ffi::AudioTrackSource>,
    sample_rate: u32,
    num_channels: u32,
    queue_size_samples: u32,
    processor: Arc<ProcessorCell<AudioProcessorSlot>>,
    pending: Arc<Mutex<Pending>>,
}

impl NativeAudioSource {
    /// Creates a new [`NativeAudioSource`].
    ///
    /// # Arguments
    /// * `options` – Configuration options for the source (e.g. echo cancellation, noise suppression).
    /// * `sample_rate` – Sampling rate in Hz (for example, `48000`).
    /// * `num_channels` – Number of audio channels (`1` for mono, `2` for stereo, etc.).
    /// * `queue_size_ms` – Size of the internal buffering queue, in milliseconds.
    ///
    /// # Behavior
    /// - If `queue_size_ms` is **zero**, buffering is **disabled** and audio frames are
    ///   delivered directly to webrtc sinks. In this mode, the caller **must provide 10 ms frames**
    ///   (i.e., `sample_rate / 100` samples per channel) when calling [`capture_frame`].
    /// - If `queue_size_ms` is **non-zero**, buffering is enabled. The value must be a
    ///   **multiple of 10**, representing the total buffering duration in milliseconds.
    ///   Frames will be queued and flushed to sinks asynchronously once the buffer
    ///   reaches the configured threshold.
    ///
    /// # Panics
    /// assert if `queue_size_ms` is not a multiple of 10.
    pub fn new(
        options: AudioSourceOptions,
        sample_rate: u32,
        num_channels: u32,
        queue_size_ms: u32,
    ) -> NativeAudioSource {
        assert!(queue_size_ms % 10 == 0, "queue_size_ms must be a multiple of 10");

        let sys_handle = sys_at::ffi::new_audio_track_source(
            options.into(),
            sample_rate.try_into().unwrap(),
            num_channels.try_into().unwrap(),
            queue_size_ms.try_into().unwrap(),
        );

        let queue_size_samples = (queue_size_ms * sample_rate * num_channels) / 1000;
        Self {
            sys_handle,
            sample_rate,
            num_channels,
            queue_size_samples,
            processor: Arc::new(ProcessorCell::new()),
            pending: Arc::default(),
        }
    }

    pub fn sys_handle(&self) -> SharedPtr<sys_at::ffi::AudioTrackSource> {
        self.sys_handle.clone()
    }

    pub fn set_audio_options(&self, options: AudioSourceOptions) {
        self.sys_handle.set_audio_options(&sys_at::ffi::AudioSourceOptions::from(options))
    }

    pub fn audio_options(&self) -> AudioSourceOptions {
        self.sys_handle.audio_options().into()
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn num_channels(&self) -> u32 {
        self.num_channels
    }

    pub fn clear_buffer(&self) {
        {
            let mut pending = self.pending.lock();
            pending.samples.clear();
            pending.clears += 1;
        }
        self.sys_handle.clear_buffer();
    }

    /// Attach, replace, or remove an audio processor on this source.
    ///
    /// The processor gets 10 ms blocks. On a buffered source, samples that do not fill a block
    /// are held until a later capture completes it.
    ///
    /// The processor may call this from its own callbacks; the change then takes effect
    /// when the callback returns. A call from another thread waits for a running callback.
    pub fn set_processor(&self, processor: Option<Box<dyn AudioTrackProcessor>>) {
        self.processor.replace(processor.map(|processor| AudioProcessorSlot {
            processor,
            format: None,
            f32_buf: Vec::new(),
        }));
    }

    /// Remove any attached audio processor.
    pub fn clear_processor(&self) {
        self.set_processor(None);
    }

    /// Runs the attached processor over `input` in 10 ms blocks.
    ///
    /// Returns the samples to deliver, or `None` to deliver `input` as is. Samples that do not
    /// fill a block are kept for the next call, so the result can be shorter than `input`, or
    /// empty. Once no processor is attached, kept samples are delivered ahead of `input`.
    fn maybe_process(&self, input: &[i16]) -> Option<Vec<i16>> {
        let format = (self.sample_rate, self.num_channels);
        let block_len = ((self.sample_rate / 100) * self.num_channels) as usize;

        // Concurrent captures must not interleave their blocks. `pending` itself is not locked
        // while the processor runs, as the processor may call `clear_buffer`.
        let _hold = self.processor.hold();
        let (mut samples, clears) = {
            let mut pending = self.pending.lock();
            (std::mem::take(&mut pending.samples), pending.clears)
        };
        if block_len == 0 || !self.processor.is_ready() {
            if samples.is_empty() {
                return None;
            }
            samples.extend_from_slice(input);
            return Some(samples);
        }

        samples.extend_from_slice(input);
        let rest = samples.split_off(samples.len() - samples.len() % block_len);
        for block in samples.chunks_exact_mut(block_len) {
            self.processor.run(|slot, is_attached| {
                if !slot.ensure_init(format) || !is_attached() {
                    return;
                }
                slot.f32_buf.clear();
                slot.f32_buf.extend(block.iter().map(|&s| s as f32 * (1.0 / 32768.0)));
                if let Err(e) = slot.processor.process_f32(&mut slot.f32_buf) {
                    log::warn!("audio track processor error: {e}");
                    return;
                }
                for (dst, &s) in block.iter_mut().zip(&slot.f32_buf) {
                    *dst = (s * 32768.0).clamp(-32768.0, 32767.0) as i16;
                }
            });
        }
        let mut pending = self.pending.lock();
        if pending.clears == clears {
            pending.samples = rest;
        }
        Some(samples)
    }

    pub async fn capture_frame(&self, frame: &AudioFrame<'_>) -> Result<(), RtcError> {
        if self.sample_rate != frame.sample_rate || self.num_channels != frame.num_channels {
            return Err(RtcError {
                error_type: RtcErrorType::InvalidState,
                message: "sample_rate and num_channels don't match".to_owned(),
            });
        }

        // Fast path: no buffering
        if self.queue_size_samples == 0 {
            // frame size must be 10ms for fast path
            let expected_frames_per_ch = (self.sample_rate / 100) as usize;
            if frame.data.len() % (self.num_channels as usize) != 0 {
                return Err(RtcError {
                    error_type: RtcErrorType::InvalidState,
                    message: "frame.data length not divisible by channel count".to_owned(),
                });
            }
            let nb_frames = frame.data.len() / (self.num_channels as usize);
            if nb_frames != expected_frames_per_ch {
                return Err(RtcError {
                    error_type: RtcErrorType::InvalidState,
                    message: format!(
                        "direct capture requires 10ms frames: got {} frames, expected {}",
                        nb_frames, expected_frames_per_ch
                    ),
                });
            }

            let processed = self.maybe_process(frame.data.as_ref());
            let data_slice: &[i16] = processed.as_deref().unwrap_or_else(|| frame.data.as_ref());

            // Define a no-op callback for fast path (queue_size_ms=0)
            // This is safer than passing null, which can cause UB in release mode optimizations
            extern "C" fn noop_complete_callback(_ctx: *const sys_at::SourceContext) {
                // No-op: fast path completes synchronously, no callback needed
            }

            unsafe {
                // Use a valid no-op callback instead of null for safety
                // In release mode, transmuting null pointers can cause UB
                let noop_callback = sys_at::CompleteCallback(noop_complete_callback);
                let ok = self.sys_handle.capture_frame(
                    data_slice,
                    self.sample_rate,
                    self.num_channels,
                    nb_frames,
                    std::ptr::null(), // Context is still null - callback won't use it
                    noop_callback,
                );
                if !ok {
                    return Err(RtcError {
                        error_type: RtcErrorType::InvalidState,
                        message: "failed to capture frame without buffering".to_owned(),
                    });
                }
            }
            return Ok(());
        }

        // Buffered path.
        let processed = self.maybe_process(frame.data.as_ref());
        let data_slice: &[i16] = processed.as_deref().unwrap_or_else(|| frame.data.as_ref());

        extern "C" fn lk_audio_source_complete(userdata: *const sys_at::SourceContext) {
            let tx = unsafe { Box::from_raw(userdata as *mut oneshot::Sender<()>) };
            let _ = tx.send(());
        }

        // iterate over chunks of self._queue_size_samples
        for chunk in data_slice.chunks(self.queue_size_samples as usize) {
            let nb_frames = chunk.len() / self.num_channels as usize;
            let (tx, rx) = oneshot::channel::<()>();
            let ctx = Box::new(tx);
            let ctx_ptr = Box::into_raw(ctx) as *const sys_at::SourceContext;

            unsafe {
                // In the fast path, C++ never store / invoke on_complete / ctx.
                if !self.sys_handle.capture_frame(
                    chunk,
                    self.sample_rate,
                    self.num_channels,
                    nb_frames,
                    ctx_ptr,
                    sys_at::CompleteCallback(lk_audio_source_complete),
                ) {
                    return Err(RtcError {
                        error_type: RtcErrorType::InvalidState,
                        message: "failed to capture frame".to_owned(),
                    });
                }
            }

            let _ = rx.await;
        }

        Ok(())
    }
}

impl From<sys_at::ffi::AudioSourceOptions> for AudioSourceOptions {
    fn from(options: sys_at::ffi::AudioSourceOptions) -> Self {
        Self {
            echo_cancellation: options.echo_cancellation,
            noise_suppression: options.noise_suppression,
            auto_gain_control: options.auto_gain_control,
        }
    }
}

impl From<AudioSourceOptions> for sys_at::ffi::AudioSourceOptions {
    fn from(options: AudioSourceOptions) -> Self {
        Self {
            echo_cancellation: options.echo_cancellation,
            noise_suppression: options.noise_suppression,
            auto_gain_control: options.auto_gain_control,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Weak,
        },
        task::{Context, Poll, Waker},
        time::Duration,
    };

    use parking_lot::Mutex;

    use super::NativeAudioSource;
    use crate::{
        audio_frame::AudioFrame, audio_processor::AudioTrackProcessor,
        audio_source::AudioSourceOptions,
    };

    /// A buffering source is drained by a task that runs every 10 ms on a queue of its own.
    /// Dropping the source at any point of that task's work must end the task before the
    /// buffer it drains is freed.
    #[test]
    fn dropping_a_buffering_source_ends_its_drain_task_first() {
        const SAMPLE_RATE: u32 = 48_000;
        const QUEUE_MS: u32 = 10_000;
        // Fills the queue to the mark where a capture still completes at once, so every drain
        // moves the whole buffer and is long enough for a drop to land inside it.
        let samples = vec![0i16; (SAMPLE_RATE * QUEUE_MS / 1000) as usize];
        let frame = AudioFrame {
            data: samples.as_slice().into(),
            sample_rate: SAMPLE_RATE,
            num_channels: 1,
            samples_per_channel: samples.len() as u32,
        };
        for round in 0..300u64 {
            let source =
                NativeAudioSource::new(AudioSourceOptions::default(), SAMPLE_RATE, 1, QUEUE_MS);
            let captured =
                pin!(source.capture_frame(&frame)).poll(&mut Context::from_waker(Waker::noop()));
            assert!(matches!(captured, Poll::Ready(Ok(()))), "round {round}: {captured:?}");
            // Spread the drops over the drain task's 10 ms period.
            std::thread::sleep(Duration::from_micros(round * 37 % 10_000));
            drop(source);
        }
    }

    #[test]
    fn audio_processor_transforms_10ms_chunks() {
        struct GainProc {
            gain: f32,
            calls: Arc<AtomicUsize>,
            destroyed: Arc<AtomicUsize>,
        }
        impl AudioTrackProcessor for GainProc {
            fn process_f32(&mut self, samples: &mut [f32]) -> Result<(), String> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                for s in samples.iter_mut() {
                    *s *= self.gain;
                }
                Ok(())
            }
            fn destroy(&mut self) {
                self.destroyed.fetch_add(1, Ordering::Relaxed);
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let destroyed = Arc::new(AtomicUsize::new(0));
        let src = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        src.set_processor(Some(Box::new(GainProc {
            gain: 0.5,
            calls: calls.clone(),
            destroyed: destroyed.clone(),
        })));

        let input = vec![16384i16; 960]; // 20 ms = 2 x 10 ms chunks
        let out = src.maybe_process(&input).expect("processor should run");
        assert_eq!(out.len(), 960);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!((out[0] - 8192).abs() <= 1, "got {}", out[0]);

        src.clear_processor();
        assert_eq!(destroyed.load(Ordering::Relaxed), 1);
    }

    /// Negates every sample, and optionally removes itself during its first callback.
    struct Negate {
        blocks: Arc<Mutex<Vec<usize>>>,
        remove_from: Option<Weak<NativeAudioSource>>,
    }
    impl AudioTrackProcessor for Negate {
        fn process_f32(&mut self, samples: &mut [f32]) -> Result<(), String> {
            self.blocks.lock().push(samples.len());
            samples.iter_mut().for_each(|s| *s = -*s);
            if let Some(source) = self.remove_from.take() {
                source.upgrade().unwrap().clear_processor();
            }
            Ok(())
        }
    }

    #[test]
    fn partial_blocks_wait_for_the_processor() {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let src = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        src.set_processor(Some(Box::new(Negate { blocks: blocks.clone(), remove_from: None })));

        // Lengths that never line up with 480-sample blocks on their own.
        let input: Vec<i16> = (1..=2_640).collect();
        let mut output = Vec::new();
        let mut rest = input.as_slice();
        for len in [240, 240, 720, 1_440] {
            let (frame, tail) = rest.split_at(len);
            output.extend(src.maybe_process(frame).unwrap());
            rest = tail;
        }
        let expected: Vec<i16> = input[..2_400].iter().map(|s| -s).collect();
        assert_eq!(output, expected);
        assert_eq!(*blocks.lock(), [480; 5]);

        // Without a processor, the kept samples go out first and nothing is held back.
        src.clear_processor();
        let output = src.maybe_process(&[7; 240]).unwrap();
        assert_eq!(output[..240], input[2_400..]);
        assert_eq!(output[240..], [7; 240]);
        assert!(src.maybe_process(&[7; 240]).is_none());
    }

    #[test]
    fn clear_buffer_drops_partial_blocks() {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let src = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        src.set_processor(Some(Box::new(Negate { blocks, remove_from: None })));

        assert!(src.maybe_process(&[1; 240]).unwrap().is_empty());
        src.clear_buffer();
        assert_eq!(src.maybe_process(&[2; 480]).unwrap(), [-2; 480]);
    }

    #[test]
    fn clear_buffer_from_the_processor_drops_partial_blocks() {
        struct Clear(Weak<NativeAudioSource>);
        impl AudioTrackProcessor for Clear {
            fn process_f32(&mut self, _samples: &mut [f32]) -> Result<(), String> {
                self.0.upgrade().unwrap().clear_buffer();
                Ok(())
            }
        }

        let src = Arc::new(NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100));
        src.set_processor(Some(Box::new(Clear(Arc::downgrade(&src)))));

        assert_eq!(src.maybe_process(&[1; 720]).unwrap(), [1; 480]);
        // The 240 samples left over from the first call are gone.
        assert!(src.maybe_process(&[2; 240]).unwrap().is_empty());
        assert_eq!(src.maybe_process(&[2; 240]).unwrap(), [2; 480]);
    }

    #[tokio::test]
    async fn short_frames_are_accepted_by_a_buffered_source() {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let src = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        src.set_processor(Some(Box::new(Negate { blocks: blocks.clone(), remove_from: None })));

        for _ in 0..4 {
            let frame = AudioFrame {
                data: vec![1i16; 240].into(),
                sample_rate: 48_000,
                num_channels: 1,
                samples_per_channel: 240,
            };
            src.capture_frame(&frame).await.unwrap();
        }
        assert_eq!(*blocks.lock(), [480; 2]);
    }

    #[test]
    fn audio_processor_can_remove_itself() {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let src = Arc::new(NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100));
        src.set_processor(Some(Box::new(Negate {
            blocks: blocks.clone(),
            remove_from: Some(Arc::downgrade(&src)),
        })));

        // The block it was removed in is still processed, the next one is not.
        let output = src.maybe_process(&[1; 960]).unwrap();
        assert_eq!(output[..480], [-1; 480]);
        assert_eq!(output[480..], [1; 480]);
        assert_eq!(*blocks.lock(), [480]);
        assert!(src.maybe_process(&[1; 480]).is_none());
    }
}
