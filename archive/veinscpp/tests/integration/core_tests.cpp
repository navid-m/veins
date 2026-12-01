#include "test_support.h"

#include "integration/support.h"

#include "store/store.h"
#include "version/version.h"

namespace vn::integration {
namespace {

void core_init_version_help(test::Context& t) {
    VnFixture f;
    f.init();
    t.expect(fs::exists(f.repo / ".veins" / "format"));
    t.expect(fs::is_directory(f.repo / ".veins" / "op-heads"));
    const std::string version = f.vn({"version"}).out;
    t.expect_contains(version, "veins v" + std::string(vn_version()));
    t.expect_contains(version, "(store v" + std::to_string(STORE_VERSION) + ")");
    t.expect_eq(f.vn({"-v"}).out, version);
    t.expect_eq(f.vn({"-version"}).out, version);
    const std::string commit = vn_commit();
    if (!commit.empty())
        t.expect_contains(version, commit);
    const std::string help_text = f.vn({"help"}).out;
    t.expect_contains(help_text, "commands:");
    t.expect_contains(help_text, "attr");
    t.expect_contains(f.vn({"help", "log"}).out, "vn log");
    t.expect_contains(f.vn({"help", "log"}).out, "-a, -all");
    t.expect_contains(f.vn({"help", "log"}).out, "-p");
    t.expect_contains(f.vn({"help", "go"}).out, "aliases: commit");
    t.expect_contains(f.vn({"help", "attr"}).out, "vn attr rm");
}

void core_outside_repository(test::Context& t) {
    VnFixture f;
    const fs::path outside = f.root / "outside";
    fs::create_directories(outside);
    for (const std::vector<std::string>& command :
         std::vector<std::vector<std::string>>{{"stat"}, {"log"}, {"hash"}, {"ls"}}) {
        f.failed(command, "not a veins repository", outside);
    }
    t.expect_contains(f.vn({"version"}, outside).out, "veins");
}

void core_status_list_diff_describe(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("a.txt", "alpha\n");
    f.write("dir/b.txt", "beta\n");
    const std::string status = f.vn({"stat"}).out;
    t.expect_contains(status, "A a.txt");
    t.expect_contains(status, "A dir/b.txt");
    std::vector<std::string> plain = split_lines(f.vn({"ls", "-plain"}).out);
    plain.erase(std::remove(plain.begin(), plain.end(), ""), plain.end());
    std::sort(plain.begin(), plain.end());
    t.expect_eq(plain.size(), 2u);
    if (plain.size() == 2) {
        t.expect_eq(plain[0], "a.txt");
        t.expect_eq(plain[1], "dir/b.txt");
    }
    const std::string listed = f.vn({"ls"}).out;
    t.expect_contains(listed, "a.txt");
    t.expect_contains(listed, "b.txt");
    const std::string diff = f.vn({"diff"}).out;
    t.expect_contains(diff, "+alpha");
    t.expect_contains(diff, "+beta");
    f.vn({"desc", "-m", "draft message"});
    t.expect_contains(f.vn({"show", "@"}).out, "draft message");
    t.expect_contains(f.vn({"stat"}).out, "A a.txt");
}

void core_status_paths_relative_to_cwd(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("a.txt", "alpha\n");
    f.write("dir/b.txt", "beta\n");
    f.write("dir/sub/c.txt", "gamma\n");

    const std::string root_status = f.vn({"stat"}).out;
    t.expect_contains(root_status, "A a.txt");
    t.expect_contains(root_status, "A dir/b.txt");

    const std::string table_status = f.vn({"stat", "-t"}).out;
    t.expect_contains(table_status, "STATUS");
    t.expect_contains(table_status, "KIND");
    t.expect_contains(table_status, "PATH");
    t.expect_contains(table_status, "file");
    t.expect_contains(table_status, "a.txt");
    f.failed({"stat", "-bad"}, "unknown flag");

    const std::string dir_status = f.vn({"stat"}, f.repo / "dir").out;
    t.expect_contains(dir_status, "A ../a.txt");
    t.expect_contains(dir_status, "A b.txt");
    t.expect_contains(dir_status, "A sub/c.txt");
    t.expect_not_contains(dir_status, "A dir/b.txt");

    const std::string sub_status = f.vn({"stat"}, f.repo / "dir" / "sub").out;
    t.expect_contains(sub_status, "A ../../a.txt");
    t.expect_contains(sub_status, "A ../b.txt");
    t.expect_contains(sub_status, "A c.txt");
}

void core_commit_log_show_hash(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("a.txt", "one\n");
    f.commit("first commit");
    t.expect_contains(f.vn({"stat"}).out, "working copy clean");
    const std::vector<LogRow> rows = f.log_rows();
    t.expect(rows.size() >= 2);
    if (!rows.empty())
        t.expect(rows.front().working_copy);
    const std::string first = f.commit_for_message("first commit");
    const auto info = f.metadata(first);
    t.expect_eq(info.at("commit").size(), 64u);
    t.expect_eq(f.short_hash(first), info.at("commit").substr(0, 12));
    t.expect_eq(f.hash(first), info.at("commit"));
    const std::string shown = f.vn({"show", first}).out;
    t.expect_contains(shown, "first commit");
    t.expect_contains(shown, "+one");
    t.expect_contains(f.vn({"show", "-no-col-titles", first}).out, "--- /dev/null");

    f.write("a.txt", "two\n");
    t.expect_contains(f.vn({"stat"}).out, "M a.txt");
    t.expect_contains(f.vn({"diff"}).out, "+two");
    f.commit("second commit");
    t.expect_contains(f.vn({"show", f.commit_for_message("second commit")}).out, "second commit");
    t.expect_contains(f.vn({"stat"}).out, "working copy clean");
}

void core_log_limits_revisions(test::Context& t) {
    VnFixture f;
    f.init();
    linear_history(f, 4);
    const std::vector<LogRow> full = f.log_rows();
    t.expect_eq(full.size(), 5u);
    t.expect_eq(split_lines(f.vn({"log", "-l2", "-no-col-titles"}).out).size(), 2u);
    const auto oldest = split_lines(f.vn({"log", "-f2", "-no-col-titles"}).out);
    t.expect_eq(oldest.size(), 2u);
    if (oldest.size() == 2) {
        t.expect_contains(oldest[0], "commit 0");
        t.expect_contains(oldest[1], "commit 1");
    }
    t.expect_eq(split_lines(f.vn({"log", "-l", "1", "-no-col-titles"}).out).size(), 1u);
    t.expect_eq(split_lines(f.vn({"log", "l2", "-no-col-titles"}).out).size(), 2u);
    t.expect_eq(
        split_lines(f.vn({"log", "-p", "-l2", "-no-col-titles"}).out).size(), 2u);
    const std::string one = f.commit_for_message("commit 1");
    const std::string selected = f.vn({"log", "-rev", one, "-no-col-titles"}).out;
    t.expect_contains(selected, "commit 1");
    t.expect_contains(selected, "commit 0");
    t.expect_not_contains(selected, "commit 2");
    for (const char* bad : {"-l0", "-lfoo", "-bad"})
        f.failed({"log", bad});
}

void core_status_reports_branch(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("a.txt", "one\n");
    f.commit("first");
    f.vn({"bmk", "set", "main"});
    t.expect_contains(f.vn({"stat"}).out, "info: branch main");
    f.vn({"co", f.hash("main")});
    t.expect_contains(f.vn({"stat"}).out, "info: branch (detached)");
}

void core_status_porcelain_reports_renames(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("a.txt", "hello\n");
    f.write("keep.txt", "keep\n");
    f.vn({"bmk", "set", "main"});
    f.commit("first");
    f.vn({"mv", "a.txt", "b.txt"});
    f.write("keep.txt", "changed\n");
    f.write("new.txt", "new\n");
    const std::string listing = f.vn({"stat", "-p"}).out;
    t.expect_contains(listing, "R a.txt -> b.txt");
    t.expect_contains(listing, "A new.txt");
    t.expect_contains(listing, "M keep.txt");
    t.expect_not_contains(listing, "info:");
    t.expect_contains(f.vn({"stat", "-porcelain"}).out, "R a.txt -> b.txt");
    t.expect_contains(f.vn({"stat", "--porcelain"}).out, "R a.txt -> b.txt");
    f.failed({"stat", "-t", "-p"}, "cannot combine");
    f.commit("rename");
    t.expect_eq(f.vn({"stat", "-p"}).out, "");
}

void core_checkout_materializes_and_new(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("a.txt", "one\n");
    f.vn({"bmk", "set", "main"});
    f.commit("first");
    const std::string first = f.hash("main");
    f.write("a.txt", "two\n");
    f.write("later.txt", "later\n");
    f.commit("second");
    const std::string second = f.hash("main");
    f.vn({"bmk", "set", "main", "-rev", first});
    f.vn({"bmk", "set", "feature", "-rev", second});

    f.vn({"co", "main"});
    t.expect_eq(f.read("a.txt"), "one\n");
    t.expect(!f.exists("later.txt"));
    t.expect_contains(f.vn({"stat"}).out, "working copy clean");
    t.expect_contains(f.vn({"bmk", "ls"}).out, "main");

    f.vn({"co", "feature"});
    t.expect_eq(f.read("a.txt"), "two\n");
    t.expect(f.exists("later.txt"));

    f.vn({"co", second});
    t.expect_eq(f.read("a.txt"), "two\n");
    f.vn({"new"});
    t.expect_contains(f.vn({"stat"}).out, "working copy clean");
    t.expect(!f.log_rows().empty());
    if (!f.log_rows().empty())
        t.expect(f.log_rows().front().working_copy);
}

} // namespace

test::Suite core_suite() {
    return {"core",
            {
                {"init_version_help", core_init_version_help},
                {"outside_repository", core_outside_repository},
                {"status_list_diff_describe", core_status_list_diff_describe},
                {"status_paths_relative_to_cwd", core_status_paths_relative_to_cwd},
                {"commit_log_show_hash", core_commit_log_show_hash},
                {"log_limits_revisions", core_log_limits_revisions},
                {"status_reports_branch", core_status_reports_branch},
                {"status_porcelain_reports_renames", core_status_porcelain_reports_renames},
                {"checkout_materializes_and_new", core_checkout_materializes_and_new},
            }};
}
} // namespace vn::integration
