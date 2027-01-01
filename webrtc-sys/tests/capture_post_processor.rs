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

//! Repeated lifecycle of the capture post-processor. The callbacks and the live count are
//! process-wide, so this file holds a single test.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

use cxx::UniquePtr;
use webrtc_sys::{
    apm::ffi::{create_apm_with_capture_post_processor, AudioProcessingModule},
    capture_post_processor::{clear_callbacks, live_processors, set_callbacks},
    peer_connection_factory::ffi::create_peer_connection_factory,
};

const RATES: [i32; 2] = [48_000, 16_000];

static INIT_RATE: AtomicI32 = AtomicI32::new(0);
static BLOCKS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_init(sample_rate_hz: i32, _num_channels: i32) {
    INIT_RATE.store(sample_rate_hz, Ordering::Relaxed);
}

extern "C" fn halve(samples: *mut f32, num_frames: usize, sample_rate_hz: i32, channels: i32) {
    assert_eq!(num_frames as i32, sample_rate_hz / 100);
    BLOCKS.fetch_add(1, Ordering::Relaxed);
    let samples =
        unsafe { std::slice::from_raw_parts_mut(samples, num_frames * channels as usize) };
    samples.iter_mut().for_each(|s| *s *= 0.5);
}

extern "C" fn silence(samples: *mut f32, num_frames: usize, _sample_rate_hz: i32, channels: i32) {
    unsafe { std::slice::from_raw_parts_mut(samples, num_frames * channels as usize) }.fill(0.0);
}

/// Runs `process_stream` and returns `(result, output sample)`.
fn process_with(
    apm: &mut UniquePtr<AudioProcessingModule>,
    sample_rate: i32,
    src_len: usize,
    dst_len: usize,
) -> (i32, i16) {
    let src = vec![8_000i16; src_len.max(1)];
    let mut dst = vec![0i16; dst_len.max(1)];
    let result = unsafe {
        apm.pin_mut().process_stream(
            src.as_ptr(),
            src_len,
            dst.as_mut_ptr(),
            dst_len,
            sample_rate,
            1,
        )
    };
    (result, dst[dst.len() / 2])
}

/// Processes one 10 ms block of a constant signal and returns a sample of the result.
fn process(apm: &mut UniquePtr<AudioProcessingModule>, sample_rate: i32) -> i16 {
    let frames = sample_rate as usize / 100;
    let (result, sample) = process_with(apm, sample_rate, frames, frames);
    assert_eq!(result, 0);
    sample
}

#[test]
fn repeated_capture_post_processor_lifecycle() {
    assert_eq!(live_processors(), 0);

    for round in 0..10 {
        // Initialize, use, replace, clear, drop.
        set_callbacks(Some(on_init), Some(halve));
        let mut apm = create_apm_with_capture_post_processor();
        assert_eq!(live_processors(), 1);
        for rate in RATES {
            BLOCKS.store(0, Ordering::Relaxed);
            assert!((process(&mut apm, rate) - 4_000).abs() <= 1);
            assert_eq!(INIT_RATE.load(Ordering::Relaxed), rate);
            assert_eq!(BLOCKS.load(Ordering::Relaxed), 1);
        }
        set_callbacks(Some(on_init), Some(silence));
        assert_eq!(process(&mut apm, 48_000), 0);
        clear_callbacks();
        assert!((process(&mut apm, 48_000) - 8_000).abs() <= 1);
        drop(apm);
        assert_eq!(live_processors(), 0, "leaked in round {round}");

        // Dropped before the first block, with the callbacks still installed.
        set_callbacks(Some(on_init), Some(halve));
        drop(create_apm_with_capture_post_processor());
        assert_eq!(live_processors(), 0, "leaked in round {round}");

        // Initialization / processing failure: an invalid sample rate must not leak, and a later
        // valid block still runs. Keep src and dst the same length: ProcessStream writes dst
        // from the stream config and does not take a separate destination capacity.
        set_callbacks(Some(on_init), Some(halve));
        let mut apm = create_apm_with_capture_post_processor();
        assert_eq!(live_processors(), 1);
        BLOCKS.store(0, Ordering::Relaxed);
        let (bad_rate, _) = process_with(&mut apm, 0, 480, 480);
        assert_ne!(bad_rate, 0);
        assert_eq!(BLOCKS.load(Ordering::Relaxed), 0);
        assert!((process(&mut apm, 48_000) - 4_000).abs() <= 1);
        assert_eq!(BLOCKS.load(Ordering::Relaxed), 1);
        drop(apm);
        assert_eq!(live_processors(), 0, "leaked in round {round}");

        // Partial initialization: APM constructed, then dropped after a failed process and
        // before any successful block.
        set_callbacks(Some(on_init), Some(halve));
        let mut apm = create_apm_with_capture_post_processor();
        assert_eq!(live_processors(), 1);
        BLOCKS.store(0, Ordering::Relaxed);
        let (failed, _) = process_with(&mut apm, 0, 480, 480);
        assert_ne!(failed, 0);
        assert_eq!(BLOCKS.load(Ordering::Relaxed), 0);
        drop(apm);
        assert_eq!(live_processors(), 0, "leaked in round {round}");

        // The peer connection factory installs the processor and releases it on shutdown.
        let factory = create_peer_connection_factory();
        assert_eq!(live_processors(), 1);
        drop(factory);
        assert_eq!(live_processors(), 0, "leaked in round {round}");
        clear_callbacks();
    }
}
