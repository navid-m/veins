#include "worktree/worktree.h"

#include "merge/merge.h"
#include "worktree/attributes.h"

#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <cstring>
#include <fstream>
#include <functional>
#include <iostream>
#include <memory>
#include <mutex>
#include <set>
#include <thread>
#include <unordered_map>

#if !defined(_WIN32)
#include <dirent.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>
#endif

namespace vn {

namespace {

struct CacheEntry {
    std::string path;
    std::uint64_t size = 0;
    std::uint64_t mtime_ns = 0;
    std::uint64_t inode = 0;
    std::uint8_t kind = 0;
    bool executable = false;
    Id target{};
    bool trusted = false;
};

struct Cache {
    std::vector<CacheEntry> entries;
    std::unordered_map<std::string_view, std::size_t> index;
    std::int64_t written_ms = 0;
};

void build_cache_index(Cache& cache) {
    cache.index.clear();
    cache.index.reserve(cache.entries.size() * 2);
    for (std::size_t i = 0; i < cache.entries.size(); ++i)
        cache.index.emplace(std::string_view(cache.entries[i].path), i);
}

std::string join_rel(std::string_view base, std::string_view name) {
    if (base.empty())
        return std::string(name);
    std::string out(base);
    out.push_back('/');
    out.append(name);
    return out;
}

bool name_ends_with(std::string_view name, std::string_view suffix) {
    return name.size() >= suffix.size() && name.substr(name.size() - suffix.size()) == suffix;
}

std::optional<std::string> sidecar_base(std::string_view name) {
    if (name_ends_with(name, ".base") && name.size() > 5)
        return std::string(name.substr(0, name.size() - 5));
    if (name_ends_with(name, ".ours") && name.size() > 5)
        return std::string(name.substr(0, name.size() - 5));
    if (name_ends_with(name, ".theirs") && name.size() > 7)
        return std::string(name.substr(0, name.size() - 7));
    std::size_t digits = 0;
    while (digits < name.size() && name[name.size() - 1 - digits] >= '0' &&
           name[name.size() - 1 - digits] <= '9')
        ++digits;
    if (digits > 0) {
        const std::size_t stem_end = name.size() - digits;
        const std::string_view stem = name.substr(0, stem_end);
        if (stem_end > 5 && name_ends_with(stem, ".base"))
            return std::string(stem.substr(0, stem.size() - 5));
        if (stem_end > 7 && name_ends_with(stem, ".theirs"))
            return std::string(stem.substr(0, stem.size() - 7));
    }
    return std::nullopt;
}

bool is_meta_name(std::string_view name) {
    return name == ".veins" || name == ".git";
}

#if !defined(_WIN32)
std::optional<StatInfo> stat_info_from_native(const struct stat& st) {
    StatInfo info;
    if (S_ISLNK(st.st_mode)) {
        info.kind = 3;
    } else if (S_ISDIR(st.st_mode)) {
        info.kind = 2;
    } else if (S_ISREG(st.st_mode)) {
        info.kind = 1;
    } else {
        return std::nullopt;
    }
    info.executable = (st.st_mode & 0111) != 0;
    info.mode = static_cast<std::uint32_t>(st.st_mode & 0777);
    info.size = static_cast<std::uint64_t>(st.st_size);
    info.inode = static_cast<std::uint64_t>(st.st_ino);
#if defined(__APPLE__)
    info.mtime_ns = static_cast<std::uint64_t>(st.st_mtimespec.tv_sec) * 1'000'000'000ull +
                    static_cast<std::uint64_t>(st.st_mtimespec.tv_nsec);
#else
    info.mtime_ns = static_cast<std::uint64_t>(st.st_mtim.tv_sec) * 1'000'000'000ull +
                    static_cast<std::uint64_t>(st.st_mtim.tv_nsec);
#endif
    return info;
}
#endif

bool cache_matches(const CacheEntry& entry, const StatInfo& info, bool executable,
                   std::int64_t now_ms, std::int64_t written_ms) {
    if (entry.size != info.size || entry.mtime_ns != info.mtime_ns || entry.inode != info.inode)
        return false;
    if (entry.executable != executable || entry.kind != info.kind)
        return false;
    if (entry.trusted)
        return true;
    const std::int64_t now_ns = now_ms * 1'000'000;
    const std::int64_t written_ns = written_ms * 1'000'000;
    constexpr std::int64_t window = 2'000'000'000;
    if (static_cast<std::int64_t>(info.mtime_ns) >= written_ns - window)
        return false;
    if (now_ns - static_cast<std::int64_t>(info.mtime_ns) < window)
        return false;
    return true;
}

Cache load_cache(const fs::path& root) {
    Cache cache;
    auto data = read_file_opt(working_copy_dir(root) / "stat-cache");
    if (!data || data->size() < 13)
        return cache;
    if (std::memcmp(data->data(), "VST1", 4) != 0)
        return cache;
    Reader r(Bytes(data->data() + 4, data->size() - 4));
    const auto version = r.u8();
    if (!version || (*version != 49 && *version != 50))
        return cache;
    const auto written = r.u64le();
    if (!written)
        return cache;
    cache.written_ms = static_cast<std::int64_t>(*written);
    const auto count = r.varint();
    if (!count)
        return cache;
    for (std::uint64_t i = 0; i < *count; ++i) {
        auto path = r.string_bytes(65536);
        if (!path)
            break;
        const auto size = r.u64le();
        const auto mtime = r.u64le();
        const auto inode = r.u64le();
        const auto kind = r.u8();
        const auto executable = r.u8();
        bool trusted = false;
        if (*version >= 50) {
            const auto trusted_byte = r.u8();
            if (!trusted_byte)
                break;
            trusted = *trusted_byte != 0;
        }
        const auto target = r.id();
        if (!size || !mtime || !inode || !kind || !executable || !target)
            break;
        cache.entries.push_back(CacheEntry{std::move(*path), *size, *mtime, *inode, *kind,
                                           *executable != 0, *target, trusted});
    }
    return cache;
}

bool save_cache(const fs::path& root, const std::vector<CacheEntry>& entries,
                std::int64_t written_ms) {
    ByteWriter w(4096);
    w.raw("VST1");
    w.u8(50);
    w.u64le(static_cast<std::uint64_t>(written_ms));
    w.varint(entries.size());
    for (const auto& entry : entries) {
        w.length_prefixed(entry.path);
        w.u64le(entry.size);
        w.u64le(entry.mtime_ns);
        w.u64le(entry.inode);
        w.u8(entry.kind);
        w.u8(entry.executable ? 1 : 0);
        w.u8(entry.trusted ? 1 : 0);
        w.id(entry.target);
    }
    const fs::path final_path = working_copy_dir(root) / "stat-cache";
    return write_file(final_path, w.view());
}

bool cache_equal(const std::vector<CacheEntry>& a, const std::vector<CacheEntry>& b) {
    if (a.size() != b.size())
        return false;
    for (std::size_t i = 0; i < a.size(); ++i) {
        if (a[i].path != b[i].path || a[i].size != b[i].size ||
            a[i].mtime_ns != b[i].mtime_ns || a[i].inode != b[i].inode ||
            a[i].kind != b[i].kind || a[i].executable != b[i].executable ||
            a[i].trusted != b[i].trusted ||
            std::memcmp(a[i].target.data(), b[i].target.data(), ID_LEN) != 0)
            return false;
    }
    return true;
}

bool cache_entry_less(const CacheEntry& a, const CacheEntry& b) {
    return compare(bytes_of(a.path), bytes_of(b.path)) < 0;
}

void sort_cache(std::vector<CacheEntry>& entries) {
    if (std::is_sorted(entries.begin(), entries.end(), cache_entry_less))
        return;
    std::stable_sort(entries.begin(), entries.end(), cache_entry_less);
}

const CacheEntry* cache_lookup(const Cache& cache, std::string_view path) {
    const auto found = cache.index.find(path);
    if (found == cache.index.end())
        return nullptr;
    return &cache.entries[found->second];
}

Id add_blob_data(Txn& txn, Bytes data) {
    BlobBuild build = build_blob(data);
    for (auto& object : build.objects) {
        const Id id = object.id ? *object.id : object_id(object.type, bytes_of(object.body));
        (void)txn.add_known(object.type, id, std::move(object.body));
    }
    return build.root;
}

struct BuildState {
    bool failed = false;
    std::size_t added_files = 0;
    std::size_t deleted_files = 0;
};

std::optional<Id> empty_tree_id(Txn& txn) {
    static const std::vector<TreeEntry> empty;
    auto body = encode_tree(empty);
    if (!body)
        return std::nullopt;
    return txn.add_object(TYPE_TREE, std::move(*body));
}

class ParallelPool {
public:
    static ParallelPool& instance() {
        static ParallelPool pool;
        return pool;
    }

