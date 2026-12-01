#include "version/version.h"

#ifndef VN_VERSION
#define VN_VERSION ""
#endif

#include "vn_commit.h"

namespace vn {

const char* vn_version() {
    return VN_VERSION;
}

const char* vn_commit() {
    return VN_COMMIT;
}

} // namespace vn
