#include "test_support.h"

#include "cli/cli.h"
#include "integration/suites.h"

#include <iostream>
#include <string>
#include <string_view>
#include <vector>

namespace {

std::vector<vn::test::Suite> suites() {
    return {
        vn::integration::core_suite(),     vn::integration::worktree_suite(),
        vn::integration::history_suite(),  vn::integration::refs_suite(),
        vn::integration::config_suite(),   vn::integration::merge_suite(),
        vn::integration::rebase_suite(),   vn::integration::git_suite(),
        vn::integration::protocol_suite(), vn::integration::errors_suite(),
    };
}

} // namespace

int main(int argc, char** argv) {
    // The protocol tests run in-process, so the client may re-exec this binary as
    // a stdio server.
    if (argc >= 2 && std::string_view(argv[1]) == "serve") {
        std::vector<std::string> args;
        args.reserve(static_cast<std::size_t>(argc));
        for (int i = 0; i < argc; ++i)
            args.emplace_back(argv[i]);
        return vn::cli_run(args);
    }

    std::string suite;
    for (int i = 1; i < argc; ++i) {
        const std::string_view arg = argv[i];
        if (arg == "--suite" && i + 1 < argc) {
            suite = argv[++i];
        } else if (arg == "--list") {
            for (const vn::test::Suite& item : suites())
                std::cout << item.name << "\n";
            return 0;
        } else {
            std::cerr << "unknown argument: " << arg << "\n";
            return 1;
        }
    }
    return vn::test::run_tests(suites(), suite);
}