    void run(std::size_t count, const std::function<void(std::size_t)>& function) {
        if (count == 0)
            return;
        std::size_t workers = available_cpu_count();
        if (workers == 0)
            workers = 1;
        workers = std::min<std::size_t>(workers, count);
        workers = std::min<std::size_t>(workers, 4);
        if (workers <= 1) {
            for (std::size_t i = 0; i < count; ++i)
                function(i);
            return;
        }
        {
            std::lock_guard<std::mutex> lock(mutex_);
            function_ = &function;
            count_ = count;
            next_.store(0, std::memory_order_relaxed);
            remaining_ = threads_.size();
            ++generation_;
        }
        wake_.notify_all();
        for (;;) {
            const std::size_t index = next_.fetch_add(1, std::memory_order_relaxed);
            if (index >= count)
                break;
            function(index);
        }
        std::unique_lock<std::mutex> lock(mutex_);
        done_.wait(lock, [&]() { return remaining_ == 0; });
        function_ = nullptr;
        count_ = 0;
    }

private:
    ParallelPool() {
        std::size_t workers = available_cpu_count();
        if (workers <= 1)
            return;
        workers = std::min<std::size_t>(workers, 4) - 1;
        threads_.reserve(workers);
        for (std::size_t i = 0; i < workers; ++i)
            threads_.emplace_back([this]() { worker(); });
    }

    ~ParallelPool() {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            stopping_ = true;
            ++generation_;
        }
        wake_.notify_all();
        for (auto& thread : threads_)
            thread.join();
    }

    void worker() {
        std::size_t seen = 0;
        for (;;) {
            std::unique_lock<std::mutex> lock(mutex_);
            wake_.wait(lock, [&]() { return generation_ != seen; });
            seen = generation_;
            if (stopping_)
                return;
            const auto* function = function_;
            const std::size_t count = count_;
            lock.unlock();
            if (function) {
                for (;;) {
                    const std::size_t index = next_.fetch_add(1, std::memory_order_relaxed);
                    if (index >= count)
                        break;
                    (*function)(index);
                }
            }
            lock.lock();
            if (generation_ == seen && remaining_ > 0 && --remaining_ == 0)
                done_.notify_one();
        }
    }

