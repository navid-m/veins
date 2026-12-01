#include "cli/local_commands.h"
#include "store/store.h"
#include "worktree/pathspec.h"
#include "worktree/worktree.h"

#include <algorithm>
#include <iostream>

namespace vn {

namespace {

bool bmk_is_flag(std::string_view arg) {
    return !arg.empty() && arg.front() == '-';
}

bool bmk_contains(std::string_view name, std::string_view needle) {
    return !needle.empty() && name.find(needle) != std::string_view::npos;
}

bool valid_bookmark_name(std::string_view name) {
    if (name.empty() || name.size() > MAX_NAME_LEN)
        return false;
    const auto first = static_cast<unsigned char>(name.front());
    if (first == '-' || first == '/' || first == '.')
        return false;
    const auto last = static_cast<unsigned char>(name.back());
    if (last == '/' || last == '.')
        return false;
    for (char raw : name) {
        const auto c = static_cast<unsigned char>(raw);
        if (c == 0 || c == ' ' || c < 32 || c == 127)
            return false;
        if (c == '~' || c == '^' || c == ':' || c == '?' || c == '*' || c == '[' || c == '\\')
            return false;
    }
    if (bmk_contains(name, "..") || bmk_contains(name, "@{") || bmk_contains(name, "//"))
        return false;
    if (name == "@")
        return false;
    if (name.size() >= 5 && name.substr(name.size() - 5) == ".lock")
        return false;
    return true;
}

std::string short_commit(const Id& id, std::size_t n = 12) {
    if (n == 0)
        n = 12;
    n = std::min<std::size_t>(n, 64);
    return hex_encode(id).substr(0, n);
}

void bmk_print_cell(std::string_view text, std::size_t width) {
    std::cout << text;
    for (std::size_t i = text.size(); i < width; ++i)
        std::cout << ' ';
}

bool bookmark_points_at(const Bookmark& bookmark, const Id& target) {
    return bookmark.targets.adds.size() == 1 && bookmark.targets.adds.front() &&
           std::memcmp(bookmark.targets.adds.front()->data(), target.data(), ID_LEN) == 0;
}

int bmk_set(const std::vector<std::string>& args, std::size_t start) {
    std::string name;
    std::string rev;
    bool end_flags = false;
    for (std::size_t i = start; i < args.size(); ++i) {
        const std::string& arg = args[i];
        if (!end_flags && arg == "--") {
            end_flags = true;
        } else if (!end_flags && (arg == "-r" || arg == "-rev")) {
            if (i + 1 >= args.size()) {
                error_prefix();
                std::cout << arg << " requires a revision\n";
                return 1;
            }
            rev = args[++i];
        } else if (!end_flags && bmk_is_flag(arg)) {
            error_prefix();
            std::cout << "unknown flag: " << arg << "\n";
            return 1;
        } else if (name.empty()) {
            name = arg;
        } else if (rev.empty()) {
            rev = arg;
        } else {
            error_prefix();
            std::cout << "bmk set accepts a name and one revision\n";
            return 1;
        }
    }
    if (name.empty()) {
        error_prefix();
        std::cout << "bmk set requires a name\n";
        return 1;
    }
    if (!valid_bookmark_name(name)) {
        error_prefix();
        std::cout << "invalid bookmark name: " << name << "\n";
        return 1;
    }

    const auto root = discover_repo(".");
    if (!root) {
        error_prefix();
        std::cout << "not a veins repository\n";
        return 1;
    }
    const int snap = snapshot_run(*root);
    if (snap != 0)
        return snap;

    Store store = Store::open_all(*root);
    auto tx = Txn::begin(*root, store);
    if (!tx) {
        error_prefix();
        std::cout << "cannot load repository state\n";
        return 1;
    }
    auto target = resolve_revision(store, tx->view(), rev);
    if (!target) {
        error_prefix();
        if (rev.empty())
            std::cout << "no working-copy commit\n";
        else
            std::cout << "unknown revision: " << rev << "\n";
        return 1;
    }

    bool changed = true;
    if (const auto existing = find_bookmark(tx->view(), name)) {
        auto& bookmark = tx->view().bookmarks[*existing];
        if (bookmark_points_at(bookmark, *target)) {
            changed = false;
        } else {
            bookmark.targets.adds = {*target};
            bookmark.targets.removes.clear();
        }
    } else {
        Bookmark bookmark;
        bookmark.name = name;
        bookmark.targets.adds = {*target};
        tx->view().bookmarks.push_back(std::move(bookmark));
    }

    if (!changed) {
        (void)set_current_bookmark(*root, name);
        info_prefix();
        std::cout << "bookmark " << name << " is already at " << short_commit(*target) << "\n";
        return 0;
    }

    rebuild_heads(tx->view());
    const auto status = tx->finish("bookmark set " + name);
    if (!status)
        return 1;
    (void)set_current_bookmark(*root, name);
    info_prefix();
    std::cout << "bookmark " << name << " set to " << short_commit(*target) << "\n";
    return 0;
}

int bmk_rename(const std::vector<std::string>& args, std::size_t start) {
    std::vector<std::string> names;
    bool end_flags = false;
    for (std::size_t i = start; i < args.size(); ++i) {
        const std::string& arg = args[i];
        if (!end_flags && arg == "--") {
            end_flags = true;
        } else if (!end_flags && bmk_is_flag(arg)) {
            error_prefix();
            std::cout << "unknown flag: " << arg << "\n";
            return 1;
        } else {
            names.push_back(arg);
        }
    }
    if (names.empty() || names.size() > 2) {
        error_prefix();
        std::cout << "bmk rename requires [<old>] <new>\n";
        return 1;
    }

    const auto root = discover_repo(".");
    if (!root) {
        error_prefix();
        std::cout << "not a veins repository\n";
        return 1;
    }

    std::string name;
    std::string new_name;
    if (names.size() == 1) {
        const auto current = current_bookmark_name(*root);
        if (!current) {
            error_prefix();
            std::cout << "no current bookmark\n";
            return 1;
        }
        name = *current;
        new_name = names.front();
    } else {
        name = names[0];
        new_name = names[1];
    }
    if (!valid_bookmark_name(new_name)) {
        error_prefix();
        std::cout << "invalid bookmark name: " << new_name << "\n";
        return 1;
    }

    Store store = Store::open_all(*root);
    auto tx = Txn::begin(*root, store);
    if (!tx) {
        error_prefix();
        std::cout << "cannot load repository state\n";
        return 1;
    }
    const auto existing = find_bookmark(tx->view(), name);
    if (!existing) {
        error_prefix();
        std::cout << "no such bookmark: " << name << "\n";
        return 1;
    }
    if (name == new_name) {
        info_prefix();
        std::cout << "bookmark " << name << " is already named that\n";
        return 0;
    }
    if (find_bookmark(tx->view(), new_name)) {
        error_prefix();
        std::cout << "bookmark already exists: " << new_name << "\n";
        return 1;
    }

    tx->view().bookmarks[*existing].name = new_name;
    rebuild_heads(tx->view());
    const auto status = tx->finish("bookmark rename " + name + " -> " + new_name);
    if (!status)
        return 1;
    if (auto current = current_bookmark_name(*root); current && *current == name)
        (void)set_current_bookmark(*root, new_name);
    info_prefix();
    std::cout << "renamed bookmark " << name << " to " << new_name << "\n";
    return 0;
}

int bmk_delete(const std::vector<std::string>& args, std::size_t start) {
    std::string name;
    bool end_flags = false;
    for (std::size_t i = start; i < args.size(); ++i) {
        const std::string& arg = args[i];
        if (!end_flags && arg == "--") {
            end_flags = true;
        } else if (!end_flags && bmk_is_flag(arg)) {
            error_prefix();
            std::cout << "unknown flag: " << arg << "\n";
            return 1;
        } else if (!name.empty()) {
            error_prefix();
            std::cout << "bmk rm accepts exactly one name\n";
            return 1;
        } else {
            name = arg;
        }
    }
    if (name.empty()) {
        error_prefix();
        std::cout << "bmk rm requires a name\n";
        return 1;
    }

    const auto root = discover_repo(".");
    if (!root) {
        error_prefix();
        std::cout << "not a veins repository\n";
        return 1;
    }
    Store store = Store::open_all(*root);
    auto tx = Txn::begin(*root, store);
    if (!tx) {
        error_prefix();
        std::cout << "cannot load repository state\n";
        return 1;
    }
    const auto existing = find_bookmark(tx->view(), name);
    if (!existing) {
        error_prefix();
        std::cout << "no such bookmark: " << name << "\n";
        return 1;
    }
    auto& bookmarks = tx->view().bookmarks;
    bookmarks.erase(bookmarks.begin() + static_cast<std::ptrdiff_t>(*existing));
    rebuild_heads(tx->view());
    const auto status = tx->finish("bookmark delete " + name);
    if (!status)
        return 1;
    if (auto current = current_bookmark_name(*root); current && *current == name)
        (void)clear_current_bookmark(*root);
    info_prefix();
    std::cout << "deleted bookmark " << name << "\n";
    return 0;
}

int bmk_list(const std::vector<std::string>& args, std::size_t start) {
    bool col_titles = true;
    bool end_flags = false;
    for (std::size_t i = start; i < args.size(); ++i) {
        const std::string& arg = args[i];
        if (!end_flags && arg == "--") {
            end_flags = true;
        } else if (!end_flags && arg == "-no-col-titles") {
            col_titles = false;
        } else if (!end_flags && bmk_is_flag(arg)) {
            error_prefix();
            std::cout << "unknown flag: " << arg << "\n";
            return 1;
        } else {
            error_prefix();
            std::cout << "bmk ls takes no operands\n";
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
    auto view = current_view(*root, store);
    if (!view) {
        error_prefix();
        std::cout << "no operation state\n";
        return 1;
    }
    const auto wc = working_copy_id(*view);
    const auto active = current_bookmark_name(*root);

    constexpr std::size_t w_commit = 12;
    constexpr std::size_t w_change = 8;
    std::size_t w_name = 8;
    for (const auto& bookmark : view->bookmarks) {
        const bool on_current = active && bookmark.name == *active;
        w_name = std::max(w_name, bookmark.name.size() + (on_current ? 1 : 0));
    }

    if (col_titles) {
        bmk_print_cell("Bookmark", w_name);
        std::cout << "  ";
        bmk_print_cell("Commit", w_commit);
        std::cout << "  ";
        bmk_print_cell("Change", w_change);
        std::cout << "  Target\n";
    }

    for (const auto& bookmark : view->bookmarks) {
        const bool on_current = active && bookmark.name == *active;
        std::cout << bookmark.name;
        if (on_current)
            print_colored("*", Color::Red, false, false);
        for (std::size_t i = bookmark.name.size() + (on_current ? 1 : 0); i < w_name; ++i)
            std::cout << ' ';
        std::cout << "  ";
        bool have_target = false;
        bool current = false;
        const bool conflicted = bookmark.targets.adds.size() > 1;
        std::string commit_text;
        std::string change_text;
        std::optional<Id> target;
        if (!bookmark.targets.adds.empty() && bookmark.targets.adds.front()) {
            target = bookmark.targets.adds.front();
            have_target = true;
            if (wc && std::memcmp(wc->data(), target->data(), ID_LEN) == 0)
                current = true;
            commit_text = short_commit(*target);
            if (auto loaded = load_commit(store, *target))
                change_text = base32_encode(loaded->commit.change_id).substr(0, 8);
        }
        if (!have_target) {
            bmk_print_cell("<missing>", w_commit);
            std::cout << "  ";
            bmk_print_cell("", w_change);
            std::cout << "  (missing)\n";
            continue;
        }
        bmk_print_cell(commit_text, w_commit);
        std::cout << "  ";
        bmk_print_cell(change_text, w_change);
        std::cout << "  ";
        if (current)
            print_colored("@", Color::Red, false, false);
        if (conflicted) {
            if (current)
                std::cout << ' ';
            print_colored("(conflicted)", Color::BrightRed, false, false);
        }
        std::cout << "\n";
    }

    if (view->bookmarks.empty()) {
        info_prefix();
        std::cout << "no bookmarks\n";
    }
    return 0;
}

void bmk_usage() {
    std::cout << "usage: vn bmk <set|mv|rename|ls|rm> ...\n";
    std::cout << "\n";
    std::cout << "manage named, movable pointers to commits (branches)\n";
    std::cout << "\n";
    std::cout << "subcommands:\n";
    std::cout << "  set <name> [-rev <rev>]   create or move a bookmark (default: @)\n";
    std::cout << "  mv <name> [-rev <rev>]    alias of set\n";
    std::cout << "  rename [<old>] <new>      rename a bookmark (default: current)\n";
    std::cout << "  ls [-no-col-titles]       list bookmarks (* marks the current one)\n";
    std::cout << "  rm <name>                 delete a bookmark\n";
}

} // namespace

int bmk_run(const std::vector<std::string>& args) {
    if (args.size() <= 2) {
        bmk_usage();
        return 1;
    }
    const std::string& sub = args[2];
    if (sub == "set" || sub == "mv")
        return bmk_set(args, 3);
    if (sub == "rename")
        return bmk_rename(args, 3);
    if (sub == "ls")
        return bmk_list(args, 3);
    if (sub == "rm")
        return bmk_delete(args, 3);
    if (sub == "help" || sub == "-h") {
        bmk_usage();
        return 0;
    }
    error_prefix();
    std::cout << "unknown bmk subcommand: " << sub << "\n";
    bmk_usage();
    return 1;
}

} // namespace vn
