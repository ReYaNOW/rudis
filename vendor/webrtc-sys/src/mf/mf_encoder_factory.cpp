/*
 * Copyright 2025 LiveKit, Inc.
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

#include "mf_encoder_factory.h"

#include <memory>
#include <optional>
#include <utility>

#include "api/video_codecs/h264_profile_level_id.h"
#include "h264_encoder_impl.h"
#include "mf_common.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "rtc_base/logging.h"

namespace webrtc {

using livekit_ffi::ComPtr;
using livekit_ffi::HResultToString;

namespace {

// A hardware encoder MFT activated for probing. Releases all COM interfaces
// before calling ShutdownObject(), as IMFActivate::ActivateObject requires.
struct ProbeTransform {
  ComPtr<IMFActivate> activate;
  ComPtr<IMFTransform> transform;
  ComPtr<ICodecAPI> codec_api;
  ComPtr<IMFMediaEventGenerator> event_generator;

  ~ProbeTransform() {
    event_generator.Reset();
    codec_api.Reset();
    transform.Reset();
    if (activate) {
      activate->ShutdownObject();
    }
  }
};

HRESULT SetCodecApiUInt32(ICodecAPI* api, const GUID& guid, UINT32 value) {
  VARIANT v = {};
  v.vt = VT_UI4;
  v.ulVal = value;
  return api->SetValue(&guid, &v);
}

UINT32 ProbedLevelToMFLevel(H264Level level) {
  switch (level) {
    case H264Level::kLevel4_2:
      return eAVEncH264VLevel4_2;
    case H264Level::kLevel4:
      return eAVEncH264VLevel4;
    default:
      return eAVEncH264VLevel3_1;
  }
}

// Determines the highest H264 level (of the ones we care about) the MFT
// accepts, by offering output media types with MFT_SET_TYPE_TEST_ONLY.
// Level 4.0 is the minimum for 1080p30 — the point of this backend — with
// 4.2 preferred; 3.1 is the compatibility floor.
H264Level ProbeMaxLevel(IMFTransform* transform, DWORD output_stream_id) {
  struct Candidate {
    H264Level level;
    UINT32 mf_level;
    UINT32 width;
    UINT32 height;
  };
  const Candidate candidates[] = {
      {H264Level::kLevel4_2, eAVEncH264VLevel4_2, 1920, 1080},
      {H264Level::kLevel4, eAVEncH264VLevel4, 1920, 1080},
  };

  const auto* mf = livekit_ffi::GetMfFunctions();
  if (!mf) {
    return H264Level::kLevel3_1;
  }

  for (const Candidate& candidate : candidates) {
    ComPtr<IMFMediaType> type;
    if (FAILED(mf->create_media_type(&type))) {
      break;
    }
    type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
    type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
    type->SetUINT32(MF_MT_AVG_BITRATE, 5'000'000);
    MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, candidate.width,
                       candidate.height);
    MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, 30, 1);
    type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
    type->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base);
    type->SetUINT32(MF_MT_MPEG2_LEVEL, candidate.mf_level);

    HRESULT hr = transform->SetOutputType(output_stream_id, type.Get(),
                                          MFT_SET_TYPE_TEST_ONLY);
    if (SUCCEEDED(hr)) {
      return candidate.level;
    }
  }

  return H264Level::kLevel3_1;
}

// Mirrors MFH264EncoderImpl::ConfigureTransform() on a baseline 720p30 stream
// so broken/stub/headless driver MFTs that activate cleanly but fail media
// type negotiation, CBR rate control, or stream start are rejected at probe
// time and WebRTC falls back to OpenH264.
bool ProbeConfigureTransform(IMFTransform* transform,
                             ICodecAPI* codec_api,
                             DWORD input_stream_id,
                             DWORD output_stream_id,
                             H264Level level) {
  const auto* mf = livekit_ffi::GetMfFunctions();
  if (!mf) {
    return false;
  }

  constexpr UINT32 kProbeWidth = 1280;
  constexpr UINT32 kProbeHeight = 720;
  constexpr UINT32 kProbeFps = 30;
  constexpr UINT32 kProbeBitrateBps = 1'500'000;

  ComPtr<IMFMediaType> output_type;
  HRESULT hr = mf->create_media_type(&output_type);
  if (FAILED(hr)) {
    return false;
  }
  output_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
  output_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
  output_type->SetUINT32(MF_MT_AVG_BITRATE, kProbeBitrateBps);
  MFSetAttributeSize(output_type.Get(), MF_MT_FRAME_SIZE, kProbeWidth,
                     kProbeHeight);
  MFSetAttributeRatio(output_type.Get(), MF_MT_FRAME_RATE, kProbeFps, 1);
  output_type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
  output_type->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base);
  output_type->SetUINT32(MF_MT_MPEG2_LEVEL, ProbedLevelToMFLevel(level));

  hr = transform->SetOutputType(output_stream_id, output_type.Get(), 0);
  if (FAILED(hr)) {
    // Match MFH264EncoderImpl::ConfigureTransform(): some drivers reject an
    // explicit level and prefer deriving it.
    output_type->DeleteItem(MF_MT_MPEG2_LEVEL);
    hr = transform->SetOutputType(output_stream_id, output_type.Get(), 0);
  }
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING) << "Hardware H264 encoder MFT probe SetOutputType "
                           "failed: "
                        << HResultToString(hr);
    return false;
  }

  ComPtr<IMFMediaType> input_type;
  for (DWORD i = 0;; ++i) {
    ComPtr<IMFMediaType> candidate;
    hr = transform->GetInputAvailableType(input_stream_id, i, &candidate);
    if (FAILED(hr)) {
      break;
    }
    GUID subtype = {};
    candidate->GetGUID(MF_MT_SUBTYPE, &subtype);
    if (subtype == MFVideoFormat_NV12) {
      input_type = candidate;
      break;
    }
  }
  if (!input_type) {
    hr = mf->create_media_type(&input_type);
    if (FAILED(hr)) {
      return false;
    }
    input_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
    input_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
  }
  MFSetAttributeSize(input_type.Get(), MF_MT_FRAME_SIZE, kProbeWidth,
                     kProbeHeight);
  MFSetAttributeRatio(input_type.Get(), MF_MT_FRAME_RATE, kProbeFps, 1);
  input_type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);

  hr = transform->SetInputType(input_stream_id, input_type.Get(), 0);
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING) << "Hardware H264 encoder MFT probe SetInputType "
                           "failed: "
                        << HResultToString(hr);
    return false;
  }

  hr = SetCodecApiUInt32(codec_api, CODECAPI_AVEncCommonRateControlMode,
                         eAVEncCommonRateControlMode_CBR);
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING)
        << "Hardware H264 encoder MFT probe CBR rate control failed: "
        << HResultToString(hr);
    return false;
  }
  hr = SetCodecApiUInt32(codec_api, CODECAPI_AVEncCommonMeanBitRate,
                         kProbeBitrateBps);
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING)
        << "Hardware H264 encoder MFT probe mean bitrate failed: "
        << HResultToString(hr);
    return false;
  }

  hr = transform->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING)
        << "Hardware H264 encoder MFT probe NOTIFY_BEGIN_STREAMING failed: "
        << HResultToString(hr);
    return false;
  }
  hr = transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
  if (FAILED(hr)) {
    transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
    RTC_LOG(LS_WARNING)
        << "Hardware H264 encoder MFT probe NOTIFY_START_OF_STREAM failed: "
        << HResultToString(hr);
    return false;
  }

  transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, input_stream_id);
  transform->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
  transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
  return true;
}

// Activates and probes hardware H264 encoder MFTs in driver-preferred order
// (MFT_ENUM_FLAG_SORTANDFILTER), returning the highest supported H264 level of
// the first MFT that actually configures and starts streaming. Returns
// std::nullopt when none is usable so the factory falls back to software H264.
std::optional<H264Level> ProbeFirstUsableHwEncoder() {
  if (!livekit_ffi::EnsureComInitialized() || !livekit_ffi::EnsureMFStarted()) {
    return std::nullopt;
  }
  const auto* mf = livekit_ffi::GetMfFunctions();
  if (!mf) {
    return std::nullopt;
  }

  MFT_REGISTER_TYPE_INFO input_info = {MFMediaType_Video, MFVideoFormat_NV12};
  MFT_REGISTER_TYPE_INFO output_info = {MFMediaType_Video, MFVideoFormat_H264};

  IMFActivate** activates = nullptr;
  UINT32 count = 0;
  HRESULT hr = mf->mft_enum_ex(
      MFT_CATEGORY_VIDEO_ENCODER,
      MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, &input_info,
      &output_info, &activates, &count);
  if (FAILED(hr) || count == 0) {
    if (activates) {
      CoTaskMemFree(activates);
    }
    return std::nullopt;
  }

  std::optional<H264Level> result;
  for (UINT32 i = 0; i < count; ++i) {
    ProbeTransform probe;
    hr = activates[i]->ActivateObject(IID_PPV_ARGS(&probe.transform));
    if (FAILED(hr)) {
      RTC_LOG(LS_WARNING) << "Hardware H264 encoder MFT failed to activate: "
                          << HResultToString(hr);
      continue;
    }
    probe.activate = activates[i];

    ComPtr<IMFAttributes> attributes;
    if (SUCCEEDED(probe.transform->GetAttributes(&attributes)) && attributes) {
      UINT32 is_async = 0;
      attributes->GetUINT32(MF_TRANSFORM_ASYNC, &is_async);
      if (is_async) {
        hr = attributes->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
        if (FAILED(hr)) {
          RTC_LOG(LS_WARNING)
              << "Hardware H264 encoder MFT failed to unlock async mode: "
              << HResultToString(hr);
          continue;
        }
        hr = probe.transform.As(&probe.event_generator);
        if (FAILED(hr)) {
          RTC_LOG(LS_WARNING)
              << "Async hardware H264 encoder MFT missing "
                 "IMFMediaEventGenerator: "
              << HResultToString(hr);
          continue;
        }
      }
    }

    hr = probe.transform.As(&probe.codec_api);
    if (FAILED(hr)) {
      RTC_LOG(LS_WARNING)
          << "Hardware H264 encoder MFT does not expose ICodecAPI: "
          << HResultToString(hr);
      continue;
    }

    DWORD input_ids[1] = {0};
    DWORD output_ids[1] = {0};
    hr = probe.transform->GetStreamIDs(1, input_ids, 1, output_ids);
    if (hr == E_NOTIMPL) {
      input_ids[0] = 0;
      output_ids[0] = 0;
    } else if (FAILED(hr)) {
      RTC_LOG(LS_WARNING) << "Hardware H264 encoder MFT GetStreamIDs failed: "
                          << HResultToString(hr);
      continue;
    }

    const H264Level candidate_level =
        ProbeMaxLevel(probe.transform.Get(), output_ids[0]);
    if (!ProbeConfigureTransform(probe.transform.Get(), probe.codec_api.Get(),
                                 input_ids[0], output_ids[0],
                                 candidate_level)) {
      continue;
    }

    if (candidate_level == H264Level::kLevel3_1) {
      RTC_LOG(LS_WARNING) << "Hardware H264 encoder MFT rejected level 4.0+; "
                             "advertising level 3.1 (720p cap).";
    }
    result = candidate_level;
    break;
  }

  for (UINT32 i = 0; i < count; ++i) {
    activates[i]->Release();
  }
  CoTaskMemFree(activates);
  return result;
}

// Enumeration + activation can take tens of milliseconds; the answer cannot
// change within the process lifetime, so probe once and reuse across
// IsSupported() and the factory constructor.
std::optional<H264Level> ProbeEncoderLevel() {
  static const std::optional<H264Level> level =
      []() -> std::optional<H264Level> {
    std::optional<H264Level> probed = ProbeFirstUsableHwEncoder();
    if (!probed.has_value()) {
      RTC_LOG(LS_WARNING)
          << "No usable hardware H264 encoder MFT; MF encoding disabled.";
      return std::nullopt;
    }
    RTC_LOG(LS_INFO) << "MediaFoundation hardware H264 encoder is available.";
    return probed;
  }();
  return level;
}

}  // namespace

MFVideoEncoderFactory::MFVideoEncoderFactory() {
  if (livekit_ffi::IsMfDisabledByEnv()) {
    return;
  }
  const std::optional<H264Level> level = ProbeEncoderLevel();
  if (!level.has_value()) {
    return;
  }

  // Unlike the NVENC factory's hardcoded 42e01f (level 3.1, a 720p30 cap),
  // advertise the level the hardware actually accepts so 1080p can be
  // negotiated. Baseline-family only for now, matching the software H264
  // default; High is a possible later addition.
  supported_formats_.push_back(CreateH264Format(
      H264Profile::kProfileConstrainedBaseline, *level, "1"));
}

MFVideoEncoderFactory::~MFVideoEncoderFactory() {}

bool MFVideoEncoderFactory::IsSupported() {
  if (livekit_ffi::IsMfDisabledByEnv()) {
    return false;
  }
  return ProbeEncoderLevel().has_value();
}

std::unique_ptr<VideoEncoder> MFVideoEncoderFactory::Create(
    const Environment& env,
    const SdpVideoFormat& format) {
  for (const auto& supported_format : supported_formats_) {
    if (format.IsSameCodec(supported_format)) {
      if (format.name == "H264") {
        RTC_LOG(LS_INFO) << "Using MediaFoundation HW encoder for H264";
        return std::make_unique<MFH264EncoderImpl>(env, format);
      }
    }
  }
  return nullptr;
}

std::vector<SdpVideoFormat> MFVideoEncoderFactory::GetSupportedFormats()
    const {
  return supported_formats_;
}

std::vector<SdpVideoFormat> MFVideoEncoderFactory::GetImplementations()
    const {
  return supported_formats_;
}

}  // namespace webrtc
