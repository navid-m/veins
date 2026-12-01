#pragma once

#include "object/object.h"

#include <atomic>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <set>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

namespace vn {

constexpr std::uint32_t STORE_VERSION = 1;

/**
 * Called when a promised chunk is missing. Returns true when the object was
 * fetched and written to a pack.
 */
using PromisorFetcher = std::function<bool(const fs::path&, const Id&)>;
using PromisorBatchFetcher = std::function<bool(const fs::path&, const std::vector<Id>&)>;
void set_promisor_fetcher(PromisorFetcher fetcher);
void set_promisor_batch_fetcher(PromisorBatchFetcher fetcher);

fs::path veins_dir(const fs::path& root);
fs::path packs_dir(const fs::path& root);
fs::path tmp_dir(const fs::path& root);
fs::path op_heads_dir(const fs::path& root);
fs::path git_dir(const fs::path& root);
fs::path git_map_dir(const fs::path& root);
fs::path working_copy_dir(const fs::path& root);
fs::path resolutions_dir(const fs::path& root);
fs::path config_path(const fs::path& root);
fs::path format_path(const fs::path& root);
std::uint64_t storage_usage(const fs::path& dir);

std::optional<fs::path> discover_repo(const fs::path& start);
Result<fs::path> init_repo(const fs::path& path);

struct PackRecord {
    Id id{};
    std::uint8_t type = 0;
    std::uint8_t compression = 0;
    std::uint64_t raw_len = 0;
    std::uint64_t stored_len = 0;
    std::uint64_t data_off = 0;
    std::uint64_t record_off = 0;
};

struct Pack {
    std::vector<std::uint8_t> data;
    std::vector<PackRecord> records;
    std::array<std::uint8_t, 32> trailer{};

    std::optional<std::size_t> find_by_offset(std::uint64_t offset) const;
    Result<std::vector<std::uint8_t>> get(std::size_t record_index) const;
};

Result<Pack> decode_pack(std::vector<std::uint8_t> data);

struct Index {
    std::vector<Id> ids;
    std::vector<std::uint64_t> offsets;
    std::array<std::uint8_t, 32> pack_trailer{};

    std::optional<std::size_t> find(const Id& id) const;
};

Result<Index> decode_index(
    std::vector<std::uint8_t> data,
    const std::optional<std::array<std::uint8_t, 32>>& expected_pack_trailer = std::nullopt,
    bool verify_hash = true);

struct RecordMeta {
    Id id{};
    std::uint64_t offset = 0;
    std::uint8_t type = 0;
    std::uint64_t raw_len = 0;
};

struct PackOutput {
    std::vector<std::uint8_t> pack;
    std::vector<std::uint8_t> index;
    std::vector<RecordMeta> records;
    std::array<std::uint8_t, 32> trailer{};
    std::string name;
    std::size_t count = 0;
};

PackOutput encode_pack(const std::vector<RawObject>& objects, int level = 3);
std::vector<std::uint8_t> encode_index(const std::vector<RecordMeta>& records,
                                       const std::array<std::uint8_t, 32>& trailer);

int write_pack(const fs::path& root, const std::vector<RawObject>& objects, std::uint64_t limit,
               int level = 3, std::string* pack_name = nullptr);
int repack_repository(const fs::path& root, int level, bool verbose);

struct Loc {
    std::size_t pack_index = 0;
    std::size_t record_index = 0;
    std::uint8_t kind = 0;
    std::uint64_t record_offset = 0;
    std::uint64_t data_offset = 0;
    std::uint64_t raw_len = 0;
    std::uint64_t stored_len = 0;
    std::uint8_t compression = 0;
};

struct MasterEntry {
    Id id{};
    std::uint32_t pack = 0;
    std::uint64_t offset = 0;
};

struct ObjectIndexEntry {
    Id id{};
    Id pack{};
    std::uint64_t offset = 0;
};

struct StoreIdHash {
    std::size_t operator()(const Id& id) const noexcept {
        std::uint64_t hash = 1469598103934665603ull;
        for (std::uint8_t byte : id) {
            hash ^= byte;
            hash *= 1099511628211ull;
        }
        return static_cast<std::size_t>(hash);
    }
};

struct StoreIdEq {
    bool operator()(const Id& a, const Id& b) const noexcept {
        return std::memcmp(a.data(), b.data(), ID_LEN) == 0;
    }
};

struct MasterIndex {
    std::vector<MasterEntry> entries;
    // False when a pack index could not be loaded during preload; misses then
    // fall back to the per-pack scan.
    bool complete = false;
};

struct StoreHandle {
    fs::path path;
    std::uint64_t mtime_ns = 0;
    std::optional<Index> index;
    std::optional<Pack> pack;
#if !defined(_WIN32)
    std::atomic<void*> map{nullptr};
    std::atomic<std::size_t> map_len{0};
    mutable std::mutex map_mutex;
#endif

