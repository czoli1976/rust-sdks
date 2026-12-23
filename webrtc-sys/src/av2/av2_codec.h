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

#include <memory>

#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_encoder_factory.h"

namespace livekit_ffi {

// Experimental: AV2 has no RTP payload format or registered SDP name yet. An
// unknown name makes WebRTC use its generic payload format, which only marks
// key frames and the first packet of a frame.
inline constexpr char kAv2CodecName[] = "AV2X";

// SVT-AV2
std::unique_ptr<webrtc::VideoEncoderFactory> CreateAv2EncoderFactory();

// dav2d
std::unique_ptr<webrtc::VideoDecoder> CreateAv2Decoder();

}  // namespace livekit_ffi
