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

#include "av2/av2_cpu.h"

#if defined(__APPLE__)
#include <mach/mach.h>
#include <time.h>
#endif

namespace livekit_ffi {
namespace {

// CPU time of each thread of the process
std::map<uint64_t, uint64_t> Threads() {
  std::map<uint64_t, uint64_t> threads;
#if defined(__APPLE__)
  thread_act_array_t ports;
  mach_msg_type_number_t count;
  if (task_threads(mach_task_self(), &ports, &count) != KERN_SUCCESS) {
    return threads;
  }
  for (mach_msg_type_number_t i = 0; i < count; i++) {
    thread_identifier_info_data_t id;
    mach_msg_type_number_t id_size = THREAD_IDENTIFIER_INFO_COUNT;
    thread_basic_info_data_t info;
    mach_msg_type_number_t info_size = THREAD_BASIC_INFO_COUNT;
    if (thread_info(ports[i], THREAD_IDENTIFIER_INFO,
                    reinterpret_cast<thread_info_t>(&id),
                    &id_size) == KERN_SUCCESS &&
        thread_info(ports[i], THREAD_BASIC_INFO,
                    reinterpret_cast<thread_info_t>(&info),
                    &info_size) == KERN_SUCCESS) {
      const uint64_t seconds =
          info.user_time.seconds + info.system_time.seconds;
      const uint64_t microseconds =
          info.user_time.microseconds + info.system_time.microseconds;
      threads[id.thread_id] = (seconds * 1000000 + microseconds) * 1000;
    }
    mach_port_deallocate(mach_task_self(), ports[i]);
  }
  vm_deallocate(mach_task_self(), reinterpret_cast<vm_address_t>(ports),
                count * sizeof(ports[0]));
#endif
  return threads;
}

uint64_t OwnNs() {
#if defined(__APPLE__)
  return clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID);
#else
  return 0;
#endif
}

}  // namespace

Av2CpuMeter av2_encoder_cpu;
Av2CpuMeter av2_decoder_cpu;

void Av2CpuMeter::BeforeStart() {
  std::lock_guard<std::mutex> lock(mutex_);
  before_ = Threads();
}

void Av2CpuMeter::AfterStart() {
  std::lock_guard<std::mutex> lock(mutex_);
  threads_.clear();
  for (const auto& [id, ns] : Threads()) {
    if (!before_.count(id)) {
      threads_[id] = 0;
    }
  }
}

uint64_t Av2CpuMeter::TotalNs() {
  std::lock_guard<std::mutex> lock(mutex_);
  if (!threads_.empty()) {
    const std::map<uint64_t, uint64_t> now = Threads();
    for (auto& [id, last] : threads_) {
      const auto thread = now.find(id);
      if (thread != now.end() && thread->second > last) {
        threads_ns_ += thread->second - last;
        last = thread->second;
      }
    }
  }
  return threads_ns_ + calls_ns_;
}

Av2CpuMeter::Call::Call(Av2CpuMeter* meter) : meter_(meter), start_(OwnNs()) {}

Av2CpuMeter::Call::~Call() {
  meter_->calls_ns_ += OwnNs() - start_;
}

}  // namespace livekit_ffi

extern "C" uint64_t lk_av2_encoder_cpu_ns() {
  return livekit_ffi::av2_encoder_cpu.TotalNs();
}

extern "C" uint64_t lk_av2_decoder_cpu_ns() {
  return livekit_ffi::av2_decoder_cpu.TotalNs();
}
