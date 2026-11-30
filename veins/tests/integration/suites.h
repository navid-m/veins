#pragma once

#include "test_support.h"

namespace vn::integration {

test::Suite core_suite();
test::Suite worktree_suite();
test::Suite history_suite();
test::Suite refs_suite();
test::Suite config_suite();
test::Suite merge_suite();
test::Suite rebase_suite();
test::Suite git_suite();
test::Suite protocol_suite();
test::Suite errors_suite();

} // namespace vn::integration