    std::mutex mutex_;
    std::condition_variable wake_;
    std::condition_variable done_;
    std::vector<std::thread> threads_;
    const std::function<void(std::size_t)>* function_ = nullptr;
    std::size_t count_ = 0;
    std::atomic<std::size_t> next_{0};
    std::size_t remaining_ = 0;
    std::size_t generation_ = 0;
    bool stopping_ = false;
};

template <typename Function> void parallel_for(std::size_t count, Function function) {
    ParallelPool::instance().run(count, std::function<void(std::size_t)>(std::move(function)));
}

std::optional<Id> build_dir(Txn& txn, const fs::path& root, std::string_view base,
                            std::optional<Id> old_tree_id, const IgnoreRules& base_rules,
                            const AttributeRules& attributes, bool cache_valid, const Cache& cache,
                            std::vector<CacheEntry>& new_cache, std::int64_t now_ms,
                            BuildState& state, std::size_t depth) {
    if (depth > MAX_TREE_DEPTH) {
        state.failed = true;
        return std::nullopt;
    }

    IgnoreRules local = base_rules;
    ignore_load_file(local, root, base, ".vnexclude");
    ignore_load_file(local, root, base, ".gitignore");

    std::optional<Tree> old_tree;
    if (old_tree_id) {
        auto body = txn.store().read_body(*old_tree_id, TYPE_TREE);
        if (!body) {
            state.failed = true;
            return std::nullopt;
        }
        auto decoded = decode_tree(bytes_of(*body));
        if (!decoded) {
            state.failed = true;
            return std::nullopt;
        }
        old_tree = std::move(*decoded);
    }

    const fs::path dir = base.empty() ? root : root / path_from_bytes(base);
    if (!path_is_dir(dir)) {
        state.failed = true;
        return std::nullopt;
    }

#if !defined(_WIN32)
    DIR* dirp = ::opendir(dir.c_str());
#endif
    std::vector<std::string> names;
#if !defined(_WIN32)
    if (dirp) {
        while (dirent* entry = ::readdir(dirp)) {
            const char* name = entry->d_name;
            if (std::strcmp(name, ".") == 0 || std::strcmp(name, "..") == 0)
                continue;
            names.emplace_back(name);
        }
    } else {
        names = list_directory(dir);
    }
#else
    names = list_directory(dir);
#endif
    std::sort(names.begin(), names.end(), [](const std::string& a, const std::string& b) {
        return compare(bytes_of(a), bytes_of(b)) < 0;
    });

    std::vector<std::optional<StatInfo>> infos(names.size());
    auto stat_at = [&](std::size_t index) {
#if !defined(_WIN32)
        if (dirp) {
            struct stat st {};
            if (::fstatat(::dirfd(dirp), names[index].c_str(), &st, AT_SYMLINK_NOFOLLOW) == 0)
                infos[index] = stat_info_from_native(st);
            return;
        }
#endif
        infos[index] = stat_path(dir / path_from_bytes(names[index]));
    };
    if (names.size() >= 32)
        parallel_for(names.size(), stat_at);
    else
        for (std::size_t i = 0; i < names.size(); ++i)
            stat_at(i);
#if !defined(_WIN32)
    if (dirp)
        ::closedir(dirp);
#endif

    enum class PlanKind { Skip, Conflict, Directory, Symlink, File };
    struct Plan {
        PlanKind kind = PlanKind::Skip;
        std::string name;
        std::string rel;
        StatInfo info;
        std::optional<Id> target;
        std::optional<Id> child_old;
        bool executable = false;
        bool needs_read = false;
        bool trusted = false;
    };

    std::vector<Plan> plans;
    plans.reserve(names.size());
    std::size_t old_cursor = 0;
    for (std::size_t i = 0; i < names.size(); ++i) {
        const std::string& name = names[i];
        if (is_meta_name(name))
            continue;
        if (!infos[i])
            continue;
        int old_index = -1;
        if (old_tree) {
            while (old_cursor < old_tree->entries.size() &&
                   compare(bytes_of(old_tree->entries[old_cursor].name), bytes_of(name)) < 0)
                ++old_cursor;
            if (old_cursor < old_tree->entries.size() &&
                compare(bytes_of(old_tree->entries[old_cursor].name), bytes_of(name)) == 0)
                old_index = static_cast<int>(old_cursor);
        }
        if (old_tree) {
            if (auto base_name = sidecar_base(name)) {
                const int index = find_tree_name(*old_tree, *base_name);
                if (index >= 0 &&
                    old_tree->entries[static_cast<std::size_t>(index)].kind == KIND_CONFLICT)
                    continue;
            }
        }

        Plan plan;
        plan.name = name;
        plan.rel = join_rel(base, name);
        plan.info = *infos[i];
        const bool is_dir = plan.info.kind == 2;
        const bool ignored = ignore_ignored(local, plan.rel, is_dir);
        if (old_index >= 0 &&
            old_tree->entries[static_cast<std::size_t>(old_index)].kind == KIND_CONFLICT) {
            plan.kind = PlanKind::Conflict;
            plan.target = old_tree->entries[static_cast<std::size_t>(old_index)].target;
            plans.push_back(std::move(plan));
            continue;
        }
        if (ignored && old_index < 0)
            continue;

        if (is_dir) {
            plan.kind = PlanKind::Directory;
            if (old_tree && old_index >= 0) {
                const auto& old_entry = old_tree->entries[static_cast<std::size_t>(old_index)];
                if (old_entry.kind == KIND_SUBTREE)
                    plan.child_old = old_entry.target;
            }
            plans.push_back(std::move(plan));
        } else if (plan.info.kind == 3) {
            plan.kind = PlanKind::Symlink;
            if (old_index < 0)
                ++state.added_files;
            plans.push_back(std::move(plan));
        } else if (plan.info.kind == 1) {
            plan.kind = PlanKind::File;
            plan.executable = plan.info.executable;
            if (old_index < 0)
                ++state.added_files;
            if (cache_valid) {
                if (const auto* cached = cache_lookup(cache, plan.rel)) {
                    if (cache_matches(*cached, plan.info, plan.executable, now_ms,
                                      cache.written_ms)) {
                        plan.target = cached->target;
                        plan.trusted = cached->trusted;
                    }
                }
            }
            plan.needs_read = !plan.target.has_value();
            plans.push_back(std::move(plan));
        }
    }

    if (old_tree) {
        for (const auto& entry : old_tree->entries) {
            if (entry.kind != KIND_FILE && entry.kind != KIND_EXECUTABLE &&
                entry.kind != KIND_SYMLINK)
                continue;
            const auto it = std::lower_bound(
                plans.begin(), plans.end(), entry.name,
                [](const Plan& plan, const std::string& name) {
                    return compare(bytes_of(plan.name), bytes_of(name)) < 0;
                });
            if (it == plans.end() || it->name != entry.name)
                ++state.deleted_files;
        }
    }

    std::vector<std::size_t> jobs;
    std::uint64_t job_bytes = 0;
    for (std::size_t i = 0; i < plans.size(); ++i) {
        if (plans[i].kind == PlanKind::File && plans[i].needs_read) {
            jobs.push_back(i);
            job_bytes += plans[i].info.size;
        }
    }

    struct BuildResult {
        BlobBuild build;
        bool ok = false;
        bool trusted = false;
    };
    std::vector<BuildResult> results(jobs.size());
    auto build_at = [&](std::size_t index) {
        const Plan& plan = plans[jobs[index]];
        const fs::path path = root / path_from_bytes(plan.rel);
        auto data = read_file_opt(path);
        if (!data)
            return;
        const auto path_attributes = attributes.lookup(plan.rel);
        if (path_attributes.eol != AttributeEol::None &&
            path_attributes.text != AttributeText::Binary) {
            const auto normalized = normalize_eol(bytes_of(*data), path_attributes.eol);
            results[index].build = build_blob(bytes_of(normalized));
        } else {
            results[index].build = build_blob(bytes_of(*data));
        }
        results[index].ok = true;
        // A file whose timestamp has sub-millisecond precision cannot be
        // modified without the modification moving mtime, so a second stat
        // that matches the first makes this hash durable for the cache. Coarse
        // filesystems keep the conservative two-second window instead.
        if ((plan.info.mtime_ns % 1'000'000u) != 0) {
            const auto again = stat_path(path);
            results[index].trusted =
                again && again->size == plan.info.size && again->mtime_ns == plan.info.mtime_ns &&
                again->inode == plan.info.inode && again->kind == plan.info.kind &&
                again->executable == plan.info.executable;
        }
    };
    if (jobs.size() >= 32 || job_bytes >= 1'000'000)
        parallel_for(jobs.size(), build_at);
    else
        for (std::size_t i = 0; i < jobs.size(); ++i)
            build_at(i);

    for (std::size_t i = 0; i < jobs.size(); ++i) {
        if (!results[i].ok) {
            state.failed = true;
            return std::nullopt;
        }
        Plan& plan = plans[jobs[i]];
        for (auto& object : results[i].build.objects) {
            const Id id = object.id ? *object.id : object_id(object.type, bytes_of(object.body));
            (void)txn.add_known(object.type, id, std::move(object.body));
        }
        plan.target = results[i].build.root;
        plan.trusted = plan.trusted || results[i].trusted;
    }

    std::vector<TreeEntry> entries;
    entries.reserve(plans.size());
    for (auto& plan : plans) {
        switch (plan.kind) {
        case PlanKind::Skip:
            break;
        case PlanKind::Conflict:
            if (plan.target)
                entries.push_back(TreeEntry{plan.name, KIND_CONFLICT, *plan.target});
            break;
        case PlanKind::Directory: {
            auto child = build_dir(txn, root, plan.rel, plan.child_old, local, attributes,
                                   cache_valid, cache, new_cache, now_ms, state, depth + 1);
            if (state.failed)
                return std::nullopt;
            if (child)
                entries.push_back(TreeEntry{plan.name, KIND_SUBTREE, *child});
            break;
        }
        case PlanKind::Symlink: {
            auto target = path_read_symlink(root / path_from_bytes(plan.rel));
            if (!target) {
                state.failed = true;
                return std::nullopt;
            }
            const Id blob = add_blob_data(txn, bytes_of(*target));
            entries.push_back(TreeEntry{plan.name, KIND_SYMLINK, blob});
            new_cache.push_back(CacheEntry{plan.rel, plan.info.size, plan.info.mtime_ns,
                                           plan.info.inode, plan.info.kind, false, blob, false});
            break;
        }
        case PlanKind::File: {
            if (!plan.target) {
                state.failed = true;
                return std::nullopt;
            }
            new_cache.push_back(CacheEntry{plan.rel, plan.info.size, plan.info.mtime_ns,
                                           plan.info.inode, plan.info.kind, plan.executable,
                                           *plan.target, plan.trusted});
            entries.push_back(
                TreeEntry{plan.name, plan.executable ? KIND_EXECUTABLE : KIND_FILE, *plan.target});
            break;
        }
        }
    }

    if (entries.empty())
        return std::nullopt;
    auto body = encode_tree(entries);
    if (!body) {
        state.failed = true;
        return std::nullopt;
    }
    return txn.add_object(TYPE_TREE, std::move(*body));
}

struct FastCacheUpdate {
    std::size_t index = 0;
    CacheEntry entry;
};

struct FastFileChange {
    Id target{};
    bool executable = false;
};

struct FastSnapshotState {
    bool ok = true;
    bool cache_dirty = false;
    std::vector<FastCacheUpdate> updates;
    std::set<std::string, std::less<>> changed_dirs;
    std::unordered_map<std::string, FastFileChange> changed_files;
};

struct CacheChildren {
    std::vector<std::string> files;
    std::vector<std::string> dirs;
};

void collect_cache_children(const Cache& cache, std::string_view base, CacheChildren& out) {
    const std::string prefix = base.empty() ? std::string() : std::string(base) + "/";
    auto it = std::lower_bound(cache.entries.begin(), cache.entries.end(), prefix,
                               [](const CacheEntry& entry, const std::string& value) {
                                   return entry.path < value;
                               });
    for (; it != cache.entries.end(); ++it) {
        if (!it->path.starts_with(prefix))
            break;
        std::string_view rest(it->path.data() + prefix.size(), it->path.size() - prefix.size());
        if (rest.empty())
            continue;
        const std::size_t slash = rest.find('/');
        if (slash == std::string_view::npos)
            out.files.emplace_back(rest);
        else
            out.dirs.emplace_back(rest.substr(0, slash));
    }
    out.files.erase(std::unique(out.files.begin(), out.files.end()), out.files.end());
    out.dirs.erase(std::unique(out.dirs.begin(), out.dirs.end()), out.dirs.end());
}

bool cache_fields_equal(const CacheEntry& a, const CacheEntry& b) {
    return a.size == b.size && a.mtime_ns == b.mtime_ns && a.inode == b.inode &&
           a.kind == b.kind && a.executable == b.executable && a.trusted == b.trusted &&
           std::memcmp(a.target.data(), b.target.data(), ID_LEN) == 0;
}

bool fast_scan_dir(Txn& txn, const fs::path& root, std::string_view base, const IgnoreRules& base_rules,
                   const Cache& cache, std::int64_t now_ms, FastSnapshotState& state,
                   std::size_t depth) {
    if (depth > MAX_TREE_DEPTH) {
        state.ok = false;
        return false;
    }
    IgnoreRules local = base_rules;
    ignore_load_file(local, root, base, ".vnexclude");
    ignore_load_file(local, root, base, ".gitignore");
    if (!local.items.empty()) {
        state.ok = false;
        return false;
    }
    const fs::path dir = base.empty() ? root : root / path_from_bytes(base);
    if (!path_is_dir(dir)) {
        state.ok = false;
        return false;
    }
#if !defined(_WIN32)
    DIR* dirp = ::opendir(dir.c_str());
#endif
    std::vector<std::string> names;
#if !defined(_WIN32)
    if (dirp) {
        while (dirent* entry = ::readdir(dirp)) {
            const char* name = entry->d_name;
            if (std::strcmp(name, ".") == 0 || std::strcmp(name, "..") == 0)
                continue;
            names.emplace_back(name);
        }
    } else {
        names = list_directory(dir);
    }
#else
    names = list_directory(dir);
#endif
    std::vector<std::optional<StatInfo>> infos(names.size());
    auto stat_at = [&](std::size_t index) {
#if !defined(_WIN32)
        if (dirp) {
            struct stat st {};
            if (::fstatat(::dirfd(dirp), names[index].c_str(), &st, AT_SYMLINK_NOFOLLOW) == 0)
                infos[index] = stat_info_from_native(st);
            return;
        }
#endif
        infos[index] = stat_path(dir / path_from_bytes(names[index]));
    };
    if (names.size() >= 32)
        parallel_for(names.size(), stat_at);
    else
        for (std::size_t i = 0; i < names.size(); ++i)
            stat_at(i);
#if !defined(_WIN32)
    if (dirp)
        ::closedir(dirp);
#endif

    std::vector<std::string> visible_files;
    std::vector<std::string> visible_dirs;
    for (std::size_t i = 0; i < names.size(); ++i) {
        if (!infos[i] || is_meta_name(names[i]))
            continue;
        if (infos[i]->kind == 2)
            visible_dirs.push_back(names[i]);
        else if (infos[i]->kind == 1)
            visible_files.push_back(names[i]);
        else {
            state.ok = false;
            return false;
        }
    }
    CacheChildren expected;
    collect_cache_children(cache, base, expected);
    if (expected.files.size() != visible_files.size() ||
        expected.dirs.size() != visible_dirs.size()) {
        state.ok = false;
        return false;
    }
    for (const auto& name : visible_files) {
        if (!std::binary_search(expected.files.begin(), expected.files.end(), name)) {
            state.ok = false;
            return false;
        }
    }
    for (const auto& name : visible_dirs) {
        if (!std::binary_search(expected.dirs.begin(), expected.dirs.end(), name)) {
            state.ok = false;
            return false;
        }
    }

    bool changed = false;
    std::string rel;
    for (std::size_t i = 0; i < names.size(); ++i) {
        const std::string& name = names[i];
        if (!infos[i] || is_meta_name(name))
            continue;
        const StatInfo& info = *infos[i];
        rel.assign(base);
        if (!rel.empty())
            rel.push_back('/');
        rel.append(name);
        if (info.kind == 2) {
            if (fast_scan_dir(txn, root, rel, local, cache, now_ms, state, depth + 1))
                changed = true;
            if (!state.ok)
                return false;
            continue;
        }
        const CacheEntry* cached = cache_lookup(cache, rel);
        if (!cached) {
            state.ok = false;
            return false;
        }
        if (cache_matches(*cached, info, cached->executable, now_ms, cache.written_ms))
            continue;
        auto data = read_file_opt(root / path_from_bytes(rel));
        if (!data) {
            state.ok = false;
            return false;
        }
        const Id target = add_blob_data(txn, bytes_of(*data));
        bool trusted = false;
        if ((info.mtime_ns % 1'000'000u) != 0) {
            const auto again = stat_path(root / path_from_bytes(rel));
            trusted = again && again->size == info.size && again->mtime_ns == info.mtime_ns &&
                      again->inode == info.inode && again->kind == info.kind &&
                      again->executable == info.executable;
        }
        if (std::memcmp(target.data(), cached->target.data(), ID_LEN) != 0 ||
            info.executable != cached->executable) {
            state.changed_files[rel] = FastFileChange{target, info.executable};
            changed = true;
        }
        CacheEntry updated = *cached;
        updated.size = info.size;
        updated.mtime_ns = info.mtime_ns;
        updated.inode = info.inode;
        updated.kind = info.kind;
        updated.executable = info.executable;
        updated.target = target;
        updated.trusted = trusted;
        if (!cache_fields_equal(*cached, updated)) {
            state.updates.push_back(
                FastCacheUpdate{static_cast<std::size_t>(cached - cache.entries.data()),
                                std::move(updated)});
            state.cache_dirty = true;
        }
    }
    if (changed)
        state.changed_dirs.insert(std::string(base));
    return changed;
}

std::optional<Id> fast_build_dir(Txn& txn, const fs::path& root, std::string_view base,
                                 const Id& old_tree_id, FastSnapshotState& state,
                                 std::size_t depth) {
    if (depth > MAX_TREE_DEPTH) {
        state.ok = false;
        return std::nullopt;
    }
    if (!state.changed_dirs.contains(base))
        return old_tree_id;
    auto body = txn.store().read_body(old_tree_id, TYPE_TREE);
    if (!body) {
        state.ok = false;
        return std::nullopt;
    }
    auto tree = decode_tree(bytes_of(*body));
    if (!tree) {
        state.ok = false;
        return std::nullopt;
    }
    std::string rel;
    for (auto& entry : tree->entries) {
        rel.assign(base);
        if (!rel.empty())
            rel.push_back('/');
        rel.append(entry.name);
        if (entry.kind == KIND_SUBTREE) {
            auto child = fast_build_dir(txn, root, rel, entry.target, state, depth + 1);
            if (!child) {
                state.ok = false;
                return std::nullopt;
            }
            entry.target = *child;
        } else {
            const auto found = state.changed_files.find(rel);
            if (found != state.changed_files.end()) {
                entry.target = found->second.target;
                entry.kind = found->second.executable ? KIND_EXECUTABLE : KIND_FILE;
            }
        }
    }
    auto encoded = encode_tree(tree->entries);
    if (!encoded) {
        state.ok = false;
        return std::nullopt;
    }
    return txn.add_object(TYPE_TREE, std::move(*encoded));
}

std::optional<Id> fast_snapshot(Txn& txn, const fs::path& root, const Id& old_tree,
                                const IgnoreRules& rules, const Cache& cache,
                                std::int64_t now_ms, FastSnapshotState& state) {
    state.ok = true;
    (void)fast_scan_dir(txn, root, "", rules, cache, now_ms, state, 0);
    if (!state.ok)
        return std::nullopt;
    if (state.changed_dirs.empty())
        return old_tree;
    return fast_build_dir(txn, root, "", old_tree, state, 0);
}

struct WalkEntry {
    std::string path;
    std::uint8_t kind = 0;
    Id target{};
};

bool valid_checkout_component(std::string_view component) {
    if (!valid_name(component))
        return false;
    return !ascii_iequals(bytes_of(component), bytes_of(".git"));
}

bool valid_checkout_path(std::string_view path) {
    if (!valid_path(path))
        return false;
    std::size_t start = 0;
    for (std::size_t i = 0; i <= path.size(); ++i) {
        if (i == path.size() || path[i] == '/') {
            if (!valid_checkout_component(path.substr(start, i - start)))
                return false;
            start = i + 1;
        }
    }
    return true;
}

bool has_symlink_component(const fs::path& root, std::string_view rel) {
    fs::path current = root;
    std::size_t start = 0;
    for (std::size_t i = 0; i < rel.size(); ++i) {
        if (rel[i] == '/') {
            if (i == start)
                return true;
            current /= path_from_bytes(rel.substr(start, i - start));
            const auto info = stat_path(current);
            if (info && info->kind == 3)
                return true;
            start = i + 1;
        }
    }
    return false;
}

bool ensure_safe_dirs(const fs::path& root, std::string_view rel) {
    if (rel.empty())
        return true;
    fs::path current = root;
    std::size_t start = 0;
    for (std::size_t i = 0; i <= rel.size(); ++i) {
        const bool at_end = i == rel.size();
        if (!at_end && rel[i] != '/')
            continue;
        const std::string_view component = rel.substr(start, i - start);
        if (component.empty())
            return false;
        if (at_end)
            break; // final component is the file
        current /= path_from_bytes(component);
        const auto info = stat_path(current);
        if (info) {
            if (info->kind == 3 || info->kind != 2)
                return false;
        } else if (!ensure_directory(current)) {
            return false;
        }
        start = i + 1;
    }
    return true;
}

bool remove_any(const fs::path& path) {
    std::error_code ec;
    if (path_is_dir(path) && !path_is_symlink(path)) {
        fs::remove_all(path, ec);
        return !ec;
    }
    return remove_file(path);
}

#if !defined(_WIN32)
mode_t process_umask() {
    static const mode_t value = []() {
        const mode_t mask = ::umask(0);
        ::umask(mask);
        return mask;
    }();
    return value;
}
#endif

struct CheckoutError {    std::string path;
    std::string reason;

