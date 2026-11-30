#include "test_support.h"

#include "unit/suites.h"

#include <iostream>
#include <string>
#include <string_view>
#include <vector>

int main(int argc, char** argv) {
    const std::vector<vn::test::Suite> suites = {
        vn::unit::core_suite(),     vn::unit::object_suite(),   vn::unit::store_suite(),
        vn::unit::worktree_suite(), vn::unit::protocol_suite(),
    };

    std::string suite;
    for (int i = 1; i < argc; ++i) {
        const std::string_view arg = argv[i];
        if (arg == "--suite" && i + 1 < argc) {
            suite = argv[++i];
        } else if (arg == "--list") {
            for (const vn::test::Suite& item : suites)
                std::cout << item.name << "\n";
            return 0;
        } else {
            std::cerr << "unknown argument: " << arg << "\n";
            return 1;
        }
    }
    // Keep the historical alias that ran every unit suite.
    if (suite == "unit")
        suite.clear();
    return vn::test::run_tests(suites, suite);
}
