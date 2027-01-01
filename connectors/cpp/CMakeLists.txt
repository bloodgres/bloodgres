cmake_minimum_required(VERSION 3.20)
project(bloodgres_cpp VERSION 0.6.2 LANGUAGES CXX)

if(NOT DEFINED BLOODGRES_LIB_DIR OR BLOODGRES_LIB_DIR STREQUAL "")
  if(DEFINED ENV{BLOODGRES_LIB_DIR} AND NOT "$ENV{BLOODGRES_LIB_DIR}" STREQUAL "")
    set(BLOODGRES_LIB_DIR "$ENV{BLOODGRES_LIB_DIR}" CACHE PATH "Directory containing libbloodgres.a")
  else()
    set(BLOODGRES_LIB_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../../blood/target" CACHE PATH "Directory containing libbloodgres.a")
  endif()
endif()

set(BLOODGRES_INCLUDE_DIR "${BLOODGRES_LIB_DIR}/include" CACHE PATH "Directory containing bloodgres.h")

find_library(BLOODGRES_STATIC_LIB
  # On Windows the library is a DLL, and bloodgres.dll.lib what to link for it.
  NAMES libbloodgres.a bloodgres.dll.lib bloodgres.lib bloodgres
  PATHS "${BLOODGRES_LIB_DIR}"
  NO_DEFAULT_PATH
  REQUIRED
)

find_path(BLOODGRES_HEADER_DIR
  NAMES bloodgres.h
  PATHS "${BLOODGRES_INCLUDE_DIR}"
  NO_DEFAULT_PATH
  REQUIRED
)

find_package(Threads REQUIRED)

add_library(bloodgres_cpp INTERFACE)
add_library(bloodgres::cpp ALIAS bloodgres_cpp)

target_compile_features(bloodgres_cpp INTERFACE cxx_std_20)
target_include_directories(bloodgres_cpp INTERFACE
  $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}>
  $<BUILD_INTERFACE:${BLOODGRES_HEADER_DIR}>
)
target_link_libraries(bloodgres_cpp INTERFACE
  "${BLOODGRES_STATIC_LIB}"
  Threads::Threads
)
if(UNIX AND NOT APPLE)
  target_link_libraries(bloodgres_cpp INTERFACE dl m)
elseif(APPLE)
  target_link_libraries(bloodgres_cpp INTERFACE m)
endif()

option(BLOODGRES_CPP_BUILD_EXAMPLES "Build C++20 connector example" ON)
if(BLOODGRES_CPP_BUILD_EXAMPLES)
  add_executable(bloodgres_cpp_example example.cpp)
  target_link_libraries(bloodgres_cpp_example PRIVATE bloodgres::cpp)
  if(CMAKE_CXX_COMPILER_ID MATCHES "GNU|Clang")
    target_compile_options(bloodgres_cpp_example PRIVATE -Wall -Wextra -Werror)
  endif()

  include(CTest)
  if(BUILD_TESTING)
    add_test(NAME bloodgres_cpp_example COMMAND bloodgres_cpp_example)
    if(WIN32)
      # bloodgres.dll is next to bloodgres.dll.lib.
      set_tests_properties(bloodgres_cpp_example PROPERTIES
        ENVIRONMENT_MODIFICATION "PATH=path_list_prepend:${BLOODGRES_LIB_DIR}")
    endif()
  endif()
endif()