    void set(std::string path_value, std::string reason_value = {}) {
        if (!path.empty() || !reason.empty())
            return;
        path = std::move(path_value);
        reason = std::move(reason_value);
    }

    std::string describe() const {
        if (path.empty())
            return reason.empty() ? "unknown error" : reason;
        if (reason.empty())
            return path;
        return path + ": " + reason;
    }
};

bool write_bytes_to_path(const fs::path& root, std::string_view rel, Bytes data, bool executable,
                         bool dirs_ready, CheckoutError& error) {
    if (!dirs_ready) {
        if (!valid_checkout_path(rel)) {
            error.set(std::string(rel), "invalid path");
            return false;
        }
        if (has_symlink_component(root, rel)) {
            error.set(std::string(rel), "path traverses a symlink");
            return false;
        }
        if (!ensure_safe_dirs(root, rel)) {
            error.set(std::string(rel), "cannot create parent directory");
            return false;
        }
    }
    const fs::path final_path = root / path_from_bytes(rel);
    const auto existing = stat_path(final_path);
    if (existing && existing->kind == 2) {
        error.set(std::string(rel), "destination is a directory");
        return false;
    }
    if (existing && existing->kind == 3)
        (void)remove_file(final_path);
    const std::uint32_t desired_mode = executable ? 0755u : 0644u;
    if (!write_file(final_path, data, !dirs_ready, desired_mode)) {
        error.set(std::string(rel), "cannot write file");
        return false;
    }
#if !defined(_WIN32)
    const mode_t mode = static_cast<mode_t>(desired_mode);
    const bool has_regular = existing && existing->kind == 1;
    const bool mode_matches = has_regular && existing->mode == desired_mode;
    const bool creation_matches =
        !has_regular &&
        (desired_mode & ~static_cast<std::uint32_t>(process_umask())) == desired_mode;
    if (!mode_matches && !creation_matches)
        (void)::chmod(final_path.c_str(), mode);
#else
    (void)executable;
#endif
    return true;
}

bool write_symlink_to_path(const fs::path& root, std::string_view rel, std::string_view target,
                           bool dirs_ready, CheckoutError& error) {
    if (!dirs_ready) {
        if (!valid_checkout_path(rel)) {
            error.set(std::string(rel), "invalid path");
            return false;
        }
        if (has_symlink_component(root, rel)) {
            error.set(std::string(rel), "path traverses a symlink");
            return false;
        }
        if (!ensure_safe_dirs(root, rel)) {
            error.set(std::string(rel), "cannot create parent directory");
            return false;
        }
    }
    const fs::path final_path = root / path_from_bytes(rel);
    const auto existing = stat_path(final_path);
    if (existing && existing->kind == 2) {
        error.set(std::string(rel), "destination is a directory");
        return false;
    }
    if (existing)
        (void)remove_any(final_path);
    std::error_code ec;
    fs::create_symlink(path_from_bytes(target), final_path, ec);
    if (ec) {
        error.set(std::string(rel), "cannot create symlink");
        return false;
    }
    return true;
}

bool write_entry(Store& store, const fs::path& root, const WalkEntry& entry,
                 const AttributeRules* attributes, bool dirs_ready, CheckoutError& error) {
    if (entry.kind == KIND_SYMLINK) {
        auto data = read_blob(store, entry.target);
        if (!data) {
            error.set(entry.path, "cannot read blob " + hex_encode(entry.target));
            return false;
        }
        return write_symlink_to_path(root, entry.path, str_of(bytes_of(*data)), dirs_ready, error);
    }
    auto data = read_blob(store, entry.target);
    if (!data) {
        error.set(entry.path, "cannot read blob " + hex_encode(entry.target));
        return false;
    }
    if (attributes) {
        const auto path_attributes = attributes->lookup(entry.path);
        if (path_attributes.eol != AttributeEol::None &&
            path_attributes.text != AttributeText::Binary) {
            const auto normalized = normalize_eol(bytes_of(*data), path_attributes.eol);
            return write_bytes_to_path(root, entry.path, bytes_of(normalized),
                                       entry.kind == KIND_EXECUTABLE, dirs_ready, error);
        }
    }
    return write_bytes_to_path(root, entry.path, bytes_of(*data), entry.kind == KIND_EXECUTABLE,
                               dirs_ready, error);
}

bool prune_empty_parents(const fs::path& root, std::string_view rel) {
    std::size_t end = rel.size();
    while (end > 0) {
        const std::size_t slash = rel.rfind('/', end - 1);
        if (slash == std::string_view::npos)
            break;
        const std::string parent(rel.substr(0, slash));
        const fs::path abs = root / path_from_bytes(parent);
        std::error_code ec;
        if (!fs::remove(abs, ec) || ec)
            break;
        end = slash;
    }
    return true;
}

void remove_tracked_path(const fs::path& root, std::string_view rel) {
    const fs::path abs = root / path_from_bytes(rel);
    if (path_exists(abs) || path_is_symlink(abs)) {
        (void)remove_any(abs);
        (void)prune_empty_parents(root, rel);
    }
}

std::vector<std::string> sidecar_suffixes() {
    std::vector<std::string> out = {".base", ".ours", ".theirs"};
    for (int n = 2; n <= 64; ++n) {
        out.push_back(".base" + std::to_string(n));
        out.push_back(".theirs" + std::to_string(n));
    }
    return out;
}

void delete_sidecars(const fs::path& root, std::string_view path) {
    static const auto suffixes = sidecar_suffixes();
    for (const auto& suffix : suffixes) {
        std::string full(path);
        full += suffix;
        remove_tracked_path(root, full);
    }
}

bool delete_stale(Store& store, const fs::path& root, const std::vector<FlatEntry>& old_entries,
                  const std::vector<FlatEntry>& new_entries) {
    std::vector<const FlatEntry*> stale;
    std::size_t new_index = 0;
    for (const auto& old_entry : old_entries) {
        if (old_entry.kind == KIND_SUBMODULE)
            continue;
        while (new_index < new_entries.size() &&
               compare(bytes_of(new_entries[new_index].path), bytes_of(old_entry.path)) < 0) {
            ++new_index;
        }
        if (new_index < new_entries.size() &&
            compare(bytes_of(new_entries[new_index].path), bytes_of(old_entry.path)) == 0) {
            continue;
        }
        stale.push_back(&old_entry);
    }

    std::atomic<bool> ok{true};
    auto remove_at = [&](std::size_t index) {
        const auto& old_entry = *stale[index];
        const fs::path abs = root / path_from_bytes(old_entry.path);
        const auto info = stat_path(abs);
        if (info) {
            const bool removed = info->kind == 2 ? remove_tree(abs) : remove_file(abs);
            if (!removed)
                ok.store(false, std::memory_order_relaxed);
        }
        if (old_entry.kind == KIND_CONFLICT)
            delete_sidecars(root, old_entry.path);
    };
    if (stale.size() >= 256)
        parallel_for(stale.size(), remove_at);
    else
        for (std::size_t i = 0; i < stale.size(); ++i)
            remove_at(i);

    std::set<std::string> prune_dirs;
    for (const auto* old_entry : stale) {
        std::size_t slash = old_entry->path.rfind('/');
        while (slash != std::string::npos) {
            prune_dirs.insert(old_entry->path.substr(0, slash));
            if (slash == 0)
                break;
            slash = old_entry->path.rfind('/', slash - 1);
        }
    }
    std::vector<std::string> ordered(prune_dirs.begin(), prune_dirs.end());
    std::sort(ordered.begin(), ordered.end(), [](const std::string& a, const std::string& b) {
        if (a.size() != b.size())
            return a.size() > b.size();
        return a > b;
    });
    for (const auto& dir : ordered)
        (void)remove_file(root / path_from_bytes(dir));
    (void)store;
    return ok.load();
}

std::optional<Conflict> load_conflict(Store& store, const Id& id) {
    auto body = store.read_body(id, TYPE_CONFLICT);
    if (!body)
        return std::nullopt;
    auto decoded = decode_conflict(bytes_of(*body));
    if (!decoded)
        return std::nullopt;
    return std::move(*decoded);
}

bool write_tree_side(Store& store, const fs::path& root, const Id& tree_id, std::string_view prefix,
                     const AttributeRules* attributes, CheckoutError& error) {
    auto checked = flatten_tree_checked(store, tree_id);
    if (!checked) {
        error.set(std::string(prefix), "cannot read tree " + hex_encode(tree_id));
        return false;
    }
    const auto& entries = *checked;
    for (const auto& entry : entries) {
        if (entry.kind == KIND_CONFLICT)
            continue;
        if (entry.kind == KIND_SUBMODULE)
            continue;
        std::string path(prefix);
        if (!path.empty())
            path.push_back('/');
        path += entry.path;
        if (!write_entry(store, root, WalkEntry{path, entry.kind, entry.target}, attributes, false,
                         error))
            return false;
    }
    return true;
}

bool materialize_value(Store& store, const fs::path& root, std::string_view path,
                       const ConflictValue& value, const AttributeRules* attributes,
                       CheckoutError& error) {
    if (value.kind == 0) {
        remove_tracked_path(root, path);
        return true;
    }
    if (!value.target) {
        error.set(std::string(path), "conflict value has no target");
        return false;
    }
    if (value.kind == KIND_SUBTREE) {
        remove_tracked_path(root, path);
        return write_tree_side(store, root, *value.target, path, attributes, error);
    }
    return write_entry(store, root, WalkEntry{std::string(path), value.kind, *value.target},
                       attributes, false, error);
}

bool materialize_conflict(Store& store, const fs::path& root, std::string_view path,
                          const Id& target, const AttributeRules* attributes,
                          CheckoutError& error) {
    auto conflict = load_conflict(store, target);
    if (!conflict) {
        error.set(std::string(path), "cannot read conflict " + hex_encode(target));
        return false;
    }
    bool ok = true;
    for (std::size_t i = 0; i < conflict->removes.size(); ++i) {
        std::string suffix = i == 0 ? ".base" : ".base" + std::to_string(i + 1);
        std::string full(path);
        full += suffix;
        if (!materialize_value(store, root, full, conflict->removes[i], attributes, error))
            ok = false;
    }
    for (std::size_t i = 0; i < conflict->adds.size(); ++i) {
        std::string suffix;
        if (i == 0)
            suffix = ".ours";
        else if (i == 1)
            suffix = ".theirs";
        else
            suffix = ".theirs" + std::to_string(i + 1);
        std::string full(path);
        full += suffix;
        if (!materialize_value(store, root, full, conflict->adds[i], attributes, error))
            ok = false;
    }
    if (!conflict->adds.empty()) {
        if (!materialize_value(store, root, path, conflict->adds.front(), attributes, error))
            ok = false;
    } else {
        remove_tracked_path(root, path);
    }
    return ok;
}

void save_checkout_cache(const fs::path& root, const std::vector<FlatEntry>& entries) {
    const std::int64_t now_ms = unix_now_millis();
    std::vector<CacheEntry> cache(entries.size());
    std::vector<char> keep(entries.size(), 0);
    auto load_at = [&](std::size_t index) {
        const auto& entry = entries[index];
        if (entry.kind != KIND_FILE && entry.kind != KIND_EXECUTABLE &&
            entry.kind != KIND_SYMLINK) {
            return;
        }
        const auto info = stat_path(root / path_from_bytes(entry.path));
        if (!info)
            return;
        cache[index] = CacheEntry{entry.path, info->size, info->mtime_ns, info->inode, info->kind,
                                  info->executable, entry.target, true};
        keep[index] = 1;
    };
    if (entries.size() >= 256)
        parallel_for(entries.size(), load_at);
    else
        for (std::size_t i = 0; i < entries.size(); ++i)
            load_at(i);
    std::vector<CacheEntry> filtered;
    filtered.reserve(entries.size());
    for (std::size_t i = 0; i < entries.size(); ++i) {
        if (keep[i])
            filtered.push_back(std::move(cache[i]));
    }
    (void)save_cache(root, filtered, now_ms);
}

int materialize_tree(Store& store, const fs::path& root, const std::vector<FlatEntry>& old_entries,
                     const Id& new_root, Progress* progress) {
    const AttributeRules attributes = AttributeRules::load(root);
    auto checked_entries = flatten_tree_checked(store, new_root);
    if (!checked_entries) {
        error_prefix();
        std::cout << "checkout tree validation failed\n";
        return 1;
    }
    const auto& new_entries = *checked_entries;
    std::set<std::string> dirs;
    std::vector<WalkEntry> files;
    std::vector<FlatEntry> conflicts;
    for (const auto& entry : new_entries) {
        if (!valid_checkout_path(entry.path)) {
            error_prefix();
            std::cout << "checkout tree validation failed at: " << entry.path << "\n";
            return 1;
        }
        std::string dir_path;
        std::size_t start = 0;
        for (std::size_t i = 0; i < entry.path.size(); ++i) {
            if (entry.path[i] == '/') {
                dir_path.append(entry.path.substr(start, i - start));
                dirs.insert(dir_path);
                dir_path.push_back('/');
                start = i + 1;
            }
        }
        if (entry.kind == KIND_CONFLICT) {
            conflicts.push_back(entry);
        } else if (entry.kind == KIND_FILE || entry.kind == KIND_EXECUTABLE ||
                   entry.kind == KIND_SYMLINK) {
            files.push_back(WalkEntry{entry.path, entry.kind, entry.target});
        }
    }

    // Sidecar collision check.
    const auto suffixes = sidecar_suffixes();
    for (const auto& conflict : conflicts) {
        for (const auto& suffix : suffixes) {
            std::string full = conflict.path;
            full += suffix;
            if (find_flat(old_entries, full)) {
                error_prefix();
                std::cout << "conflict sidecar would overwrite a tracked path: " << full << "\n";
                return 1;
            }
        }
    }

    // Remove sidecars left by a previous materialization.
    for (const auto& entry : old_entries) {
        if (entry.kind == KIND_CONFLICT)
            delete_sidecars(root, entry.path);
    }

    if (!delete_stale(store, root, old_entries, new_entries)) {
        error_prefix();
        std::cout << "cannot remove files that are absent from the target tree\n";
        return 1;
    }

    std::set<std::string> ready_dirs;
    for (const auto& dir : dirs) {
        const std::size_t slash = dir.rfind('/');
        if (slash != std::string::npos && !ready_dirs.contains(dir.substr(0, slash))) {
            error_prefix();
            std::cout << "cannot create directory: " << dir << "\n";
            return 1;
        }
        const fs::path abs = root / path_from_bytes(dir);
        const auto info = stat_path(abs);
        if (info) {
            if (info->kind != 2) {
                error_prefix();
                std::cout << "cannot create directory: " << dir << "\n";
                return 1;
            }
        } else if (!ensure_directory(abs)) {
            error_prefix();
            std::cout << "cannot create directory: " << dir << "\n";
            return 1;
        }
        ready_dirs.insert(dir);
    }

    std::vector<char> needs_write(files.size(), 1);
    std::size_t old_index = 0;
    for (std::size_t i = 0; i < files.size(); ++i) {
        const auto& entry = files[i];
        while (old_index < old_entries.size() &&
               compare(bytes_of(old_entries[old_index].path), bytes_of(entry.path)) < 0) {
            ++old_index;
        }
        if (old_index < old_entries.size() &&
            compare(bytes_of(old_entries[old_index].path), bytes_of(entry.path)) == 0) {
            if (old_entries[old_index].kind == entry.kind &&
                std::memcmp(old_entries[old_index].target.data(), entry.target.data(), ID_LEN) ==
                    0) {
                needs_write[i] = 0;
            }
        }
    }

    CheckoutError error;
#if !defined(_WIN32)
    (void)process_umask();
#endif
    if (progress && (!files.empty() || !conflicts.empty()))
        progress->set_total(files.size() + conflicts.size());
    if (!files.empty()) {
        std::size_t workers = available_cpu_count();
        if (workers == 0)
            workers = 1;
        workers = std::min<std::size_t>(workers, files.size());
        workers = std::min<std::size_t>(workers, 4);
        bool prefetched = !store.has_promisor(root);
        if (!prefetched) {
            std::vector<Id> chunks;
            bool complete = true;
            for (std::size_t i = 0; i < files.size() && complete; ++i) {
                if (needs_write[i] &&
                    !collect_blob_chunks(store, files[i].target, chunks)) {
                    complete = false;
                }
            }
            if (complete)
                complete = store.prefetch_chunks(chunks);
            prefetched = complete;
        }
        if (workers > 1) {
            store.preload();
            // A serial checkout is only needed when promised chunks could not
            // be fetched up front and a write may refill packs underneath the
            // other readers.
            if (!prefetched)
                workers = 1;
        }
        std::atomic<std::size_t> next{0};
        std::atomic<bool> failed{false};
        std::mutex error_mutex;
        std::vector<std::thread> threads;
        threads.reserve(workers);
        for (std::size_t w = 0; w < workers; ++w) {
            threads.emplace_back([&]() {
                for (;;) {
                    const std::size_t index = next.fetch_add(1);
                    if (index >= files.size() || failed.load(std::memory_order_relaxed))
                        return;
                    if (!needs_write[index]) {
                        if (progress)
                            progress->advance();
                        continue;
                    }
                    const auto& entry = files[index];
                    CheckoutError local_error;
                    if (!write_entry(store, root, entry, &attributes, true, local_error)) {
                        std::lock_guard<std::mutex> lock(error_mutex);
                        if (!failed.exchange(true))
                            error = std::move(local_error);
                        return;
                    }
                    if (progress)
                        progress->advance();
                }
            });
        }
        for (auto& thread : threads)
            thread.join();
        if (failed.load()) {
            if (progress)
                progress->clear();
            error_prefix();
            std::cout << "checkout failed at: " << error.describe() << "\n";
            return 1;
        }
    }
    for (const auto& conflict : conflicts) {
        if (!materialize_conflict(store, root, conflict.path, conflict.target, &attributes,
                                  error)) {
            if (progress)
                progress->clear();
            error_prefix();
            std::cout << "checkout failed at: " << error.describe() << "\n";
            return 1;
        }
        if (progress)
            progress->advance();
    }

    save_checkout_cache(root, new_entries);
    if (progress)
        progress->finish();
    info_prefix();
    std::cout << "checked out " << files.size() << " files\n";
    return 0;
}

} // namespace

