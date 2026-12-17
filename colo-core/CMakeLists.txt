cmake_minimum_required(VERSION 3.24)
project(colo_core VERSION 0.1.0 LANGUAGES C)

set(CMAKE_C_STANDARD 23)
set(CMAKE_C_STANDARD_REQUIRED ON)

find_package(PkgConfig REQUIRED)
pkg_check_modules(GLIB REQUIRED IMPORTED_TARGET glib-2.0)
pkg_check_modules(SQLITE REQUIRED IMPORTED_TARGET sqlite3)
pkg_check_modules(JSONGLIB REQUIRED IMPORTED_TARGET json-glib-1.0)
pkg_check_modules(CURL REQUIRED IMPORTED_TARGET libcurl)
pkg_check_modules(LUAJIT REQUIRED IMPORTED_TARGET luajit)

add_library(colo_core STATIC
    src/protocol.c
    src/workspace.c
    src/snapshot.c
    src/session.c
    src/config.c
    src/prompt.c
    src/profile.c
    src/gladius.c
    src/llm.c
    src/mcp.c
    src/lua_pack.c
    src/tools.c
    src/agent.c
    src/models_db.c
    src/trine-fs.c
    src/trine-hashline.c
    src/trine-snapshot.c
    src/trine-exec.c
    src/trine-transcript.c
    src/trine-mcp.c
    src/trine-llm.c
    src/trine-llm-anthropic.c
    src/trine-agent.c
)

target_include_directories(colo_core PUBLIC include)
target_link_libraries(colo_core PUBLIC PkgConfig::GLIB PkgConfig::SQLITE PkgConfig::JSONGLIB
    PkgConfig::CURL PkgConfig::LUAJIT)

if(CMAKE_C_COMPILER_ID MATCHES "GNU|Clang")
    target_compile_options(colo_core PRIVATE -Wall -Wextra)
endif()
