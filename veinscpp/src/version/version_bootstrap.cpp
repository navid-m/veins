#include "version/version.h"

#ifndef VN_VERSION
#define VN_VERSION ""
#endif

namespace vn {

const char* vn_version() {
    return VN_VERSION;
}

const char* vn_commit() {
    return "";
}

} // namespace vn