int snapshot_run(const fs::path& root) {
    Store store = Store::open_all(root);
    const int status = snapshot_run(root, store);
    return status;
}

int snapshot_run(const fs::path& root, Store& store) {
    auto tx = Txn::begin(root, store);
    if (!tx) {
        error_prefix();
        std::cout << "cannot load repository state\n";
        return 1;
    }

    const auto wc = working_copy_id(tx->view());
    std::optional<Commit> old_commit;
    std::optional<Id> old_tree;
    bool old_empty = false;
    bool have_wc = false;
    if (wc) {
        have_wc = true;
        auto body = tx->store().read_body(*wc, TYPE_COMMIT);
        if (!body) {
            error_prefix();
            std::cout << "missing working-copy commit\n";
            return 1;
        }
        auto decoded = decode_commit(bytes_of(*body));
        if (!decoded) {
            error_prefix();
            std::cout << "corrupt working-copy commit\n";
            return 1;
        }
        old_commit = std::move(*decoded);
        old_tree = old_commit->root_tree;
        if (old_commit->parents.size() == 1) {
            auto parent_body = tx->store().read_body(old_commit->parents.front(), TYPE_COMMIT);
            if (parent_body) {
                auto parent_commit = decode_commit(bytes_of(*parent_body));
                if (parent_commit)
                    old_empty = std::memcmp(parent_commit->root_tree.data(),
                                            old_commit->root_tree.data(), ID_LEN) == 0;
            }
        }
    }

    IgnoreRules rules = ignore_empty();
    ignore_load_root(rules, root);
    Cache cache = load_cache(root);
    build_cache_index(cache);
    const AttributeRules attributes = AttributeRules::load(root);
    const bool cache_valid = !attributes.changed_since(cache.written_ms);
    std::vector<CacheEntry> new_cache;
    new_cache.reserve(cache.entries.size() + 64);
    const std::int64_t now_ms = unix_now_millis();
    bool used_fast = false;
    bool fast_cache_dirty = false;
    std::optional<Id> fast_root;
    if (old_tree && cache_valid && attributes.empty() && rules.items.empty()) {
        FastSnapshotState fast;
        fast_root = fast_snapshot(*tx, root, *old_tree, rules, cache, now_ms, fast);
        if (fast.ok && fast_root) {
            used_fast = true;
            fast_cache_dirty = fast.cache_dirty;
            for (auto& update : fast.updates)
                cache.entries[update.index] = std::move(update.entry);
        }
    }
    BuildState state;
    if (!used_fast) {
        auto built = build_dir(*tx, root, "", old_tree, rules, attributes, cache_valid, cache,
                               new_cache, now_ms, state, 0);
        if (!state.failed && built) {
            fast_root = built;
        } else if (!state.failed) {
            fast_root = empty_tree_id(*tx);
        }
    }

    std::optional<Id> new_root;
    if (!state.failed && fast_root) {
        new_root = fast_root;
    } else if (!state.failed) {
        new_root = empty_tree_id(*tx);
    }
    if (!new_root || state.failed) {
        error_prefix();
        std::cout << "failed to build working-copy tree\n";
        return 1;
    }

    const bool unchanged = old_tree && std::memcmp(old_tree->data(), new_root->data(), ID_LEN) == 0;
    if (unchanged) {
        if (used_fast) {
            if (fast_cache_dirty)
                (void)save_cache(root, cache.entries, now_ms);
            return 0;
        }
        sort_cache(new_cache);
        if (!cache_equal(cache.entries, new_cache))
            (void)save_cache(root, new_cache, now_ms);
        return 0;
    }

    const Sig committer = identity_signature(root);
    Sig author = committer;
    std::vector<Id> parents;
    ChangeId change_id{};
    std::string message;
    if (old_commit) {
        if (!old_empty)
            author = old_commit->author;
        parents = old_commit->parents;
        change_id = old_commit->change_id;
        message = old_commit->message;
    } else {
        change_id = random_change_id();
    }

    std::vector<Rename> renames;
    if (old_commit)
        renames = old_commit->renames;
    // Rename detection only has work to do when the snapshot both removed and
    // added paths. Modified-only snapshots skip flattening both trees.
    if (old_tree && state.added_files > 0 && state.deleted_files > 0 &&
        std::memcmp(old_tree->data(), new_root->data(), ID_LEN) != 0) {
        auto detected = detect_renames(tx->store(), &*tx, old_tree, std::optional<Id>{*new_root},
                                       rename_similar_pct(root), 0);
        for (auto& rename : detected)
            renames.push_back(std::move(rename));
    }
    std::stable_sort(renames.begin(), renames.end(), [](const Rename& a, const Rename& b) {
        if (a.parent_index != b.parent_index)
            return a.parent_index < b.parent_index;
        return compare(bytes_of(a.to_path), bytes_of(b.to_path)) < 0;
    });

    Commit commit;
    commit.version = 1;
    commit.parents = parents;
    commit.root_tree = *new_root;
    commit.change_id = change_id;
    commit.author = author;
    commit.committer = committer;
    commit.message = message;
    commit.renames_state = RENAMES_RECORDED;
    commit.renames = std::move(renames);
    commit.extra = old_commit ? old_commit->extra : std::vector<KeyValue>{};
    const auto encoded = encode_commit(commit);
    const Id new_commit = tx->add_object(TYPE_COMMIT, encoded);

    if (have_wc) {
        remove_head(tx->view(), *wc);
        move_bookmarks(tx->view(), *wc, new_commit);
    }
    if (auto current = current_bookmark_name(root)) {
        if (find_bookmark(tx->view(), *current))
            set_bookmark_target(tx->view(), *current, new_commit);
    }
    set_workspace(tx->view(), new_commit);
    rebuild_heads(tx->view());

    const auto status = tx->finish("snapshot");
    if (!status)
        return 1;
    store.refresh(root);
    (void)mark_native(root, new_commit);

    if (used_fast) {
        if (fast_cache_dirty)
            (void)save_cache(root, cache.entries, now_ms);
    } else {
        sort_cache(new_cache);
        if (!cache_equal(cache.entries, new_cache))
            (void)save_cache(root, new_cache, now_ms);
    }
    return 0;
}

