#pragma once

#include <string>
#include <vector>

namespace vn {

// Local-only commands. Each receives the full argv-style vector and indexes
// its own arguments (args[0] is the program, args[1] the command).
int bmk_run(const std::vector<std::string>& args);
int tag_run(const std::vector<std::string>& args);
int cfg_run(const std::vector<std::string>& args);
int rm_run(const std::vector<std::string>& args);
int mv_run(const std::vector<std::string>& args);
int ex_run(const std::vector<std::string>& args);
int clean_run(const std::vector<std::string>& args);
int attr_run(const std::vector<std::string>& args);
int op_run(const std::vector<std::string>& args);
int undo_run(const std::vector<std::string>& args);

} // namespace vn
