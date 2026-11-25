# CMake toolchain for the C that `cargo check --target x86_64-unknown-linux-gnu` builds from a
# machine that isn't x86-64 Linux (every gate, PLAN.md §4). The cmake crate behind zydis reads
# CMAKE_TOOLCHAIN_FILE_x86_64_unknown_linux_gnu, which `.cargo/config.toml` sets for that target
# only. On x86-64 Linux itself the build is native and this file changes nothing.
if(CMAKE_HOST_SYSTEM_NAME STREQUAL "Linux" AND CMAKE_HOST_SYSTEM_PROCESSOR STREQUAL "x86_64")
  return()
endif()

set(CMAKE_SYSTEM_NAME Linux)
set(CMAKE_SYSTEM_PROCESSOR x86_64)

# The compiler the cc crate picks for this target: its CC_<target> or TARGET_CC override, else the
# GNU-prefixed `x86_64-linux-gnu-gcc` it looks for on PATH. (Given a toolchain file, the cmake
# crate leaves the compiler to it.)
foreach(variable CC_x86_64-unknown-linux-gnu CC_x86_64_unknown_linux_gnu TARGET_CC)
  if(DEFINED ENV{${variable}})
    separate_arguments(CMAKE_C_COMPILER UNIX_COMMAND "$ENV{${variable}}")
    break()
  endif()
endforeach()
if(NOT CMAKE_C_COMPILER)
  set(CMAKE_C_COMPILER x86_64-linux-gnu-gcc)
endif()

# The check compiles for the target and links nothing, so testing the compiler must not need a
# cross linker or a sysroot to link against: a compiler is enough.
set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
