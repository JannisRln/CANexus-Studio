cmake_minimum_required(VERSION 3.20)
project(canexus_sdk_example C)
set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)
if(NOT DEFINED CX_GENERATED OR NOT DEFINED CX_OUTPUT)
  message(FATAL_ERROR "Run build.py to generate the descriptor and output path")
endif()
add_library(plugin SHARED examples/plugin.c)
target_include_directories(plugin PRIVATE include "${CX_GENERATED}")
if(MSVC)
  target_compile_options(plugin PRIVATE /W4)
else()
  target_compile_options(plugin PRIVATE -Wall -Wextra -Wpedantic)
endif()
set_target_properties(plugin PROPERTIES PREFIX "" OUTPUT_NAME "plugin"
  LIBRARY_OUTPUT_DIRECTORY "${CX_OUTPUT}"
  RUNTIME_OUTPUT_DIRECTORY "${CX_OUTPUT}")
foreach(config DEBUG RELEASE RELWITHDEBINFO MINSIZEREL)
  set_target_properties(plugin PROPERTIES
    LIBRARY_OUTPUT_DIRECTORY_${config} "${CX_OUTPUT}"
    RUNTIME_OUTPUT_DIRECTORY_${config} "${CX_OUTPUT}")
endforeach()
