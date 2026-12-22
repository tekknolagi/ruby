//===- zjit-opt.cpp - mlir-opt for the ZJIT dialect -----------------------===//
//
// Parses, verifies, transforms and prints ZJIT HIR in MLIR form.
//
//   zjit-opt --zjit-pipeline function.in.mlir
//   zjit-opt --zjit-canonicalize --zjit-fold-constants function.in.mlir
//
//===----------------------------------------------------------------------===//

#include "ZJIT/Passes.h"
#include "ZJIT/ZJITDialect.h"
#include "mlir/IR/DialectRegistry.h"
#include "mlir/Tools/mlir-opt/MlirOptMain.h"

int main(int argc, char **argv) {
  mlir::DialectRegistry registry;
  registry.insert<zjit::ZJITDialect>();
  zjit::registerPasses();
  return mlir::asMainReturnCode(
      mlir::MlirOptMain(argc, argv, "ZJIT HIR optimizer\n", registry));
}
