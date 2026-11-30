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

set(BUILD_SHARED_LIBS OFF)

option(VN_STRIP_RELEASE
    "Strip symbols and debug information from Release binaries"
    ON)
option(VN_HARDEN
    "Enable cheap compiler hardening in Release (FORTIFY, stack protector, PIE)"
    OFF)
option(VN_STRICT "Treat compiler warnings as errors" OFF)
set(VN_DEPS_MIRROR "" CACHE STRING
    "Optional base URL for third-party source archives (same filenames as upstream)")

find_package(Threads REQUIRED)

##########################################################################
# OpenSSL: TLS 1.3, Ed25519, and cryptographic randomness for the native
# protocol. This remains a system dependency because building OpenSSL from
# source requires platform-specific toolchains (Perl/NASM on Windows) and is
# substantially slower than the rest of the build. Homebrew keeps OpenSSL
# keg-only on macOS, so try `brew` before the default search when the caller
# did not provide an explicit root.
##########################################################################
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
find_package(OpenSSL 3.0 REQUIRED)

##########################################################################
# Third-party C libraries.
#
# These are fetched from pinned release archives and verified by SHA256, so
# a build never picks up an arbitrary system version (zstd in particular
# changes compressed bytes between releases, which breaks pack-output
# reproducibility). Set VN_DEPS_MIRROR to an internal mirror, or point
# FETCHCONTENT_SOURCE_DIR_<NAME> at an unpacked source tree for offline
# builds.
##########################################################################
set(FETCHCONTENT_UPDATES_DISCONNECTED ON)

if(VN_DEPS_MIRROR)
    set(_vn_zstd_url "${VN_DEPS_MIRROR}/zstd-1.5.6.tar.gz")
    set(_vn_blake3_url "${VN_DEPS_MIRROR}/BLAKE3-1.5.5.tar.gz")
    set(_vn_zlib_url "${VN_DEPS_MIRROR}/zlib-1.3.1.tar.gz")
else()
    set(_vn_zstd_url
        "https://github.com/facebook/zstd/releases/download/v1.5.6/zstd-1.5.6.tar.gz")
    set(_vn_blake3_url
        "https://github.com/BLAKE3-team/BLAKE3/archive/refs/tags/1.5.5.tar.gz")
    set(_vn_zlib_url
        "https://github.com/madler/zlib/releases/download/v1.3.1/zlib-1.3.1.tar.gz")
endif()

set(ZSTD_BUILD_PROGRAMS OFF CACHE BOOL "" FORCE)
set(ZSTD_BUILD_CONTRIB OFF CACHE BOOL "" FORCE)
set(ZSTD_BUILD_TESTS OFF CACHE BOOL "" FORCE)
set(ZSTD_BUILD_SHARED OFF CACHE BOOL "" FORCE)
set(ZSTD_BUILD_STATIC ON CACHE BOOL "" FORCE)
set(ZSTD_LEGACY_SUPPORT OFF CACHE BOOL "" FORCE)
set(ZSTD_MULTITHREAD_SUPPORT OFF CACHE BOOL "" FORCE)
FetchContent_Declare(zstd
    URL "${_vn_zstd_url}"
    URL_HASH SHA256=8c29e06cf42aacc1eafc4077ae2ec6c6fcb96a626157e0593d5e82a34fd403c1
    DOWNLOAD_EXTRACT_TIMESTAMP TRUE
    SOURCE_SUBDIR build/cmake
)
FetchContent_MakeAvailable(zstd)
if(TARGET libzstd_static)
    set(VN_ZSTD_TARGET libzstd_static)
elseif(TARGET libzstd)
    set(VN_ZSTD_TARGET libzstd)
else()
    message(FATAL_ERROR "zstd: no static library target was created")
endif()

FetchContent_Declare(blake3
    URL "${_vn_blake3_url}"
    URL_HASH SHA256=6feba0750efc1a99a79fb9a495e2628b5cd1603e15f56a06b1d6cb13ac55c618
    DOWNLOAD_EXTRACT_TIMESTAMP TRUE
    SOURCE_SUBDIR c
)
FetchContent_MakeAvailable(blake3)
if(TARGET blake3 AND NOT TARGET BLAKE3::blake3)
    add_library(BLAKE3::blake3 ALIAS blake3)
endif()
if(NOT TARGET BLAKE3::blake3)
    message(FATAL_ERROR "BLAKE3: no library target was created")
endif()

