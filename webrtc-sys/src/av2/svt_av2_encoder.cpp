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

#include <algorithm>
#include <atomic>
#include <cstdlib>
#include <map>
#include <memory>
#include <optional>
#include <thread>
#include <utility>
#include <vector>

#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "api/video/video_frame_buffer.h"
#include "api/video_codecs/video_encoder.h"
#include "av2/av2_codec.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"
#include "rtc_base/synchronization/mutex.h"
#include "svt_av2_enc.h"

namespace livekit_ffi {
namespace {

// Frames in the encoder before new ones are dropped: a late frame is worth less
// than a short delay.
constexpr size_t kMaxFramesInEncoder = 3;

int EnvInt(const char* name, int fallback) {
  const char* value = std::getenv(name);
  return value && *value ? std::atoi(value) : fallback;
}

class SvtAv2Encoder final : public webrtc::VideoEncoder {
 public:
  ~SvtAv2Encoder() override { Release(); }

  int InitEncode(const webrtc::VideoCodec* codec,
                 const Settings& settings) override {
    if (!codec || codec->width < 1 || codec->height < 1 ||
        codec->maxFramerate < 1) {
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    if (codec->numberOfSimulcastStreams > 1) {
      return WEBRTC_VIDEO_CODEC_ERR_SIMULCAST_PARAMETERS_NOT_SUPPORTED;
    }
    StopEncoder();

    SvtAv2EncConfiguration config;
    if (svt_av2_enc_init_handle(&encoder_, &config) != SVT_ErrorNone) {
      encoder_ = nullptr;
      return WEBRTC_VIDEO_CODEC_MEMORY;
    }
    width_ = codec->width;
    height_ = codec->height;
    framerate_ = codec->maxFramerate;
    bitrate_bps_ = std::max(codec->startBitrate, 30u) * 1000;
    // Presets above 9 are for sizes over 360p
    const int preset = width_ * height_ > 640 * 360 ? 10 : 9;
    config.enc_mode = static_cast<int8_t>(EnvInt("LK_AV2_PRESET", preset));
    // At least 2: with 1 the encoder has no threads of its own
    config.level_of_parallelism = static_cast<uint32_t>(std::max(
        2, EnvInt("LK_AV2_LP", std::min(settings.number_of_cores, 6))));
    config.source_width = width_;
    config.source_height = height_;
    config.frame_rate_numerator = framerate_;
    config.frame_rate_denominator = 1;
    config.encoder_bit_depth = 8;
    config.pred_structure = LOW_DELAY;
    config.rate_control_mode = SVT_AV2_RC_MODE_CBR;
    config.target_bit_rate = bitrate_bps_;
    config.intra_period_length = -1;  // key frames only on request
    config.rtc = true;
    // This bounds the target, not output bytes; keep WebRTC's dropper enabled.
    config.max_intra_bitrate_pct = 300;
    if (svt_av2_enc_set_parameter(encoder_, &config) != SVT_ErrorNone ||
        svt_av2_enc_init(encoder_) != SVT_ErrorNone) {
      RTC_LOG(LS_ERROR) << "SVT-AV2 rejected " << width_ << "x" << height_;
      svt_av2_enc_deinit_handle(encoder_);
      encoder_ = nullptr;
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    RTC_LOG(LS_INFO) << "SVT-AV2 " << width_ << "x" << height_ << " preset "
                     << static_cast<int>(config.enc_mode) << " lp "
                     << config.level_of_parallelism << " "
                     << bitrate_bps_ / 1000 << " kbps";
    next_pts_ = 0;
    paused_ = rate_changed_ = framerate_changed_ = false;
    key_frame_due_ = true;
    drop_next_frame_ = false;
    receive_failed_ = false;
    nv12_input_supported_.store(true);
#ifdef SVT_BUFFERFLAG_INPUT_NV12
    nv12_logged_ = false;
#endif
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterEncodeCompleteCallback(
      webrtc::EncodedImageCallback* callback) override {
    webrtc::MutexLock lock(&callback_mutex_);
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    StopEncoder();
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Encode(
      const webrtc::VideoFrame& frame,
      const std::vector<webrtc::VideoFrameType>* frame_types) override {
    if (!encoder_ || receive_failed_) {
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    }
    if (frame_types &&
        std::find(frame_types->begin(), frame_types->end(),
                  webrtc::VideoFrameType::kVideoFrameKey) !=
            frame_types->end()) {
      key_frame_due_ = true;
    }
    if (paused_) {
      drop_next_frame_ = false;
      NotifyDropped(frame.rtp_timestamp());
      return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
    }
    if (drop_next_frame_.exchange(false)) {
      NotifyDropped(frame.rtp_timestamp());
      return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
    }
    if (static_cast<uint32_t>(frame.width()) != width_ ||
        static_cast<uint32_t>(frame.height()) != height_) {
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    bool full;
    {
      webrtc::MutexLock lock(&frames_mutex_);
      full = frames_.size() >= kMaxFramesInEncoder;
    }
    if (full) {
      NotifyDropped(frame.rtp_timestamp());
      return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
    }
    webrtc::scoped_refptr<webrtc::VideoFrameBuffer> raw_buffer =
        frame.video_frame_buffer();
    if (!raw_buffer) {
      return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
    }

    // Hold a ref until svt_av2_enc_send_picture() returns (SVT-AV2 copies the
    // picture synchronously before returning).
    SvtIOFormat picture = {};
    uint32_t input_flags = 0;
    webrtc::scoped_refptr<webrtc::VideoFrameBuffer> mapped_buffer;
    webrtc::scoped_refptr<webrtc::I420BufferInterface> i420_buffer;
#ifdef SVT_BUFFERFLAG_INPUT_NV12
    bool using_nv12 = false;
    if (nv12_input_supported_.load()) {
      if (raw_buffer->type() == webrtc::VideoFrameBuffer::Type::kNative) {
        webrtc::VideoFrameBuffer::Type preferred_types[] = {
            webrtc::VideoFrameBuffer::Type::kNV12,
            webrtc::VideoFrameBuffer::Type::kI420};
        mapped_buffer = raw_buffer->GetMappedFrameBuffer(preferred_types);
        if (mapped_buffer) {
          raw_buffer = mapped_buffer;
        }
      }
      if (raw_buffer->type() == webrtc::VideoFrameBuffer::Type::kNV12) {
        const webrtc::NV12BufferInterface* nv12 = raw_buffer->GetNV12();
        if (!nv12) {
          return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
        }
        picture.luma = const_cast<uint8_t*>(nv12->DataY());
        picture.cb = const_cast<uint8_t*>(nv12->DataUV());
        picture.cr = nullptr;
        picture.y_stride = nv12->StrideY();
        picture.cb_stride = nv12->StrideUV();
        picture.cr_stride = 0;
        input_flags = SVT_BUFFERFLAG_INPUT_NV12;
        using_nv12 = true;
      }
    }
    if (!using_nv12)
#endif
    {
      i420_buffer = raw_buffer->ToI420();
      if (!i420_buffer) {
        return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
      }
      FillPlanarPicture(*i420_buffer, &picture);
    }

    const uint32_t chroma_width = (width_ + 1) / 2;
    const uint32_t chroma_height = (height_ + 1) / 2;

    SvtBufferHeaderType input = {};
    input.size = sizeof(input);
    input.p_buffer = reinterpret_cast<uint8_t*>(&picture);
    input.n_filled_len = width_ * height_ + 2 * chroma_width * chroma_height;
    input.pts = next_pts_;
    input.flags = input_flags;
    input.pic_type =
        key_frame_due_ ? SVT_AV2_KEY_PICTURE : SVT_AV2_INVALID_PICTURE;

    SvtAv2RateInfo rate = {};
    rate.target_bit_rate = bitrate_bps_;
    SvtPrivDataNode rate_node = {};
    rate_node.node_type = RATE_CHANGE_EVENT;
    rate_node.data = &rate;
    rate_node.size = sizeof(rate);
    if (rate_changed_) {
      input.p_app_private = &rate_node;
    }
    SvtAv2FrameRateInfo framerate = {};
    framerate.frame_rate_numerator = framerate_;
    framerate.frame_rate_denominator = 1;
    SvtPrivDataNode framerate_node = {};
    framerate_node.node_type = FRAME_RATE_CHANGE_EVENT;
    framerate_node.data = &framerate;
    framerate_node.size = sizeof(framerate);
    if (framerate_changed_) {
      framerate_node.next = static_cast<SvtPrivDataNode*>(input.p_app_private);
      input.p_app_private = &framerate_node;
    }

    {
      webrtc::MutexLock lock(&frames_mutex_);
      frames_.emplace(next_pts_,
                      FrameInfo{frame.rtp_timestamp(), frame.ntp_time_ms(),
                                frame.render_time_ms(), frame.rotation(),
                                frame.color_space()});
    }
    SvtErrorType error = svt_av2_enc_send_picture(encoder_, &input);
#ifdef SVT_BUFFERFLAG_INPUT_NV12
    if (using_nv12 && error == SVT_ErrorBadParameter) {
      // The runtime libsvtav2 may predate per-frame NV12 input flags and
      // reject cr == nullptr. Retry once as planar I420 and disable NV12
      // only if that retry succeeds, so unrelated parameter errors do not
      // permanently disable NV12 for the rest of the session.
      i420_buffer = raw_buffer->ToI420();
      if (!i420_buffer) {
        webrtc::MutexLock lock(&frames_mutex_);
        frames_.erase(next_pts_);
        return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
      }
      FillPlanarPicture(*i420_buffer, &picture);
      input.flags = 0;
      error = svt_av2_enc_send_picture(encoder_, &input);
      if (error == SVT_ErrorNone) {
        RTC_LOG(LS_WARNING)
            << "SVT-AV2 runtime rejected NV12 input; falling back to planar I420";
        nv12_input_supported_.store(false);
      }
    } else if (using_nv12 && error == SVT_ErrorNone && !nv12_logged_) {
      RTC_LOG(LS_INFO) << "SVT-AV2 using direct NV12 input";
      nv12_logged_ = true;
    }
#endif
    if (error != SVT_ErrorNone) {
      RTC_LOG(LS_ERROR) << "svt_av2_enc_send_picture failed: " << error;
      webrtc::MutexLock lock(&frames_mutex_);
      frames_.erase(next_pts_);
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    next_pts_++;
    key_frame_due_ = rate_changed_ = framerate_changed_ = false;
    if (!receiver_.joinable()) {
      receiver_ = std::thread([this] { ReceivePackets(); });
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  void SetRates(const RateControlParameters& parameters) override {
    const uint32_t bitrate = parameters.bitrate.get_sum_bps();
    paused_ = bitrate == 0;
    if (!paused_ && bitrate != bitrate_bps_) {
      bitrate_bps_ = bitrate;
      rate_changed_ = true;
    }
    const uint32_t framerate =
        static_cast<uint32_t>(parameters.framerate_fps + 0.5);
    // The measured rate moves by a frame all the time
    if (framerate >= 1 && std::abs(static_cast<int>(framerate) -
                                   static_cast<int>(framerate_)) > 2) {
      framerate_ = framerate;
      framerate_changed_ = true;
    }
  }

  EncoderInfo GetEncoderInfo() const override {
    EncoderInfo info;
    info.implementation_name = "SVT-AV2";
    // WebRTC holds the QP of an unknown codec against H.264's limits, 26 and 36.
    // The quantizer index goes to 255, so the picture would shrink for no
    // reason. Without a trusted QP it uses resolution_bitrate_limits instead.
    info.is_qp_trusted = false;
    // The experimental controller still needs WebRTC's input-drop protection.
    info.has_trusted_rate_controller = false;
    info.supports_native_handle = false;
    info.is_hardware_accelerated = false;
    info.supports_simulcast = false;
#ifdef SVT_BUFFERFLAG_INPUT_NV12
    if (nv12_input_supported_.load()) {
      info.preferred_pixel_formats = {webrtc::VideoFrameBuffer::Type::kNV12,
                                      webrtc::VideoFrameBuffer::Type::kI420};
    } else {
      info.preferred_pixel_formats = {webrtc::VideoFrameBuffer::Type::kI420};
    }
#else
    info.preferred_pixel_formats = {webrtc::VideoFrameBuffer::Type::kI420};
#endif
    // Pixels, lowest bitrate to start at, lowest and highest bitrate. WebRTC
    // goes to the next smaller size under 80% of the second number, and to the
    // next larger one over 95% of the last, so the ranges overlap.
    info.resolution_bitrate_limits = {
        {320 * 180, 0, 30'000, 110'000},
        {480 * 270, 100'000, 30'000, 160'000},
        {640 * 360, 150'000, 30'000, 700'000},
        {960 * 540, 500'000, 30'000, 1'200'000},
        {1280 * 720, 800'000, 30'000, 4'000'000},
        {1920 * 1080, 2'000'000, 30'000, 8'000'000},
    };
    return info;
  }

 private:
  static void FillPlanarPicture(const webrtc::I420BufferInterface& buffer,
                                SvtIOFormat* picture) {
    picture->luma = const_cast<uint8_t*>(buffer.DataY());
    picture->cb = const_cast<uint8_t*>(buffer.DataU());
    picture->cr = const_cast<uint8_t*>(buffer.DataV());
    picture->y_stride = buffer.StrideY();
    picture->cb_stride = buffer.StrideU();
    picture->cr_stride = buffer.StrideV();
  }

  struct FrameInfo {
    uint32_t rtp_timestamp;
    int64_t ntp_time_ms;
    int64_t capture_time_ms;
    webrtc::VideoRotation rotation;
    std::optional<webrtc::ColorSpace> color_space;
  };

  // Report an input omitted before SVT can use it as a reference.
  void NotifyDropped(uint32_t timestamp) {
    webrtc::MutexLock lock(&callback_mutex_);
    if (callback_) {
      callback_->OnFrameDropped(timestamp, 0, true);
    }
  }

  void StopEncoder() {
    if (!encoder_) {
      return;
    }
    if (receiver_.joinable()) {
      SvtBufferHeaderType end = {};
      end.size = sizeof(end);
      end.flags = SVT_BUFFERFLAG_EOS;
      end.pic_type = SVT_AV2_INVALID_PICTURE;
      svt_av2_enc_send_picture(encoder_, &end);
      receiver_.join();
    }
    svt_av2_enc_deinit(encoder_);
    svt_av2_enc_deinit_handle(encoder_);
    encoder_ = nullptr;
    webrtc::MutexLock lock(&frames_mutex_);
    frames_.clear();
  }

  // Runs in its own thread. svt_av2_enc_get_packet() waits for a packet in
  // low-delay mode.
  void ReceivePackets() {
    for (bool end = false; !end;) {
      SvtBufferHeaderType* packet = nullptr;
      const SvtErrorType error =
          svt_av2_enc_get_packet(encoder_, &packet, /*pic_send_done=*/0);
      if (error == SVT_NoErrorEmptyQueue) {
        std::this_thread::sleep_for(std::chrono::microseconds(500));
        continue;
      }
      if (error != SVT_ErrorNone || !packet) {
        RTC_LOG(LS_ERROR) << "svt_av2_enc_get_packet failed: " << error;
        receive_failed_ = true;
        return;
      }
      end = packet->flags & SVT_BUFFERFLAG_EOS;
      if (packet->n_filled_len) {
        Deliver(*packet);
      }
      svt_av2_enc_release_out_buffer(&packet);
    }
  }

  void Deliver(const SvtBufferHeaderType& packet) {
    std::optional<FrameInfo> info;
    {
      webrtc::MutexLock lock(&frames_mutex_);
      auto it = frames_.find(packet.pts);
      if (it != frames_.end()) {
        info = std::move(it->second);
        frames_.erase(it);
      }
    }
    if (!info) {
      return;
    }
    webrtc::EncodedImage image;
    image.SetEncodedData(webrtc::EncodedImageBuffer::Create(
        packet.p_buffer, packet.n_filled_len));
    image._encodedWidth = width_;
    image._encodedHeight = height_;
    image.SetRtpTimestamp(info->rtp_timestamp);
    image.ntp_time_ms_ = info->ntp_time_ms;
    image.capture_time_ms_ = info->capture_time_ms;
    image.rotation_ = info->rotation;
    image.SetColorSpace(info->color_space);
    image._frameType = packet.pic_type == SVT_AV2_KEY_PICTURE
                           ? webrtc::VideoFrameType::kVideoFrameKey
                           : webrtc::VideoFrameType::kVideoFrameDelta;
    image.qp_ = packet.qp;

    webrtc::CodecSpecificInfo codec_info;
    codec_info.codecType = webrtc::kVideoCodecGeneric;
    codec_info.end_of_picture = true;

    webrtc::MutexLock lock(&callback_mutex_);
    if (callback_) {
      const auto result = callback_->OnEncodedImage(image, &codec_info);
      if (result.drop_next_frame) {
        drop_next_frame_ = true;
      }
    }
  }

  SvtComponentType* encoder_ = nullptr;
  std::thread receiver_;
  std::atomic<bool> receive_failed_{false};
  std::atomic<bool> nv12_input_supported_{true};
  std::atomic<bool> drop_next_frame_{false};
  uint32_t width_ = 0;
  uint32_t height_ = 0;
  uint32_t framerate_ = 0;
  uint32_t bitrate_bps_ = 0;
  int64_t next_pts_ = 0;
  bool paused_ = false;
#ifdef SVT_BUFFERFLAG_INPUT_NV12
  bool nv12_logged_ = false;
#endif
  // Kept until a frame is sent
  bool key_frame_due_ = false;
  bool rate_changed_ = false;
  bool framerate_changed_ = false;

  webrtc::Mutex callback_mutex_;
  webrtc::EncodedImageCallback* callback_ = nullptr;
  webrtc::Mutex frames_mutex_;
  std::map<int64_t, FrameInfo> frames_;  // in the encoder, by pts
};

class Av2EncoderFactory final : public webrtc::VideoEncoderFactory {
 public:
  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    return {webrtc::SdpVideoFormat(kAv2CodecName)};
  }

  std::unique_ptr<webrtc::VideoEncoder> Create(
      const webrtc::Environment&,
      const webrtc::SdpVideoFormat&) override {
    return std::make_unique<SvtAv2Encoder>();
  }
};

}  // namespace

std::unique_ptr<webrtc::VideoEncoderFactory> CreateAv2EncoderFactory() {
  return std::make_unique<Av2EncoderFactory>();
}

}  // namespace livekit_ffi
