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

pub type InitFn = extern "C" fn(sample_rate_hz: i32, num_channels: i32);
pub type ProcessFn =
    extern "C" fn(interleaved: *mut f32, num_frames: usize, sample_rate_hz: i32, num_channels: i32);

extern "C" {
    fn lk_set_capture_post_processor_callbacks(
        init_fn: Option<InitFn>,
        process_fn: Option<ProcessFn>,
    );
    fn lk_clear_capture_post_processor_callbacks();
    fn lk_live_capture_post_processors() -> usize;
}

pub fn set_callbacks(init_fn: Option<InitFn>, process_fn: Option<ProcessFn>) {
    unsafe { lk_set_capture_post_processor_callbacks(init_fn, process_fn) };
}

pub fn clear_callbacks() {
    unsafe { lk_clear_capture_post_processor_callbacks() };
}

/// Number of native capture post-processors alive in the process, for lifecycle tests.
#[doc(hidden)]
pub fn live_processors() -> usize {
    unsafe { lk_live_capture_post_processors() }
}