set(ZLIB_BUILD_EXAMPLES OFF CACHE BOOL "" FORCE)
set(ZLIB_BUILD_TESTING OFF CACHE BOOL "" FORCE)
set(ZLIB_INSTALL OFF CACHE BOOL "" FORCE)
FetchContent_Declare(zlib
    URL "${_vn_zlib_url}"
    URL_HASH SHA256=9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23
    DOWNLOAD_EXTRACT_TIMESTAMP TRUE
)
FetchContent_MakeAvailable(zlib)
if(TARGET zlibstatic)
    set(VN_ZLIB_TARGET zlibstatic)
elseif(TARGET zlib)
    set(VN_ZLIB_TARGET zlib)
else()
    message(FATAL_ERROR "zlib: no static library target was created")
endif()

message(STATUS
    "veins dependencies: zstd 1.5.6, BLAKE3 1.5.5, zlib 1.3.1, "
    "OpenSSL ${OPENSSL_VERSION}")

set(VN_CORE_SOURCES
    src/core/common.cpp
    src/object/object.cpp
    src/store/store.cpp
    src/store/oplog.cpp
    src/worktree/worktree.cpp
    src/worktree/attributes.cpp
    src/worktree/pathspec.cpp
    src/worktree/remove.cpp
    src/worktree/exclude.cpp
    src/worktree/clean.cpp
    src/worktree/attr.cpp
    src/refs/bookmark.cpp
    src/refs/tag.cpp
    src/merge/merge.cpp
    src/cli/cli.cpp
    src/cli/net_commands.cpp
    src/crypto/crypto.cpp
    src/net/net.cpp
    src/protocol/wire.cpp
    src/protocol/protocol.cpp
    src/protocol/promisor.cpp
    src/auth/auth.cpp
    src/server/server.cpp
    src/git/git_object.cpp
    src/git/git.cpp
    src/config/cfg.cpp
)

check_cxx_compiler_flag(-Wconversion VN_HAS_WCONVERSION)
set(VN_VERSION "${PROJECT_VERSION}" CACHE STRING "veins version")

function(vn_configure_target target)
    target_include_directories(${target} PRIVATE src)
    target_link_libraries(${target} PRIVATE
        BLAKE3::blake3
        ${VN_ZSTD_TARGET}
        ${VN_ZLIB_TARGET}
        OpenSSL::SSL
        OpenSSL::Crypto
        Threads::Threads
    )
    if(WIN32)
        target_link_libraries(${target} PRIVATE bcrypt ws2_32 crypt32)
    endif()

    if(MSVC)
        target_compile_options(${target} PRIVATE /W4 /permissive- /EHsc /Zc:__cplusplus)
        target_compile_options(${target} PRIVATE $<$<CONFIG:Release>:/Brepro>)
        target_compile_definitions(${target} PRIVATE
            _CRT_SECURE_NO_WARNINGS NOMINMAX WIN32_LEAN_AND_MEAN
        )
        if(VN_STRICT)
            target_compile_options(${target} PRIVATE /WX)
        endif()
    else()
        target_compile_options(${target} PRIVATE -Wall -Wextra -Wpedantic)
        if(VN_HAS_WCONVERSION)
            target_compile_options(${target} PRIVATE -Wconversion -Wsign-conversion)
        endif()
        # Keep floating-point contraction off: pack delta selection compares
        # ratios, and identical inputs must choose identical bases on every
        # compiler/architecture.
        target_compile_options(${target} PRIVATE -ffp-contract=off)
        target_compile_options(${target} PRIVATE
            $<$<CONFIG:Release>:-g0>
            $<$<CONFIG:Release>:-ffile-prefix-map=${CMAKE_SOURCE_DIR}=.>
        )
        if(VN_STRIP_RELEASE)
            target_link_options(${target} PRIVATE $<$<CONFIG:Release>:-s>)
        endif()
        # Linking the C++ runtime statically avoids loading libstdc++/libgcc
        # at startup. For short-lived commands that is a measurable share of
        # total wall time on every invocation.
        if(UNIX AND NOT APPLE)
            target_link_options(${target} PRIVATE -static-libstdc++ -static-libgcc)
        endif()
        if(VN_HARDEN)
            target_compile_options(${target} PRIVATE
                $<$<CONFIG:Release>:-fstack-protector-strong>
                $<$<CONFIG:Release>:-U_FORTIFY_SOURCE>
                $<$<CONFIG:Release>:-D_FORTIFY_SOURCE=3>
                $<$<CONFIG:Release>:-fPIE>
            )
            target_link_options(${target} PRIVATE $<$<CONFIG:Release>:-pie>)
        endif()
        if(VN_STRICT)
            target_compile_options(${target} PRIVATE -Werror)
        endif()
        target_compile_options(${target} PRIVATE $<$<CONFIG:Debug>:-D_GLIBCXX_ASSERTIONS>)
    endif()
