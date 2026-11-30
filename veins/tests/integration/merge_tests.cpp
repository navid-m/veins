#include "test_support.h"

#include "integration/support.h"

namespace vn::integration {
namespace {

void create_diverged(VnFixture& f, bool same_file) {
    f.init();
    f.write("f.txt", "base\n");
    f.vn({"bmk", "set", "master"});
    f.commit("base");
    f.vn({"bmk", "set", "left"});
    f.vn({"new", "left"});
    f.write("f.txt", same_file ? "left\n" : "base\n");
    f.write("left.txt", "left\n");
    f.commit("left");
    f.vn({"bmk", "set", "right"});
    f.vn({"new", "master"});
    f.write("f.txt", same_file ? "right\n" : "base\n");
    f.write("right.txt", "right\n");
    f.commit("right");
}

void merge_clean(test::Context& t) {
    VnFixture f;
    create_diverged(f, false);
    f.vn({"merge", "left"});
    t.expect(f.metadata("@").at("parents").find(' ') != std::string::npos);
    t.expect(f.exists("left.txt"));
    t.expect(f.exists("right.txt"));
    f.commit("merge");
    t.expect_contains(f.vn({"log"}).out, "merge");
    t.expect_contains(f.vn({"xs"}).out, "no conflicts");
    t.expect_contains(f.vn({"fsck"}).out, "fsck: clean");
}

void merge_conflict_resolve_theirs(test::Context& t) {
    VnFixture f;
    create_diverged(f, true);
    f.vn({"merge", "left"});
    const std::string status = f.vn({"stat"}).out;
    t.expect_contains(status, "C f.txt");
    t.expect_contains(status, "1 conflict(s)");
    t.expect_contains(status, "1 conflicted commit(s) in ancestry");
    t.expect(f.exists("f.txt.base"));
    t.expect(f.exists("f.txt.ours"));
    t.expect(f.exists("f.txt.theirs"));
    t.expect_contains(f.vn({"xs", "-porcelain"}).out, "f.txt\ttext\t");
    t.expect_contains(f.vn({"show", "@"}).out, "f.txt");
    f.vn({"resolve", "-take", "theirs", "f.txt"});
    t.expect_contains(f.vn({"stat"}).out, "M f.txt");
    t.expect_eq(f.read("f.txt"), "left\n");
    t.expect_contains(f.vn({"xs"}).out, "no conflicts");
    f.commit("resolved");
    t.expect_contains(f.vn({"stat"}).out, "working copy clean");
}

void merge_conflict_resolve_ours(test::Context& t) {
    VnFixture f;
    create_diverged(f, true);
    f.vn({"merge", "left"});
    f.vn({"resolve", "-take", "ours", "f.txt"});
    t.expect_eq(f.read("f.txt"), "right\n");
    t.expect_contains(f.vn({"xs"}).out, "no conflicts");
}

void merge_conflict_resolve_current(test::Context& t) {
    VnFixture f;
    create_diverged(f, true);
    f.vn({"merge", "left"});
    f.write("f.txt", "manual resolution\n");
    f.vn({"resolve", "f.txt"});
    t.expect_eq(f.read("f.txt"), "manual resolution\n");
    t.expect_contains(f.vn({"xs"}).out, "no conflicts");
}

void merge_multiple(test::Context& t) {
    VnFixture f;
    create_diverged(f, false);
    f.vn({"merge", "left", "right"});
    std::istringstream parents(f.metadata("@").at("parents"));
    std::size_t count = 0;
    std::string parent;
    while (parents >> parent)
        ++count;
    t.expect_eq(count, 3u);
}

} // namespace

test::Suite merge_suite() {
    return {"merge",
            {
                {"clean", merge_clean},
                {"conflict_resolve_theirs", merge_conflict_resolve_theirs},
                {"conflict_resolve_ours", merge_conflict_resolve_ours},
                {"conflict_resolve_current", merge_conflict_resolve_current},
                {"multiple", merge_multiple},
            }};
}
} // namespace vn::integration
