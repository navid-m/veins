# Compute the revision embedded in the vn binary. The bootstrap vn executable
# is preferred because it reports the current veins working-copy revision and
# works wherever the source tree is a veins checkout. Git is the fallback for
# git-based checkouts and source archives.

set(_commit "")

if(EXISTS "${VN_BOOTSTRAP}")
    execute_process(
        COMMAND "${VN_BOOTSTRAP}" hash -short
        WORKING_DIRECTORY "${VN_SOURCE_DIR}"
        OUTPUT_VARIABLE _output
        OUTPUT_STRIP_TRAILING_WHITESPACE
        ERROR_QUIET
        RESULT_VARIABLE _result
        TIMEOUT 120
    )
    if(_result EQUAL 0)
        string(STRIP "${_output}" _output)
        string(REPLACE "\r" "" _output "${_output}")
        if(_output MATCHES "^[0-9a-fA-F]+$")
            set(_commit "${_output}")
        endif()
    endif()
endif()

if(NOT _commit)
    execute_process(
        COMMAND git rev-parse --short=12 HEAD
        WORKING_DIRECTORY "${VN_SOURCE_DIR}"
        OUTPUT_VARIABLE _output
        OUTPUT_STRIP_TRAILING_WHITESPACE
        ERROR_QUIET
        RESULT_VARIABLE _result
    )
    if(_result EQUAL 0)
        string(STRIP "${_output}" _output)
        string(REPLACE "\r" "" _output "${_output}")
        if(_output MATCHES "^[0-9a-fA-F]+$")
            set(_commit "${_output}")
        endif()
    endif()
endif()

file(MAKE_DIRECTORY "${VN_OUTPUT_DIR}")
set(_header "// Generated at build time. Do not edit.\n")
string(APPEND _header "#define VN_COMMIT \"${_commit}\"\n")

set(_write TRUE)
if(EXISTS "${VN_OUTPUT_DIR}/vn_commit.h")
    file(READ "${VN_OUTPUT_DIR}/vn_commit.h" _existing)
    if(_existing STREQUAL _header)
        set(_write FALSE)
    endif()
endif()
if(_write)
    file(WRITE "${VN_OUTPUT_DIR}/vn_commit.h" "${_header}")
endif()