    StoreHandle() = default;
    StoreHandle(const StoreHandle&) = delete;
    StoreHandle& operator=(const StoreHandle&) = delete;
    StoreHandle(StoreHandle&& other) noexcept;
    StoreHandle& operator=(StoreHandle&& other) noexcept;
    ~StoreHandle();
};

class Store {
public:
    Store() = default;
    Store(Store&& other) noexcept
        : root_(std::move(other.root_)), pack_dir_(std::move(other.pack_dir_)),
          handles_(std::move(other.handles_)), pack_names_(std::move(other.pack_names_)),
          object_index_(std::move(other.object_index_)),
          pack_lookup_(std::move(other.pack_lookup_)),
          object_index_loaded_(other.object_index_loaded_),
          tree_conflict_cache_(std::move(other.tree_conflict_cache_)),
          master_(std::move(other.master_)),
          last_pack_hint_(other.last_pack_hint_.load(std::memory_order_relaxed)) {}
    Store& operator=(Store&& other) noexcept {
        root_ = std::move(other.root_);
        pack_dir_ = std::move(other.pack_dir_);
        handles_ = std::move(other.handles_);
        pack_names_ = std::move(other.pack_names_);
        object_index_ = std::move(other.object_index_);
        pack_lookup_ = std::move(other.pack_lookup_);
        object_index_loaded_ = other.object_index_loaded_;
        tree_conflict_cache_ = std::move(other.tree_conflict_cache_);
        master_ = std::move(other.master_);
        last_pack_hint_.store(other.last_pack_hint_.load(std::memory_order_relaxed));
        return *this;
    }
    Store(const Store&) = delete;
    Store& operator=(const Store&) = delete;

    static Store open_all(const fs::path& root);
    void refresh(const fs::path& root);
    void note_pack(const fs::path& root, const std::string& name);
    void load_object_index(const fs::path& root);

    std::optional<Loc> find(const Id& id);
    bool contains(const Id& id);
    Result<std::vector<std::uint8_t>> get(const Loc& loc);
    bool append_body(const Id& id, std::uint8_t expected, std::vector<std::uint8_t>& out);
    std::optional<std::vector<std::uint8_t>> read_body(const Id& id, std::uint8_t expected,
                                                       bool verify = true);
    bool prefetch_chunks(const std::vector<Id>& ids);
    std::optional<View> read_view(const Id& id);
    std::optional<Operation> read_operation(const Id& id);
    bool has_promisor(const fs::path& root) const;

    std::vector<StoreHandle>& handles() {
        return handles_;
    }
    const std::vector<StoreHandle>& handles() const {
        return handles_;
    }
    const fs::path& root() const {
        return root_;
    }
    void preload();
    std::map<Id, bool>& tree_conflict_cache() {
        return tree_conflict_cache_;
    }

private:
    bool ensure_index(StoreHandle& handle);
    bool ensure_pack(StoreHandle& handle);
    void ensure_path(std::size_t index);
    std::optional<MasterEntry> master_entry(const Id& id) const;
    fs::path root_;
    fs::path pack_dir_;
    std::vector<StoreHandle> handles_;
    std::vector<std::string> pack_names_;
    std::unordered_map<Id, ObjectIndexEntry, StoreIdHash, StoreIdEq> object_index_;
    std::map<Id, std::size_t> pack_lookup_;
    bool object_index_loaded_ = false;
    std::map<Id, bool> tree_conflict_cache_;
    std::optional<MasterIndex> master_;
    std::atomic<std::size_t> last_pack_hint_{0};
};

class Writer {
public:
    Writer() = default;

