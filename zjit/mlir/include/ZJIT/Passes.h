//===- Passes.h - Ports of ZJIT's HIR optimization passes -------*- C++ -*-===//
//
// Each function here is a port of the `Function` method of the same name in
// zjit/src/hir.rs, operating on a `zjit.func`. The ports follow the Rust code
// closely enough that, given the same input, they are expected to produce the
// same IR; test/differential.rb checks that against ZJIT's own output.
//
// Not ported: `type_specialize`, `inline_methods` and
// `convert_no_profile_sends`, which read profiles and method tables from the
// live VM.
//
//===----------------------------------------------------------------------===//

#ifndef ZJIT_PASSES_H
#define ZJIT_PASSES_H

#include "ZJIT/Runtime.h"
#include "ZJIT/ZJITDialect.h"

namespace zjit {

/// Flow-sensitive type inference. Resets every value's type to Empty and
/// recomputes types to a fixpoint, following only branches that the types
/// say can be taken.
void inferTypes(FuncOp func, const Runtime &rt);

void removeTrivialBlockParams(FuncOp func, const Runtime &rt);
void optimizeLoadStore(FuncOp func, const Runtime &rt);
void canonicalize(FuncOp func, const Runtime &rt);
/// Returns failure (after emitting a diagnostic) if a fold would have to
/// inspect a Ruby object in the live VM, which this tool cannot do.
mlir::LogicalResult foldConstants(FuncOp func, const Runtime &rt);
void cleanCFG(FuncOp func, const Runtime &rt);
void removeRedundantPatchPoints(FuncOp func);
void removeDuplicateCheckInterrupts(FuncOp func);
void eliminateEmptyInlineFrames(FuncOp func);
void eliminateDeadCode(FuncOp func);

/// HIR passes only ever look at blocks reachable from the entries block, and
/// print them in reverse post-order. In MLIR the block list is the function,
/// so make it match: erase unreachable blocks and sort the rest.
void pruneUnreachableBlocks(FuncOp func);
void layoutBlocks(FuncOp func);

/// The part of `Function::optimize` that follows `convert_no_profile_sends`.
mlir::LogicalResult runPipeline(FuncOp func, const Runtime &rt);

/// Register the passes above with MLIR's pass registry (`--zjit-*`).
void registerPasses();

} // namespace zjit

#endif // ZJIT_PASSES_H
