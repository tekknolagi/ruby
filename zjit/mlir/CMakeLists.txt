cmake_minimum_required(VERSION 3.20)
project(zjit-mlir LANGUAGES CXX C)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

find_package(MLIR REQUIRED CONFIG)
message(STATUS "Using MLIRConfig.cmake in: ${MLIR_DIR}")

list(APPEND CMAKE_MODULE_PATH "${MLIR_CMAKE_DIR}" "${LLVM_CMAKE_DIR}")
include(TableGen)
include(AddLLVM)
include(AddMLIR)
include(HandleLLVMOptions)

include_directories(SYSTEM ${LLVM_INCLUDE_DIRS} ${MLIR_INCLUDE_DIRS})
include_directories(${PROJECT_SOURCE_DIR}/include ${PROJECT_BINARY_DIR})
add_definitions(${LLVM_DEFINITIONS})

# The type and effect lattices are generated from the same files ZJIT's Rust
# code includes, so the bit assignments cannot drift apart.
find_program(RUBY_EXECUTABLE ruby REQUIRED)
set(ZJIT_SRC ${PROJECT_SOURCE_DIR}/../src)
add_custom_command(
  OUTPUT ${PROJECT_BINARY_DIR}/ZJITLattice.inc
  COMMAND ${RUBY_EXECUTABLE} ${PROJECT_SOURCE_DIR}/gen_lattice.rb
          ${ZJIT_SRC}/hir_type/hir_type.inc.rs
          ${ZJIT_SRC}/hir_effect/hir_effect.inc.rs
          > ${PROJECT_BINARY_DIR}/ZJITLattice.inc
  DEPENDS ${PROJECT_SOURCE_DIR}/gen_lattice.rb
          ${ZJIT_SRC}/hir_type/hir_type.inc.rs
          ${ZJIT_SRC}/hir_effect/hir_effect.inc.rs
  VERBATIM)
add_custom_target(ZJITLatticeGen DEPENDS ${PROJECT_BINARY_DIR}/ZJITLattice.inc)

set(LLVM_TARGET_DEFINITIONS include/ZJIT/ZJITOps.td)
mlir_tablegen(ZJITOps.h.inc -gen-op-decls)
mlir_tablegen(ZJITOps.cpp.inc -gen-op-defs)
mlir_tablegen(ZJITDialect.h.inc -gen-dialect-decls -dialect=zjit)
mlir_tablegen(ZJITDialect.cpp.inc -gen-dialect-defs -dialect=zjit)
mlir_tablegen(ZJITOpInterfaces.h.inc -gen-op-interface-decls)
mlir_tablegen(ZJITOpInterfaces.cpp.inc -gen-op-interface-defs)
add_public_tablegen_target(ZJITIncGen)

set(ZJIT_MLIR_SOURCES
  lib/Lattice.cpp
  lib/Runtime.cpp
  lib/ZJITDialect.cpp
  lib/Utils.cpp
  lib/InferTypes.cpp
  lib/Passes.cpp
  lib/FoldConstants.cpp)

add_llvm_executable(zjit-opt tools/zjit-opt.cpp ${ZJIT_MLIR_SOURCES})
add_dependencies(zjit-opt ZJITIncGen ZJITLatticeGen)
llvm_update_compile_flags(zjit-opt)
target_link_libraries(zjit-opt PRIVATE MLIR LLVM)

# The same passes as a shared library that ZJIT loads with --zjit-mlir.
add_library(zjit-mlir SHARED lib/InProcess.cpp lib/Codegen.cpp ${ZJIT_MLIR_SOURCES})
add_dependencies(zjit-mlir ZJITIncGen ZJITLatticeGen)
llvm_update_compile_flags(zjit-mlir)
target_link_libraries(zjit-mlir PRIVATE MLIR LLVM)