int checkout_materialize_commit(const fs::path& root, Store& store, std::optional<Id> old_root,
                                const Id& new_root, Progress* progress) {
    if (old_root && std::memcmp(old_root->data(), new_root.data(), ID_LEN) == 0)
        return 0;
    const auto old_entries = flatten_or_empty(store, old_root);
    return materialize_tree(store, root, old_entries, new_root, progress);
}

void clear_stat_cache(const fs::path& root) {
    (void)remove_file(working_copy_dir(root) / "stat-cache");
}

int checkout_materialize_optional(const fs::path& root, Store& store, std::optional<Id> old_root,
                                  std::optional<Id> new_root) {
    if (new_root)
        return checkout_materialize_commit(root, store, old_root, *new_root);
    const auto old_entries = flatten_or_empty(store, old_root);
    if (old_entries.empty()) {
        clear_stat_cache(root);
        return 0;
    }
    if (!delete_stale(store, root, old_entries, {})) {
        error_prefix();
        std::cout << "cannot remove files absent from the restored view\n";
        return 1;
    }
    clear_stat_cache(root);
    return 0;
}

std::optional<Id> create_working_copy_commit(Txn& tx, const Id& parent) {
    auto loaded = load_commit(tx.store(), parent);
    if (!loaded)
        return std::nullopt;
    Commit commit;
    commit.version = 1;
    commit.parents = {parent};
    commit.root_tree = loaded->commit.root_tree;
    commit.change_id = random_change_id();
    commit.author = identity_signature(tx.store().root());
    commit.committer = commit.author;
    commit.renames_state = RENAMES_RECORDED;
    return tx.add_object(TYPE_COMMIT, encode_commit(commit));
}

