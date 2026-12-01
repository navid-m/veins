#pragma once

#include "test_support.h"

#include "core/common.h"
#include "object/object.h"

#include <cstdint>
#include <string>
#include <string_view>
#include <vector>

namespace vn::unit {

inline Id make_id(std::uint8_t seed) {
    Id id{};
    for (std::size_t i = 0; i < id.size(); ++i)
        id[i] = static_cast<std::uint8_t>(seed + i);
    return id;
}

inline Id text_id(std::string_view text) {
    return object_id(TYPE_BLOB, bytes_of(text));
}

inline std::vector<std::uint8_t> bytes_from(std::string_view text) {
    return std::vector<std::uint8_t>(text.begin(), text.end());
}

struct TempDir {
    fs::path path;

    TempDir() {
        path = fs::temp_directory_path() / ("vn-unit-" + std::to_string(random_u64()));
        fs::create_directories(path);
    }

    ~TempDir() {
        std::error_code ec;
        fs::remove_all(path, ec);
    }
};

inline void fix_blake3_trailer(std::vector<std::uint8_t>& data) {
    if (data.size() < 33)
        return;
    data.resize(data.size() - 32);
    const auto digest = blake3_hash(bytes_of(data));
    data.insert(data.end(), digest.begin(), digest.end());
}

} // namespace vn::unit
