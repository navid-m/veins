#include "cli/local_commands.h"

#include "store/store.h"
#include "worktree/pathspec.h"

#include <iostream>
#include <string_view>

namespace vn {

namespace {

bool ex_is_flag(std::string_view arg) {
    return !arg.empty() && arg.front() == '-';
}

std::string_view trim(std::string_view b) {
    std::size_t start = 0;
    std::size_t end = b.size();
    while (start < end) {
        const char c = b[start];
        if (c != ' ' && c != '\t' && c != '\r' && c != '\n')
            break;
        ++start;
    }
    while (end > start) {
        const char c = b[end - 1];
        if (c != ' ' && c != '\t' && c != '\r' && c != '\n')
            break;
        --end;
    }
    return b.substr(start, end - start);
}

bool line_exists(std::string_view data, std::string_view pattern) {
    if (data.empty())
        return false;
    std::size_t start = 0;
    for (std::size_t pos = 0; pos <= data.size(); ++pos) {
        const bool at_end = pos == data.size();
        if (at_end || data[pos] == '\n') {
            if (trim(data.substr(start, pos - start)) == pattern)
                return true;
            start = pos + 1;
        }
    }
    return false;
}

} // namespace

int ex_run(const std::vector<std::string>& args) {
    std::vector<std::string> operands;
    bool end_flags = false;
    for (std::size_t i = 2; i < args.size(); ++i) {
        const std::string& arg = args[i];
        if (!end_flags && arg == "--") {
            end_flags = true;
        } else if (!end_flags && ex_is_flag(arg)) {
            error_prefix();
            std::cout << "unknown flag: " << arg << "\n";
            return 1;
        } else {
            operands.push_back(arg);
        }
    }
    if (operands.empty()) {
        error_prefix();
        std::cout << "ex requires at least one pattern\n";
        return 1;
    }

    const auto root = discover_repo(".");
    if (!root) {
        error_prefix();
        std::cout << "not a veins repository\n";
        return 1;
    }
    const auto cwd_rel = cwd_relative(*root);
    if (!cwd_rel) {
        error_prefix();
        std::cout << "cannot determine current directory\n";
        return 1;
    }

    std::vector<std::string> patterns;
    for (const auto& arg : operands) {
        auto norm = pathspec_normalize(*root, *cwd_rel, arg);
        if (!norm) {
            error_prefix();
            std::cout << "pattern is outside the repository: " << arg << "\n";
            return 1;
        }
        if (norm->empty() || !valid_path(*norm)) {
            error_prefix();
            std::cout << arg << "\n";
            std::cout << "not a valid exclude pattern\n";
            return 1;
        }
        patterns.push_back(std::move(*norm));
    }

    const fs::path exclude_path = *root / ".vnexclude";
    std::string data;
    if (auto existing = read_file_opt(exclude_path))
        data.assign(reinterpret_cast<const char*>(existing->data()), existing->size());

    std::string additions;
    std::vector<std::string> added;
    for (const auto& pattern : patterns) {
        if (line_exists(data, pattern))
            continue;
        bool duplicate = false;
        for (const auto& prior : added) {
            if (prior == pattern) {
                duplicate = true;
                break;
            }
        }
        if (duplicate)
            continue;
        if (additions.empty() && !data.empty() && data.back() != '\n')
            additions.push_back('\n');
        added.push_back(pattern);
        additions += pattern;
        additions.push_back('\n');
    }

    if (added.empty()) {
        info_prefix();
        std::cout << "no new exclude rules\n";
        return 0;
    }
    if (!append_file(exclude_path, bytes_of(additions))) {
        error_prefix();
        std::cout << "cannot write .vnexclude\n";
        return 1;
    }
    info_prefix();
    std::cout << "added " << added.size() << " exclude rule(s)\n";
    return 0;
}

} // namespace vn
