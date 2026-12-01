#include "test_support.h"

#include "integration/support.h"

namespace vn::integration {
namespace {

void refs_bookmarks(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("f.txt", "one\n");
    f.commit("one");
    const std::string one = f.commit_for_message("one");
    f.write("f.txt", "two\n");
    f.commit("two");
    const std::string two = f.commit_for_message("two");
    f.vn({"bmk", "set", "main", "-rev", one});
    f.vn({"bmk", "set", "feature", "-rev", two});
    std::string listing = f.vn({"bmk", "ls"}).out;
    t.expect_contains(listing, "main");
    t.expect_contains(listing, "feature");
    t.expect_contains(listing, "feature*");
    t.expect_contains(f.vn({"bmk", "ls", "-no-col-titles"}).out, "feature*");
    f.vn({"bmk", "mv", "main", "-rev", two});
    t.expect_contains(f.vn({"bmk", "ls"}).out, two.substr(0, 12));
    f.vn({"bmk", "rm", "feature"});
    t.expect_not_contains(f.vn({"bmk", "ls"}).out, "feature");
    f.failed({"bmk", "rm", "missing"}, "no such bookmark");
}

void refs_bookmark_rename(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("f.txt", "one\n");
    f.commit("one");
    const std::string one = f.hash("@");
    f.vn({"bmk", "set", "main", "-rev", one});
    f.vn({"bmk", "set", "feature", "-rev", one});
    f.vn({"bmk", "set", "main", "-rev", one});
    t.expect_contains(f.vn({"cfg"}).out, "bookmark.current = main");

    f.vn({"bmk", "rename", "trunk"});
    std::string listing = f.vn({"bmk", "ls"}).out;
    t.expect_contains(listing, "trunk");
    t.expect_not_contains(listing, "main");
    t.expect_contains(listing, "feature");
    t.expect_contains(f.vn({"cfg"}).out, "bookmark.current = trunk");
    t.expect_eq(f.hash("trunk"), one);

    f.vn({"bmk", "rename", "feature", "side"});
    listing = f.vn({"bmk", "ls"}).out;
    t.expect_contains(listing, "side");
    t.expect_not_contains(listing, "feature");
    t.expect_contains(f.vn({"cfg"}).out, "bookmark.current = trunk");
    t.expect_eq(f.hash("side"), one);

    f.failed({"bmk", "rename"}, "requires");
    f.failed({"bmk", "rename", "missing", "x"}, "no such bookmark");
    f.failed({"bmk", "rename", "side", "trunk"}, "already exists");
    f.failed({"bmk", "rename", "bad name"}, "invalid bookmark name");

    f.write("f.txt", "two\n");
    f.commit("two");
    t.expect_ne(f.hash("trunk"), one);
    t.expect_eq(f.hash("trunk").substr(0, 12), f.commit_for_message("two"));

    f.vn({"bmk", "rm", "trunk"});
    f.failed({"bmk", "rename", "nameless"}, "no current bookmark");
}

void refs_current_bookmark(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("f.txt", "one\n");
    f.vn({"bmk", "set", "main"});
    f.commit("one");
    const std::string one = f.hash("main");
    t.expect_contains(f.vn({"bmk", "ls"}).out, one.substr(0, 12));
    f.write("f.txt", "two\n");
    f.commit("two");
    const std::string two = f.hash("main");
    t.expect_ne(one, two);
    t.expect_contains(f.vn({"bmk", "ls"}).out, two.substr(0, 12));
    t.expect_contains(f.vn({"cfg"}).out, "bookmark.current = main");
}

void refs_tags(test::Context& t) {
    VnFixture f;
    f.init();
    f.write("f.txt", "one\n");
    f.commit("one");
    f.vn({"tag", "set", "v0.0.9"});
    f.vn({"tag", "set", "v0.0.10"});
    const std::string listing = f.vn({"tag", "ls"}).out;
    t.expect_contains(listing, "v0.0.9");
    t.expect_contains(listing, "v0.0.10");
    t.expect_eq(trim_copy(f.vn({"tag", "latest"}).out), "v0.0.10");
    f.vn({"tag", "rm", "v0.0.9"});
    t.expect_not_contains(f.vn({"tag", "ls"}).out, "v0.0.9");
    f.failed({"tag", "rm", "missing"}, "no such tag");
}

void refs_remote_configuration(test::Context& t) {
    VnFixture f;
    f.init();
    f.vn({"remote", "add", "origin", "file:///tmp/example"});
    t.expect_contains(f.vn({"remote", "list"}).out, "origin");
    f.failed({"remote", "add", "origin", "file:///other"}, "already exists");
    f.vn({"remote", "set-url", "origin", "file:///tmp/other"});
    t.expect_contains(f.vn({"remote", "list"}).out, "file:///tmp/other");
    f.vn({"remote", "remove", "origin"});
    t.expect_not_contains(f.vn({"remote", "list"}).out, "origin");
    f.failed({"remote", "remove", "origin"}, "unknown remote");
}

} // namespace

test::Suite refs_suite() {
    return {"refs",
            {
                {"bookmarks", refs_bookmarks},
                {"bookmark_rename", refs_bookmark_rename},
                {"current_bookmark", refs_current_bookmark},
                {"tags", refs_tags},
                {"remote_configuration", refs_remote_configuration},
            }};
}
} // namespace vn::integration
