#include "protocol/promisor.h"

#include "protocol/protocol.h"
#include "store/store.h"

#include <algorithm>
#include <cstddef>
#include <optional>
#include <string>
#include <vector>

namespace vn {

namespace {

std::string remote_field(std::string_view remote, std::string_view field) {
    std::string out = "remote.";
    out += remote;
    out.push_back('.');
    out += field;
    return out;
}

bool fetch_missing_chunks(const fs::path& root, const std::vector<Id>& ids) {
    if (ids.empty())
        return true;
    static thread_local bool active = false;
    if (active)
        return false;
    active = true;
    struct Guard {
        bool& flag;
        ~Guard() {
            flag = false;
        }
    } guard{active};

    auto promisor = repo_config_value(root, "promisor");
    if (!promisor || promisor->empty())
        return false;
    auto url = repo_config_value(root, remote_field(*promisor, "url"));
    if (!url || url->empty())
        return false;
    auto key = repo_config_value(root, remote_field(*promisor, "key"));
    auto pin = repo_config_value(root, remote_field(*promisor, "tls-pin"));
    const std::string repo_name = proto::url_repo_name(*url);
    auto client = proto::Client::connect(*url, key ? *key : std::string(), repo_name,
                                         pin ? *pin : std::string());
    if (!client)
        return false;
    constexpr std::size_t max_chunks = 4096;
    for (std::size_t start = 0; start < ids.size(); start += max_chunks) {
        const std::size_t end = std::min(ids.size(), start + max_chunks);
        const std::vector<Id> batch(ids.begin() + static_cast<std::ptrdiff_t>(start),
                                    ids.begin() + static_cast<std::ptrdiff_t>(end));
        if (!client->get_chunks(root, batch))
            return false;
    }
    return true;
}

} // namespace

void install_promisor_fetcher() {
    set_promisor_fetcher(
        [](const fs::path& root, const Id& id) { return fetch_missing_chunks(root, {id}); });
    set_promisor_batch_fetcher(
        [](const fs::path& root, const std::vector<Id>& ids) {
            return fetch_missing_chunks(root, ids);
        });
}

} // namespace vn
