cmake_minimum_required(VERSION 3.25)

project(veins_cpp
    VERSION 0.0.1
    DESCRIPTION "C++ implementation of the veins version control system"
    LANGUAGES C CXX
)

set(CMAKE_CXX_STANDARD 23)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)

if(NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
    set(CMAKE_BUILD_TYPE Release CACHE STRING "Build type" FORCE)
endif()

include(FetchContent)
include(CheckCXXCompilerFlag)

# Prefer static archives for fetched dependencies (BLAKE3, zstd fallback).
set(BUILD_SHARED_LIBS OFF)

find_package(Threads REQUIRED)

# ---------------------------------------------------------------------------
# OpenSSL: TLS 1.3, Ed25519, and cryptographic randomness for the native
# protocol. Homebrew keeps OpenSSL keg-only on macOS, so try `brew` before the
# default search when the caller did not provide an explicit root.
# ---------------------------------------------------------------------------
if(APPLE AND NOT OPENSSL_ROOT_DIR AND NOT DEFINED ENV{OPENSSL_ROOT_DIR})
    find_program(VN_BREW_EXECUTABLE brew)
    if(VN_BREW_EXECUTABLE)
        foreach(_formula openssl@3 openssl)
            execute_process(
                COMMAND "${VN_BREW_EXECUTABLE}" --prefix "${_formula}"
                OUTPUT_VARIABLE _prefix
                OUTPUT_STRIP_TRAILING_WHITESPACE
                ERROR_QUIET
            )
            if(_prefix AND EXISTS "${_prefix}/include/openssl")
                set(OPENSSL_ROOT_DIR "${_prefix}")
                break()
            endif()
        endforeach()
    endif()
endif()
find_package(OpenSSL REQUIRED)
find_package(ZLIB REQUIRED)

# ---------------------------------------------------------------------------
# zstd: prefer an installed package, otherwise a system library, otherwise
# fetch a pinned release.
# ---------------------------------------------------------------------------
find_package(zstd CONFIG QUIET)
if(TARGET zstd::libzstd_static)
    set(VN_ZSTD_TARGET zstd::libzstd_static)
elseif(TARGET libzstd_static)
    set(VN_ZSTD_TARGET libzstd_static)
else()
    # Ubuntu/Debian's libzstd-dev ships zstd.h and libzstd.{a,so} but no CMake
    # config. Never pass "libzstd" to the linker: -llibzstd looks for
    # liblibzstd.*. Naming the archive explicitly prefers libzstd.a, which is
    # the equivalent of linking with -l:libzstd.a.
    find_library(VN_ZSTD_LIBRARY NAMES libzstd.a zstd)
    if(VN_ZSTD_LIBRARY)
        find_path(VN_ZSTD_INCLUDE_DIR NAMES zstd.h)
        add_library(vn_zstd UNKNOWN IMPORTED)
        set_target_properties(vn_zstd PROPERTIES
            IMPORTED_LOCATION "${VN_ZSTD_LIBRARY}"
        )
        if(VN_ZSTD_INCLUDE_DIR)
            set_target_properties(vn_zstd PROPERTIES
                INTERFACE_INCLUDE_DIRECTORIES "${VN_ZSTD_INCLUDE_DIR}"
            )
        endif()
        set(VN_ZSTD_TARGET vn_zstd)
    elseif(TARGET zstd::libzstd_shared)
        set(VN_ZSTD_TARGET zstd::libzstd_shared)
    elseif(TARGET libzstd)
        set(VN_ZSTD_TARGET libzstd)
    endif()
endif()

if(NOT VN_ZSTD_TARGET)
    set(ZSTD_BUILD_PROGRAMS OFF CACHE BOOL "" FORCE)
    set(ZSTD_BUILD_CONTRIB OFF CACHE BOOL "" FORCE)
    set(ZSTD_BUILD_TESTS OFF CACHE BOOL "" FORCE)
    set(ZSTD_BUILD_SHARED OFF CACHE BOOL "" FORCE)
    set(ZSTD_BUILD_STATIC ON CACHE BOOL "" FORCE)
    set(ZSTD_LEGACY_SUPPORT OFF CACHE BOOL "" FORCE)
    set(ZSTD_MULTITHREAD_SUPPORT OFF CACHE BOOL "" FORCE)
    FetchContent_Declare(
        zstd
        GIT_REPOSITORY https://github.com/facebook/zstd.git
        GIT_TAG v1.5.6
        GIT_SHALLOW TRUE
    )
    FetchContent_MakeAvailable(zstd)
    if(TARGET libzstd_static)
        set(VN_ZSTD_TARGET libzstd_static)
    else()
        set(VN_ZSTD_TARGET libzstd)
    endif()
endif()

# ---------------------------------------------------------------------------
# BLAKE3: use an installed config when present, otherwise fetch the C sources.
# ---------------------------------------------------------------------------
find_package(blake3 CONFIG QUIET)
if(TARGET blake3 AND NOT TARGET BLAKE3::blake3)
    add_library(BLAKE3::blake3 ALIAS blake3)
endif()
if(NOT TARGET BLAKE3::blake3)
    FetchContent_Declare(
        blake3
        GIT_REPOSITORY https://github.com/BLAKE3-team/BLAKE3.git
        GIT_TAG 1.5.5
        GIT_SHALLOW TRUE
        SOURCE_SUBDIR c
    )
    FetchContent_MakeAvailable(blake3)
endif()

add_executable(vn
    src/main.cpp
    src/common.cpp
    src/object.cpp
    src/store.cpp
    src/worktree.cpp
    src/pathspec.cpp
    src/bookmark.cpp
    src/remove.cpp
    src/exclude.cpp
    src/oplog.cpp
    src/merge.cpp
    src/cli.cpp
    src/crypto.cpp
    src/net.cpp
    src/wire.cpp
    src/protocol.cpp
    src/auth.cpp
    src/server.cpp
    src/promisor.cpp
    src/net_commands.cpp
    src/git_object.cpp
    src/git.cpp
    src/tag.cpp
    src/cfg.cpp
)

target_include_directories(vn PRIVATE src)
target_link_libraries(vn PRIVATE
    BLAKE3::blake3
    ${VN_ZSTD_TARGET}
    OpenSSL::SSL
    OpenSSL::Crypto
    ZLIB::ZLIB
    Threads::Threads
)
if(WIN32)
    target_link_libraries(vn PRIVATE bcrypt ws2_32 crypt32)
endif()
target_compile_definitions(vn PRIVATE VN_VERSION="0.0.1")

if(MSVC)
    target_compile_options(vn PRIVATE /W4 /permissive- /EHsc /Zc:__cplusplus)
    target_compile_definitions(vn PRIVATE _CRT_SECURE_NO_WARNINGS NOMINMAX WIN32_LEAN_AND_MEAN)
else()
    target_compile_options(vn PRIVATE -Wall -Wextra -Wpedantic)
    check_cxx_compiler_flag(-Wconversion VN_HAS_WCONVERSION)
    if(VN_HAS_WCONVERSION)
        target_compile_options(vn PRIVATE -Wconversion -Wsign-conversion)
    endif()
endif()

set_target_properties(vn PROPERTIES
    RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}"
    OUTPUT_NAME "vn"
)

enable_testing()
add_test(NAME vn-self-test COMMAND vn self-test)

install(TARGETS vn RUNTIME DESTINATION bin)
