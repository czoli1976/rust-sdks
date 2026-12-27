#!/usr/bin/env python3
"""Build and run the AV2 adapter regression against matching macOS prebuilts."""

import os
from pathlib import Path
import platform
import shlex
import subprocess
import tempfile


def main():
    if platform.system() != "Darwin":
        raise SystemExit("This native test runner currently supports macOS only")
    webrtc = Path(os.environ["LK_CUSTOM_WEBRTC"]).resolve()
    codecs = Path(os.environ["LK_AV2_DIR"]).resolve()
    root = Path(__file__).resolve().parent.parent
    includes = [
        webrtc / "include",
        webrtc / "include/third_party/abseil-cpp",
        webrtc / "include/third_party/libyuv/include",
        codecs / "include",
        root / "src",
    ]
    defines = [
        "__STDC_CONSTANT_MACROS", "__STDC_FORMAT_MACROS", "_FORTIFY_SOURCE=3",
        "_LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_NONE", "NVALGRIND",
        "DYNAMIC_ANNOTATIONS_ENABLED=0", "WEBRTC_ENABLE_PROTOBUF=0",
        "WEBRTC_STRICT_FIELD_TRIALS=0", "WEBRTC_INCLUDE_INTERNAL_AUDIO_DEVICE",
        "RTC_USE_LIBAOM_AV1_ENCODER", "RTC_ENABLE_VP9", "RTC_ENABLE_H265",
        "RTC_DAV1D_IN_INTERNAL_DECODER_FACTORY", "WEBRTC_HAVE_SCTP",
        "WEBRTC_USE_H264", "WEBRTC_ENCODER_PSNR_STATS", "WEBRTC_LIBRARY_IMPL",
        "PROTOBUF_ENABLE_DEBUG_LOGGING_MAY_LEAK_PII=0",
        "WEBRTC_ENABLE_SYMBOL_EXPORT", "WEBRTC_ENABLE_AVX2",
        "WEBRTC_DEPRECATE_PLAN_B", "WEBRTC_NON_STATIC_TRACE_EVENT_HANDLERS=0",
        "WEBRTC_POSIX", "WEBRTC_MAC", "ABSL_ALLOCATOR_NOTHROW=1", "CHROMIUM",
        "LIBYUV_DISABLE_SME", "LIBYUV_DISABLE_SVE", "LIBYUV_DISABLE_SVE2",
    ]
    if platform.machine() == "arm64":
        defines += ["__ARM_NEON__=1", "WEBRTC_ARCH_ARM64", "WEBRTC_HAS_NEON"]
    frameworks = [
        "Foundation", "CoreFoundation", "CoreGraphics", "CoreVideo",
        "CoreMedia", "AVFoundation", "VideoToolbox", "AudioToolbox",
        "CoreAudio", "Security", "IOSurface", "AppKit",
    ]
    with tempfile.TemporaryDirectory(prefix="av2-encoder-test-") as directory:
        binary = str(Path(directory) / "av2_encoder_test")
        cmd = shlex.split(os.environ.get("CXX", "clang++")) + ["-std=c++20", "-O2"]
        cmd += ["-I" + str(path) for path in includes]
        cmd += ["-D" + value for value in defines]
        cmd += [str(root / "test/av2_encoder_lifecycle_test.cc"),
                str(webrtc / "lib/libwebrtc.a"),
                str(codecs / "lib/libsvtav2.dylib"), "-o", binary]
        for framework in frameworks:
            cmd += ["-framework", framework]
        cmd += ["-lpthread", "-lresolv"]
        subprocess.run(cmd, check=True, timeout=180)
        env = dict(os.environ, LK_AV2_PRESET="12", LK_AV2_LP="3")
        subprocess.run([binary], env=env, check=True, timeout=60)


if __name__ == "__main__":
    main()