int checkout_run(const fs::path& root, std::string_view rev) {
    Store store = Store::open_all(root);
    const int snap = snapshot_run(root, store);
    if (snap != 0)
        return snap;

    auto view = current_view(root, store);
    if (!view) {
        error_prefix();
        std::cout << "no operation state; import a repository first\n";
        return 1;
    }

    const auto target = resolve_revision(store, *view, rev);
    if (!target) {
        error_prefix();
        std::cout << "unknown revision: " << rev << "\n";
        return 1;
    }
    bool bookmark_checkout = false;
    bool detach_bookmark = false;
    if (!rev.empty() && rev != "@") {
        bookmark_checkout = find_bookmark(*view, rev).has_value();
        detach_bookmark = !bookmark_checkout;
    }
    auto commit_body = store.read_body(*target, TYPE_COMMIT);
    if (!commit_body) {
        error_prefix();
        std::cout << "cannot read commit\n";
        return 1;
    }
    auto commit = decode_commit(bytes_of(*commit_body));
    if (!commit) {
        error_prefix();
        std::cout << "cannot read commit\n";
        return 1;
    }

    const auto wc = working_copy_id(*view);
    std::optional<Id> old_root;
    if (wc) {
        auto old_body = store.read_body(*wc, TYPE_COMMIT);
        if (old_body) {
            auto old_commit = decode_commit(bytes_of(*old_body));
            if (old_commit)
                old_root = old_commit->root_tree;
        }
    }

    Progress progress("checking out files");
    const int materialized =
        checkout_materialize_commit(root, store, old_root, commit->root_tree, &progress);
    if (materialized != 0)
        return materialized;
    progress.finish();

    if (!wc || std::memcmp(wc->data(), target->data(), ID_LEN) != 0) {
        bool already_empty_child = false;
        if (wc) {
            auto wc_loaded = load_commit(store, *wc);
            if (wc_loaded && wc_loaded->commit.parents.size() == 1 &&
                std::memcmp(wc_loaded->commit.parents.front().data(), target->data(), ID_LEN) ==
                    0 &&
                std::memcmp(wc_loaded->commit.root_tree.data(), commit->root_tree.data(), ID_LEN) ==
                    0 &&
                wc_loaded->commit.message.empty()) {
                already_empty_child = true;
            }
        }
        if (!already_empty_child) {
            auto tx = Txn::begin(root, store);
            if (!tx) {
                error_prefix();
                std::cout << "cannot load repository state\n";
                return 1;
            }
            if (wc)
                remove_head(tx->view(), *wc);
            auto child = create_working_copy_commit(*tx, *target);
            if (!child)
                return 1;
            set_workspace(tx->view(), *child);
            rebuild_heads(tx->view());
            const auto status = tx->finish("checkout");
            if (!status)
                return 1;
        }
    }
    if (bookmark_checkout)
        (void)set_current_bookmark(root, rev);
    else if (detach_bookmark)
        (void)clear_current_bookmark(root);
    return 0;
}

} // namespace vn
