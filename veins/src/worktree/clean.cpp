#include "cli/local_commands.h"

#include "object/object.h"
#include "store/store.h"

#include <algorithm>
#include <cctype>
#include <iostream>
#include <set>
#include <string>
#include <string_view>
#include <vector>

namespace vn {

namespace {

bool clean_meta_name(std::string_view name) {
    return name == ".veins" || name == ".git";
}

bool clean_protected_name(std::string_view name) {
    return name == ".vnexclude" || name == ".gitignore" || name == ".vnattribs" ||
           name == ".vnmergedata";
}

bool clean_numbered_suffix(std::string_view suffix, std::string_view prefix) {
    if (!suffix.starts_with(prefix))
        return false;
    suffix.remove_prefix(prefix.size());
    if (suffix.empty())
        return false;
    for (char c : suffix) {
        if (c < '0' || c > '9')
            return false;
    }
    return true;
}

bool tracked_path(const std::vector<std::string>& tracked, std::string_view path) {
    return std::binary_search(tracked.begin(), tracked.end(), path);
}

bool clean_conflict_sidecar(const std::vector<std::string>& tracked, std::string_view rel) {
    const std::size_t dot = rel.rfind('.');
    if (dot == std::string_view::npos || dot == 0)
        return false;
    const std::string_view suffix = rel.substr(dot + 1);
    const bool sidecar = suffix == "base" || suffix == "ours" || suffix == "theirs" ||
                         clean_numbered_suffix(suffix, "base") ||
                         clean_numbered_suffix(suffix, "theirs");
    if (!sidecar)
        return false;
    return tracked_path(tracked, rel.substr(0, dot));
}

bool clean_is_ignored(const IgnoreRules& rules, std::string_view path) {
    return ignore_ignored(rules, path, false);
}

struct CleanScan {
    const fs::path& root;
    const std::vector<std::string>& tracked;
    std::vector<std::string> files;
};

std::string join_clean_rel(std::string_view base, std::string_view name) {
    if (base.empty())
        return std::string(name);
    std::string out(base);
    out.push_back('/');
    out.append(name);
    return out;
}

void scan_clean_dir(CleanScan& scan, std::string_view base, const IgnoreRules& parent_rules) {
    IgnoreRules rules = parent_rules;
    ignore_load_file(rules, scan.root, base, ".vnexclude");
    ignore_load_file(rules, scan.root, base, ".gitignore");

    const fs::path dir = base.empty() ? scan.root : scan.root / path_from_bytes(base);
    auto names = list_directory(dir);
    std::sort(names.begin(), names.end());
    for (const auto& name : names) {
        if (clean_meta_name(name))
            continue;
        const auto info = stat_path(dir / path_from_bytes(name));
        if (!info)
            continue;
        const std::string rel = join_clean_rel(base, name);
        if (info->kind == 2) {
            // A tracked directory entry is a submodule; do not descend into it.
            if (tracked_path(scan.tracked, rel))
                continue;
            scan_clean_dir(scan, rel, rules);
            continue;
        }
        if (clean_protected_name(name))
            continue;
        if (tracked_path(scan.tracked, rel))
            continue;
        if (clean_conflict_sidecar(scan.tracked, rel))
            continue;
        if (clean_is_ignored(rules, rel))
            scan.files.push_back(rel);
    }
}

bool prompt_remove(std::size_t count) {
    std::cout << "delete " << count << " ignored file(s)? [y/N] ";
    std::cout.flush();
    std::string line;
    if (!std::getline(std::cin, line))
        return false;
    while (!line.empty() && (line.back() == '\r' || line.back() == '\n' || line.back() == ' '))
        line.pop_back();
    std::size_t start = 0;
    while (start < line.size() && (line[start] == ' ' || line[start] == '\t'))
        ++start;
    line = line.substr(start);
    for (auto& c : line)
        c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return line == "y" || line == "yes";
}

void prune_empty_dirs(const fs::path& root, const std::vector<std::string>& files) {
    std::set<std::string> dirs;
    for (const auto& file : files) {
        std::size_t slash = file.rfind('/');
        while (slash != std::string::npos) {
            dirs.insert(file.substr(0, slash));
            if (slash == 0)
                break;
            slash = file.rfind('/', slash - 1);
        }
    }
    std::vector<std::string> ordered(dirs.begin(), dirs.end());
    std::sort(ordered.begin(), ordered.end(), [](const std::string& a, const std::string& b) {
        if (a.size() != b.size())
            return a.size() > b.size();
        return a > b;
    });
    for (const auto& dir : ordered) {
        std::error_code ec;
        fs::remove(root / path_from_bytes(dir), ec);
    }
}

} // namespace

int clean_run(const std::vector<std::string>& args) {
    bool force = false;
    for (std::size_t i = 2; i < args.size(); ++i) {
        const std::string& arg = args[i];
        if (arg == "-f" || arg == "--force") {
            force = true;
        } else if (!arg.empty() && arg.front() == '-') {
            error_prefix();
            std::cout << "unknown flag: " << arg << "\n";
            return 1;
        } else {
            error_prefix();
            std::cout << "clean takes no paths\n";
            return 1;
        }
    }

    const auto root = discover_repo(".");
    if (!root) {
        error_prefix();
        std::cout << "not a veins repository\n";
        return 1;
    }

    Store store = Store::open_all(*root);
    std::vector<std::string> tracked;
    if (auto view = current_view(*root, store)) {
        if (auto wc = working_copy_id(*view)) {
            auto loaded = load_commit(store, *wc);
            if (loaded) {
                auto entries = flatten_tree_checked(store, loaded->commit.root_tree);
                if (!entries) {
                    error_prefix();
                    std::cout << "cannot read working-copy tree\n";
                    return 1;
                }
                tracked.reserve(entries->size());
                for (const auto& entry : *entries)
                    tracked.push_back(entry.path);
                std::sort(tracked.begin(), tracked.end());
            }
        }
    }

    IgnoreRules rules = ignore_empty();
    ignore_load_root(rules, *root);
    CleanScan scan{*root, tracked, {}};
    scan_clean_dir(scan, "", rules);

    if (scan.files.empty()) {
        info_prefix();
        std::cout << "nothing to clean\n";
        return 0;
    }

    if (!force) {
        if (!stdin_is_terminal()) {
            error_prefix();
            std::cout << "clean requires -f when stdin is not a terminal\n";
            return 1;
        }
        if (!prompt_remove(scan.files.size())) {
            info_prefix();
            std::cout << "nothing removed\n";
            return 0;
        }
    }

    std::size_t removed = 0;
    std::size_t failed = 0;
    for (const auto& file : scan.files) {
        std::error_code ec;
        fs::remove(*root / path_from_bytes(file), ec);
        if (ec) {
            error_prefix();
            std::cout << "cannot remove: " << file << "\n";
            ++failed;
        } else {
            ++removed;
        }
    }
    prune_empty_dirs(*root, scan.files);

    info_prefix();
    std::cout << "removed " << removed << " ignored file(s)\n";
    return failed == 0 ? 0 : 1;
}

} // namespace vn
