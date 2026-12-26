/*
 * Copyright 2026 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#pragma once

#include <atomic>
#include <cstdint>
#include <map>
#include <mutex>

namespace livekit_ffi {

// CPU time of a codec: the threads that it starts, and the calls into it.
// macOS only, 0 elsewhere.
class Av2CpuMeter {
 public:
  // Call right before and after the codec starts its threads
  void BeforeStart();
  void AfterStart();
  // Call right before the codec ends its threads
  void BeforeStop() { TotalNs(); }

  // Adds the CPU time that this thread uses while the object exists
  class Call {
   public:
    explicit Call(Av2CpuMeter* meter);
    ~Call();

   private:
    Av2CpuMeter* const meter_;
    const uint64_t start_;
  };

  // Of all codecs so far: it never goes back
  uint64_t TotalNs();

 private:
  std::mutex mutex_;
  // CPU time by thread ID, which macOS does not use twice
  std::map<uint64_t, uint64_t> before_;
  std::map<uint64_t, uint64_t> threads_;
  uint64_t threads_ns_ = 0;
  std::atomic<uint64_t> calls_ns_{0};
};

extern Av2CpuMeter av2_encoder_cpu;
extern Av2CpuMeter av2_decoder_cpu;

}  // namespace livekit_ffi

// Nanoseconds of all encoders or decoders so far.
extern "C" uint64_t lk_av2_encoder_cpu_ns();
extern "C" uint64_t lk_av2_decoder_cpu_ns();
