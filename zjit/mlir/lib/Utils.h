//===- Utils.h - Helpers shared by the pass ports ---------------*- C++ -*-===//

#ifndef ZJIT_LIB_UTILS_H
#define ZJIT_LIB_UTILS_H

#include "ZJIT/Runtime.h"
#include "ZJIT/ZJITDialect.h"
#include "mlir/IR/Builders.h"
#include <vector>

namespace zjit {

/// `Function::type_of`. The type lives on the SSA value itself.
inline Ty typeOf(mlir::Value value) {
  return llvm::cast<ValType>(value.getType()).getTy();
}
inline bool hasValType(mlir::Value value) {
  return llvm::isa<ValType>(value.getType());
}
inline void setType(mlir::Value value, Ty ty) {
  value.setType(ValType::get(value.getContext(), ty));
}

/// `Insn::effects_of`.
Effect effectsOf(mlir::Operation *op);

/// `Function::reverse_post_order`, visiting successors in the same order so
/// that both implementations number blocks identically.
std::vector<mlir::Block *> reversePostOrder(FuncOp func);

/// `Function::chase_insn`: look through guards and RefineType to the value
/// they wrap. Only good for identity comparisons, since it drops type info.
mlir::Value chase(mlir::Value value);

/// A `BranchEdge`: one successor of a Jump/CondBranch* together with the
/// block arguments passed along it.
struct Edge {
  mlir::Operation *terminator;
  unsigned successorIndex;

  mlir::Block *target() const {
    return terminator->getSuccessor(successorIndex);
  }
  /// Index of the first argument among the terminator's operands.
  unsigned argStart() const;
  unsigned numArgs() const;
  mlir::Value arg(unsigned i) const {
    return terminator->getOperand(argStart() + i);
  }
  std::vector<mlir::Value> args() const;
  void eraseArg(unsigned i) const;
};

/// The edges of `block`'s terminator that can carry arguments. Entries has
/// successors but no edges in this sense.
llvm::SmallVector<Edge, 2> outgoingEdges(mlir::Block *block);

/// What ZJIT needs to know about a run of the passes on a function it handed
/// over, beyond the resulting IR (see InProcess.h). Values go by the id of the
/// HIR instruction that defines them.
struct InProcessState {
  /// Position of each block in the input, and instruction id of each block
  /// parameter. The passes never create blocks or parameters, so a pointer
  /// recorded here cannot later come to mean something else.
  llvm::DenseMap<mlir::Block *, unsigned> blocks;
  llvm::DenseMap<mlir::Value, int64_t> params;
  /// Number of ops created by the passes so far. They get `id` -1, -2, ...
  unsigned numNewOps = 0;
  /// (replaced value, value that took its place), in order. ZJIT has data
  /// keyed by the replaced values, such as profiles.
  std::vector<std::pair<int64_t, int64_t>> replacements;

  int64_t idOf(mlir::Value value) const;
  int64_t idOf(mlir::Operation *op) const;
};

/// Set while the passes run inside ZJIT.
extern InProcessState *inProcess;

/// `Function::make_equal_to`, minus erasing `from`'s definition.
void replaceAllUses(mlir::Value from, mlir::Value to);

/// Create an op by name. Attribute order does not matter; MLIR sorts them.
mlir::Operation *createOp(mlir::OpBuilder &builder, mlir::Location loc,
                          llvm::StringRef name,
                          llvm::ArrayRef<mlir::Value> operands,
                          llvm::ArrayRef<mlir::Type> resultTypes = {},
                          llvm::ArrayRef<mlir::NamedAttribute> attrs = {},
                          llvm::ArrayRef<mlir::Block *> successors = {});

/// Create a `zjit.Const` of the given `Const` variant and bit pattern, typed
/// `ty`.
mlir::Value createConst(mlir::OpBuilder &builder, mlir::Location loc,
                        llvm::StringRef kind, uint64_t value, Ty ty);

/// Create a Jump along `edge`.
mlir::Operation *createJump(mlir::OpBuilder &builder, mlir::Location loc,
                            Edge edge);

} // namespace zjit

#endif // ZJIT_LIB_UTILS_H
