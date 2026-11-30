#pragma once

#include <string>
#include <string_view>
#include <vector>

namespace vn {

int remote_run(const std::vector<std::string>& args);
int clone_run(const std::vector<std::string>& args);
int fetch_run(const std::vector<std::string>& args);
int pull_run(const std::vector<std::string>& args);
int gg_run(const std::vector<std::string>& args);
int push_run(const std::vector<std::string>& args);
int serve_run(const std::vector<std::string>& args);
int key_run(const std::vector<std::string>& args);
int auth_run(const std::vector<std::string>& args);
int access_run(const std::vector<std::string>& args);
int whoami_run(const std::vector<std::string>& args);

// Print help for a network command. Returns false when `command` is not one of
// them.
bool net_help(std::string_view command);

} // namespace vn