    Id add(std::uint8_t type, const std::vector<std::uint8_t>& body);
    Id add(std::uint8_t type, std::vector<std::uint8_t>&& body);
    Id add_known(std::uint8_t type, const Id& id, const std::vector<std::uint8_t>& body);
    Id add_known(std::uint8_t type, const Id& id, std::vector<std::uint8_t>&& body);
    void enable_chunk_cache() {
        cache_chunks_ = true;
    }
    void set_limit(std::uint64_t limit) {
        limit_ = limit;
    }
    bool quota_hit() const {
        return quota_hit_;
    }
    std::optional<std::vector<std::uint8_t>> find_cached(std::uint8_t type, const Id& id) const;

    int finish(const fs::path& root, std::string* pack_name = nullptr);
    std::vector<RawObject>& objects() {
        return objects_;
    }

private:
    std::vector<RawObject> objects_;
    std::vector<RawObject> cache_;
    std::set<Id> seen_;
    bool cache_chunks_ = false;
    std::uint64_t limit_ = 0;
    std::uint64_t raw_bytes_ = 0;
    bool quota_hit_ = false;
};

struct ChainedOperation {
    View view;
    std::string description;
};

class Txn {
public:
    static Result<Txn> begin(const fs::path& root, Store& store);
    ~Txn() = default;

    View& view() {
        return view_;
    }
    Writer& writer() {
        return writer_;
    }
    Store& store() {
        return *store_;
    }

    Id add_object(std::uint8_t type, const std::vector<std::uint8_t>& body) {
        return writer_.add(type, body);
    }
    Id add_object(std::uint8_t type, std::vector<std::uint8_t>&& body) {
        return writer_.add(type, std::move(body));
    }
    Id add_known(std::uint8_t type, const Id& id, const std::vector<std::uint8_t>& body) {
        return writer_.add_known(type, id, body);
    }
    Id add_known(std::uint8_t type, const Id& id, std::vector<std::uint8_t>&& body) {
        return writer_.add_known(type, id, std::move(body));
    }

    Status finish(std::string_view description);
    Status finish_chain(std::vector<ChainedOperation> operations);

private:
    Txn() = default;
    fs::path root_;
    Store* store_ = nullptr;
    View view_;
    std::vector<Id> parents_;
    std::int64_t start_ms_ = 0;
    Writer writer_;
};

std::vector<Id> read_heads(const fs::path& root);
bool write_head(const fs::path& root, const Id& id);
bool delete_head(const fs::path& root, const Id& id);
View empty_view();
std::optional<View> current_view(const fs::path& root, Store& store);

void sort_view(View& view);
void sort_ids(std::vector<Id>& ids);
void rebuild_heads(View& view);
void set_workspace(View& view, const Id& id);
void remove_head(View& view, const Id& id);
void move_bookmarks(View& view, const Id& old_id, const Id& new_id);
void set_bookmark_target(View& view, std::string_view name, const Id& id);
void add_unique_head(View& view, const Id& id);

std::optional<std::size_t> find_bookmark(const View& view, std::string_view name);
std::optional<std::size_t> find_tag(const View& view, std::string_view name);
std::vector<std::string> bookmark_names(const View& view, const Id& id);
std::vector<std::string> tag_names(const View& view, const Id& id);

bool mark_native(const fs::path& root, const Id& id);
std::vector<Id> load_native(const fs::path& root);
bool is_native(const std::vector<Id>& native, const Id& id);

int fsck_repository(const fs::path& root, bool verbose);

} // namespace vn
