#include "test_support.h"

#include "integration/support.h"

namespace vn::integration {
namespace {

void rebase_changes_parent(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("base.txt", "base\n");
    f.vn({"bmk", "set", "master"});
    f.commit("base");
    f.vn({"bmk", "set", "left"});
    f.vn({"new", "left"});
    f.write("left.txt", "left\n");
    f.commit("left");
    const std::string left_change = f.metadata("left").at("change");
    f.vn({"bmk", "set", "right"});
    f.vn({"new", "master"});
    f.write("right.txt", "right\n");
    f.commit("right");
    const std::string right = f.hash("right");
    f.vn({"rebase", "-s", "left", "-d", "right"});
    t.expect_eq(f.parents("left").count(right.substr(0, 12)), 1u);
    t.expect_eq(f.metadata("left").at("change"), left_change);
    t.expect_contains(f.vn({"show", "left"}).out, "left");
}

void rebase_rewrites_descendants(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("base.txt", "base\n");
    f.vn({"bmk", "set", "master"});
    f.commit("base");
    f.vn({"bmk", "set", "side"});
    f.vn({"new", "side"});
    f.write("one.txt", "one\n");
    f.commit("one");
    const std::string first = f.commit_for_message("one");
    const std::string first_change = f.metadata(first).at("change");
    f.write("two.txt", "two\n");
    f.commit("two");
    const std::string second = f.commit_for_message("two");
    const std::string second_change = f.metadata(second).at("change");
    f.vn({"bmk", "set", "target"});
    f.vn({"new", "master"});
    f.write("target.txt", "target\n");
    f.commit("target");
    const std::string target = f.commit_for_message("target");
    f.vn({"rebase", "-s", first, "-d", target});
    const std::string new_first = f.commit_for_message("one");
    const std::string new_second = f.commit_for_message("two");
    t.expect_eq(f.metadata(new_first).at("change"), first_change);
    t.expect_eq(f.metadata(new_second).at("change"), second_change);
    t.expect_eq(f.parents(new_first).count(target), 1u);
    t.expect_eq(f.parents(new_second).count(new_first), 1u);
}

void rebase_conflict(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("f.txt", "base\n");
    f.vn({"bmk", "set", "master"});
    f.commit("base");
    f.vn({"bmk", "set", "left"});
    f.vn({"new", "left"});
    f.write("f.txt", "left\n");
    f.commit("left");
    f.vn({"bmk", "set", "right"});
    f.vn({"new", "master"});
    f.write("f.txt", "right\n");
    f.commit("right");
    f.vn({"rebase", "-s", "left", "-d", "right"});
    bool conflicted = false;
    for (const LogRow& row : f.log_rows()) {
        if (row.message.find("left") != std::string::npos &&
            row.raw.find("(conflicted)") != std::string::npos)
            conflicted = true;
    }
    t.expect(conflicted);
    f.vn({"co", "left"});
    t.expect_contains(f.vn({"xs"}).out, "f.txt");
    t.expect(f.exists("f.txt.base"));
    f.vn({"resolve", "-take", "theirs", "f.txt"});
    t.expect_contains(f.vn({"xs"}).out, "no conflicts");
}

} // namespace

test::Suite rebase_suite() {
    return {"rebase",
            {
                {"changes_parent", rebase_changes_parent},
                {"rewrites_descendants", rebase_rewrites_descendants},
                {"conflict", rebase_conflict},
            }};
}
} // namespace vn::integration
