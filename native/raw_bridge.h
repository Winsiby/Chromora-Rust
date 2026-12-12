#pragma once
#include <cstddef>

// Stable POD owned by Chromora; LibRaw's ABI stays inside the C++ bridge.
struct ChromoraRawMetadata {
    char make[64];
    char model[64];
    char lens[128];
    char captured_at[20];
    double iso;
    double shutter;
    double aperture;
    double focal_length;
    double equivalent_focal_length;
    unsigned orientation;
};

// chromora_decode_raw status codes besides 0 (success) and -1 (generic failure).
// Keep in sync with src/core/raw.rs.
constexpr int CHROMORA_RAW_NO_CAMERA_MATRIX = -2;
constexpr int CHROMORA_RAW_UNDECODABLE_DATA = -3;

extern "C" int chromora_decode_raw(const wchar_t *dll_path, const wchar_t *source,
    unsigned short **pixels, unsigned int *width, unsigned int *height,
    ChromoraRawMetadata *metadata, char *error, size_t error_capacity);
extern "C" void chromora_free_raw(unsigned short *pixels);