endfunction()

add_library(vn_core STATIC ${VN_CORE_SOURCES})
vn_configure_target(vn_core)

set(VN_GENERATED_DIR "${CMAKE_CURRENT_BINARY_DIR}/generated")

add_executable(vn-bootstrap src/main.cpp src/version/version_bootstrap.cpp)
vn_configure_target(vn-bootstrap)
target_link_libraries(vn-bootstrap PRIVATE vn_core)
target_compile_definitions(vn-bootstrap PRIVATE VN_VERSION="${VN_VERSION}")
set_target_properties(vn-bootstrap PROPERTIES
    EXCLUDE_FROM_ALL TRUE
    RUNTIME_OUTPUT_DIRECTORY "${CMAKE_CURRENT_BINARY_DIR}/bootstrap"
    OUTPUT_NAME "vn-bootstrap"
)

add_custom_target(vn-commit
    COMMAND ${CMAKE_COMMAND}
        "-DVN_BOOTSTRAP=$<TARGET_FILE:vn-bootstrap>"
        "-DVN_SOURCE_DIR=${CMAKE_CURRENT_SOURCE_DIR}"
        "-DVN_OUTPUT_DIR=${VN_GENERATED_DIR}/$<CONFIG>"
        -P "${CMAKE_CURRENT_SOURCE_DIR}/cmake/generate_vn_commit.cmake"
    DEPENDS vn-bootstrap
    COMMENT "Generating vn revision header"
    VERBATIM
)

add_library(vn_version STATIC src/version/version.cpp)
vn_configure_target(vn_version)
target_include_directories(vn_version PRIVATE "${VN_GENERATED_DIR}/$<CONFIG>")
target_compile_definitions(vn_version PRIVATE VN_VERSION="${VN_VERSION}")
add_dependencies(vn_version vn-commit)

add_executable(vn src/main.cpp)
vn_configure_target(vn)
target_link_libraries(vn PRIVATE vn_core vn_version)

set_target_properties(vn PROPERTIES
    RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}"
    OUTPUT_NAME "vn"
)

include(CTest)
if(BUILD_TESTING)
    add_executable(vn-unit-tests
        tests/unit/main.cpp
        tests/unit/core_tests.cpp
        tests/unit/object_tests.cpp
        tests/unit/store_tests.cpp
        tests/unit/worktree_tests.cpp
        tests/unit/protocol_tests.cpp
    )
    vn_configure_target(vn-unit-tests)
    target_include_directories(vn-unit-tests PRIVATE tests)
    target_link_libraries(vn-unit-tests PRIVATE vn_core vn_version)
    add_test(NAME vn-unit-tests COMMAND vn-unit-tests)
    set(VN_UNIT_SUITES core object store worktree protocol)
    foreach(suite IN LISTS VN_UNIT_SUITES)
        add_test(
            NAME "vn-unit-${suite}"
            COMMAND vn-unit-tests --suite "unit-${suite}"
        )
    endforeach()

    add_executable(vn-integration-tests
        tests/integration/main.cpp
        tests/integration/support.cpp
        tests/integration/core_tests.cpp
        tests/integration/worktree_tests.cpp
        tests/integration/history_tests.cpp
        tests/integration/refs_tests.cpp
        tests/integration/config_tests.cpp
        tests/integration/merge_tests.cpp
        tests/integration/rebase_tests.cpp
        tests/integration/git_tests.cpp
        tests/integration/protocol_tests.cpp
        tests/integration/errors_tests.cpp
    )
    vn_configure_target(vn-integration-tests)
    target_include_directories(vn-integration-tests PRIVATE tests)
    target_link_libraries(vn-integration-tests PRIVATE vn_core vn_version)

    add_test(NAME vn-self-test COMMAND vn self-test)

    set(VN_INTEGRATION_SUITES
        core worktree history refs config merge rebase git protocol errors
    )
    foreach(suite IN LISTS VN_INTEGRATION_SUITES)
        add_test(
            NAME "vn-integration-${suite}"
            COMMAND vn-integration-tests --suite ${suite}
        )
        set_tests_properties("vn-integration-${suite}" PROPERTIES TIMEOUT 180)
    endforeach()
endif()

install(TARGETS vn RUNTIME DESTINATION bin)
