#pragma once

#include "test_support.h"

namespace vn::unit {

test::Suite core_suite();
test::Suite object_suite();
test::Suite store_suite();
test::Suite worktree_suite();
test::Suite protocol_suite();

} // namespace vn::unit
