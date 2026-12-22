//===- ZJITDialect.h - ZJIT HIR as an MLIR dialect --------------*- C++ -*-===//
//
// The dialect, its two types, and its ops (generated from ZJITOps.td).
//
//===----------------------------------------------------------------------===//

#ifndef ZJIT_DIALECT_H
#define ZJIT_DIALECT_H

#include "ZJIT/Lattice.h"
#include "mlir/Bytecode/BytecodeOpInterface.h"
#include "mlir/IR/BuiltinAttributes.h"
#include "mlir/IR/Dialect.h"
#include "mlir/IR/OpDefinition.h"
#include "mlir/IR/OpImplementation.h"
#include "mlir/IR/Types.h"

#include "ZJITDialect.h.inc"

namespace zjit {

namespace detail {
struct ValTypeStorage;
} // namespace detail

/// `!zjit.t<...>`: an element of ZJIT's type lattice. Because the lattice
/// element is the MLIR type, narrowing a value's type (as type inference does)
/// means changing the type of an SSA value in place.
class ValType
    : public mlir::Type::TypeBase<ValType, mlir::Type, detail::ValTypeStorage> {
public:
  using Base::Base;
  static constexpr llvm::StringLiteral name = "zjit.t";

  static ValType get(mlir::MLIRContext *context, Ty ty);
  Ty getTy() const;
};

/// `!zjit.state`: a frame state, produced only by `zjit.Snapshot`.
class StateType
    : public mlir::Type::TypeBase<StateType, mlir::Type, mlir::TypeStorage> {
public:
  using Base::Base;
  static constexpr llvm::StringLiteral name = "zjit.state";

  static StateType get(mlir::MLIRContext *context) {
    return Base::get(context);
  }
};

} // namespace zjit

#include "ZJITOpInterfaces.h.inc"

#define GET_OP_CLASSES
#include "ZJITOps.h.inc"

#endif // ZJIT_DIALECT_H
