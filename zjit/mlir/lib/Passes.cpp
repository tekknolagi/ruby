//===- Passes.cpp - Ports of ZJIT's HIR optimization passes ---------------===//
//
// Everything except type inference (InferTypes.cpp) and constant folding
// (FoldConstants.cpp). Each function names the Rust method it ports.
//
// The recurring difference from the Rust code: HIR replaces a value with
// `make_equal_to`, which records the equivalence in a union-find that every
// later reader must consult. MLIR tracks uses, so the port replaces all uses
// immediately and erases the dead op.
//
//===----------------------------------------------------------------------===//

#include "ZJIT/Passes.h"
#include "Utils.h"
#include "llvm/ADT/DenseSet.h"
#include "llvm/ADT/StringSet.h"
#include "mlir/IR/Dominance.h"
#include "mlir/Pass/Pass.h"
#include "mlir/Pass/PassRegistry.h"
#include <deque>

using namespace mlir;

namespace zjit {

//===----------------------------------------------------------------------===//
// Block list maintenance
//===----------------------------------------------------------------------===//

void pruneUnreachableBlocks(FuncOp func) {
  std::vector<Block *> rpo = reversePostOrder(func);
  llvm::DenseSet<Block *> reachable(rpo.begin(), rpo.end());
  std::vector<Block *> dead;
  for (Block &block : func.getBody())
    if (!reachable.contains(&block))
      dead.push_back(&block);
  // Dead blocks may refer to each other, so sever everything first.
  for (Block *block : dead)
    block->dropAllReferences();
  for (Block *block : dead)
    block->erase();
}

void layoutBlocks(FuncOp func) {
  pruneUnreachableBlocks(func);
  Region &body = func.getBody();
  for (Block *block : reversePostOrder(func))
    block->moveBefore(&body, body.end());
}

//===----------------------------------------------------------------------===//
// remove_trivial_block_params
//===----------------------------------------------------------------------===//

namespace {
/// The values that flow into a block param: none seen yet, exactly one, or
/// more than one. Lattice taken from Cranelift's remove_constant_phis.
struct ParamValue {
  enum Kind { None, One, Many } kind = None;
  Value value;

  void update(Value incoming) {
    if (kind == None) {
      kind = One;
      value = incoming;
    } else if (kind == One && value != incoming) {
      kind = Many;
    }
  }
};
} // namespace

void removeTrivialBlockParams(FuncOp func, const Runtime &rt) {
  std::vector<Block *> blocks = reversePostOrder(func);

  // Blocks whose terminator passes at least one block param along.
  std::vector<Block *> blocksSendingParams;
  for (Block *block : blocks)
    if (llvm::any_of(outgoingEdges(block),
                     [](Edge edge) { return edge.numArgs() != 0; }))
      blocksSendingParams.push_back(block);

  // Blocks without params cannot be improved.
  std::vector<Block *> blocksReceivingParams;
  for (Block *block : blocks)
    if (block->getNumArguments() != 0)
      blocksReceivingParams.push_back(block);

  OpBuilder builder(func.getContext());
  bool changed = true;
  while (changed) {
    changed = false;

    // Abstract interpretation: collect what flows into each param.
    llvm::DenseMap<Block *, std::vector<ParamValue>> paramValues;
    for (Block *block : blocks)
      paramValues[block].resize(block->getNumArguments());
    for (Block *block : blocksSendingParams) {
      for (Edge edge : outgoingEdges(block)) {
        Block *target = edge.target();
        for (unsigned i = 0, e = edge.numArgs(); i < e; ++i) {
          Value arg = edge.arg(i);
          // A param passed back to itself is a self loop and provides no new
          // predecessor information.
          if (arg == target->getArgument(i))
            continue;
          paramValues[target][i].update(arg);
        }
      }
    }

    // Replace each trivial param with the one value it can have, then drop it
    // from the block and from every edge into the block.
    //
    // The Rust code prunes as it goes and relies on the union-find to chase a
    // `One(param)` whose param was itself replaced earlier in this loop. Here
    // a replaced param stays alive (unused) until the end of the iteration so
    // that such references remain valid, with `replacedBy` playing the role
    // of the union-find.
    llvm::DenseMap<Value, Value> replacedBy;
    auto resolve = [&](Value value) {
      for (auto it = replacedBy.find(value); it != replacedBy.end();
           it = replacedBy.find(value))
        value = it->second;
      return value;
    };
    std::vector<std::pair<Block *, std::vector<unsigned>>> pruned;
    for (Block *block : blocksReceivingParams) {
      std::vector<ParamValue> &states = paramValues[block];
      std::vector<unsigned> trivialIndices;
      for (unsigned idx = 0; idx < states.size(); ++idx) {
        if (states[idx].kind == ParamValue::One) {
          trivialIndices.push_back(idx);
          continue;
        }
        // If the param is known to be one particular Ruby object, it can be
        // replaced by a constant even though several values flow into it.
        BlockArgument param = block->getArgument(idx);
        Ty paramType = typeOf(param);
        if (std::optional<VALUE> obj = paramType.rubyObject()) {
          builder.setInsertionPointToStart(block);
          Ty constType =
              isSpecialConst(*obj) ? Ty::fromImmediate(*obj) : paramType;
          Value constant =
              createConst(builder, func.getLoc(), "Value", *obj, constType);
          param.replaceAllUsesWith(constant);
          replacedBy[param] = constant;
          trivialIndices.push_back(idx);
          changed = true;
        }
      }
      for (unsigned idx : trivialIndices) {
        if (states[idx].kind != ParamValue::One)
          continue;
        BlockArgument param = block->getArgument(idx);
        Value replacement = resolve(states[idx].value);
        assert(replacement != param && "block param defined only by itself");
        param.replaceAllUsesWith(replacement);
        replacedBy[param] = replacement;
        changed = true;
      }
      if (!trivialIndices.empty())
        pruned.push_back({block, std::move(trivialIndices)});
    }

    for (auto &[block, indices] : pruned) {
      llvm::sort(indices);
      for (unsigned idx : llvm::reverse(indices)) {
        for (Block *sender : blocksSendingParams)
          for (Edge edge : outgoingEdges(sender))
            if (edge.target() == block)
              edge.eraseArg(idx);
        block->eraseArgument(idx);
      }
    }
  }
}

//===----------------------------------------------------------------------===//
// optimize_load_store
//===----------------------------------------------------------------------===//

static Ty returnTypeOf(Operation *op) {
  return llvm::cast<ValType>(
             op->getAttrOfType<TypeAttr>("return_type").getValue())
      .getTy();
}

void optimizeLoadStore(FuncOp func, const Runtime &rt) {
  // Offset of the flags word in every heap object (RUBY_OFFSET_RBASIC_FLAGS).
  const int32_t flagsOffset = 0;
  using Key = std::pair<Value, int32_t>;

  for (Block *block : reversePostOrder(func)) {
    // What each (object, offset) slot is known to hold at this point.
    llvm::DenseMap<Key, Value> compileTimeHeap;
    auto forgetOffset = [&](int32_t offset) {
      llvm::SmallVector<Key, 4> stale;
      for (auto &entry : compileTimeHeap)
        if (entry.first.second == offset)
          stale.push_back(entry.first);
      for (Key key : stale)
        compileTimeHeap.erase(key);
    };

    for (Operation &opRef : llvm::make_early_inc_range(*block)) {
      Operation *op = &opRef;
      if (auto store = llvm::dyn_cast<StoreFieldOp>(op)) {
        int32_t offset = store.getOffset();
        Key key = {chase(store.getRecv()), offset};
        auto it = compileTimeHeap.find(key);
        if (it != compileTimeHeap.end() && it->second == store.getVal()) {
          // The value is already stored.
          op->erase();
          continue;
        }
        // TODO(Jacob): Add TBAA to avoid removing so many entries
        forgetOffset(offset);
        compileTimeHeap[key] = store.getVal();
      } else if (auto load = llvm::dyn_cast<LoadFieldOp>(op)) {
        Key key = {chase(load.getRecv()), load.getOffset()};
        auto it = compileTimeHeap.find(key);
        if (it == compileTimeHeap.end()) {
          compileTimeHeap[key] = load.getResult();
          continue;
        }
        Value cached = it->second;
        // An embedded<=>heap shape storage transition can make this load's
        // return type differ from the cached load's (CPtr vs BasicObject).
        // Conservatively keep the duplicate load in that case.
        bool canForward = true;
        if (auto cachedLoad = cached.getDefiningOp<LoadFieldOp>())
          canForward = returnTypeOf(cachedLoad).isSubtype(rt, returnTypeOf(op));
        if (canForward) {
          load.getResult().replaceAllUsesWith(cached);
          op->erase();
        }
      } else if (llvm::isa<WriteBarrierOp, StringCoderangeOp>(op)) {
        // Both may update object flags. Invalidate cached flag loads until
        // the effect system can model individual fields.
        forgetOffset(flagsOffset);
      } else if (effectsOf(op).includes(Effect::writes(heaps::Memory))) {
        // An unmodeled write to memory invalidates everything.
        compileTimeHeap.clear();
      }
    }
  }
}

//===----------------------------------------------------------------------===//
// canonicalize
//===----------------------------------------------------------------------===//

void canonicalize(FuncOp func, const Runtime &rt) {
  // For each block, a map from a value to the most recent guard of that value
  // on the dominator tree path to the block. A guard side-exits unless its
  // check holds, so the guarded value can stand in for the original at every
  // dominated use.
  DominanceInfo dominance(func);
  auto &domTree = dominance.getDomTree(&func.getBody());
  llvm::DenseMap<Block *, llvm::DenseMap<Value, Value>> rewriteMaps;

  for (Block *block : reversePostOrder(func)) {
    llvm::DenseMap<Value, Value> rewriteMap;
    if (auto *node = domTree.getNode(block))
      if (auto *idom = node->getIDom())
        rewriteMap = rewriteMaps[idom->getBlock()];

    for (Operation &op : *block) {
      for (OpOperand &operand : op.getOpOperands()) {
        auto it = rewriteMap.find(operand.get());
        if (it != rewriteMap.end())
          operand.set(it->second);
      }
      // For the binary guards only `left` is registered because their type is
      // the type of `left`.
      if (llvm::isa<GuardTypeOp, GuardBitEqualsOp, GuardAnyBitSetOp,
                    GuardNoBitsSetOp, GuardNotNullOp, GuardGreaterEqOp,
                    GuardLessOp>(&op))
        rewriteMap[op.getOperand(0)] = op.getResult(0);
    }
    rewriteMaps[block] = std::move(rewriteMap);
  }

  inferTypes(func, rt);
}

//===----------------------------------------------------------------------===//
// clean_cfg
//===----------------------------------------------------------------------===//

/// If `block` ends in a Jump to a block with no other predecessor, append
/// that block's ops to `block`. The absorbed block is left empty.
static bool absorbDstBlock(const llvm::DenseMap<Block *, unsigned> &numInEdges,
                           Block *block) {
  auto jump = llvm::dyn_cast<JumpOp>(&block->back());
  if (!jump)
    return false;
  Block *target = jump.getTarget();
  if (target == block)
    return false;
  if (numInEdges.lookup(target) != 1)
    return false;
  // Link up params with block args.
  assert(jump->getNumOperands() == target->getNumArguments());
  for (unsigned i = 0, e = target->getNumArguments(); i < e; ++i)
    target->getArgument(i).replaceAllUsesWith(jump->getOperand(i));
  jump->erase();
  block->getOperations().splice(block->end(), target->getOperations());
  return true;
}

void cleanCFG(FuncOp func, const Runtime &rt) {
  // numInEdges is invariant throughout: no blocks are created, absorbed
  // blocks drop out of the RPO, and the blocks an absorbed block points to
  // keep the same number of in-edges.
  llvm::DenseMap<Block *, unsigned> numInEdges;
  for (Block *block : reversePostOrder(func))
    for (Block *target : block->back().getSuccessors())
      numInEdges[target]++;

  bool changed = false;
  while (true) {
    bool iterChanged = false;
    for (Block *block : reversePostOrder(func)) {
      // Ignore transient empty blocks.
      if (block->empty())
        continue;
      while (absorbDstBlock(numInEdges, block))
        iterChanged = true;
    }
    if (!iterChanged)
      break;
    changed = true;
  }
  if (changed) {
    pruneUnreachableBlocks(func);
    inferTypes(func, rt);
  }
}

//===----------------------------------------------------------------------===//
// remove_redundant_patch_points
//===----------------------------------------------------------------------===//

void removeRedundantPatchPoints(FuncOp func) {
  for (Block *block : reversePostOrder(func)) {
    // Invariants already asserted in this block with nothing in between that
    // could have invalidated them.
    llvm::StringSet<> seen;
    for (Operation &op : llvm::make_early_inc_range(*block)) {
      if (auto patchPoint = llvm::dyn_cast<PatchPointOp>(&op)) {
        if (!seen.insert(patchPoint.getInvariant()).second)
          op.erase();
      } else if (effectsOf(&op).writeBits().overlaps(heaps::PatchPoint)) {
        seen.clear();
      }
    }
  }
}

//===----------------------------------------------------------------------===//
// remove_duplicate_check_interrupts
//===----------------------------------------------------------------------===//

void removeDuplicateCheckInterrupts(FuncOp func) {
  for (Block *block : reversePostOrder(func)) {
    // Only the last CheckInterrupts in a block is needed, unless something
    // in between writes the interrupt flag (e.g. a call).
    bool seen = false;
    for (Operation &op : llvm::make_early_inc_range(llvm::reverse(*block))) {
      if (llvm::isa<CheckInterruptsOp>(&op)) {
        if (seen)
          op.erase();
        seen = true;
      } else if (effectsOf(&op).writeBits().overlaps(heaps::InterruptFlag)) {
        seen = false;
      }
    }
  }
}

//===----------------------------------------------------------------------===//
// eliminate_empty_inline_frames
//===----------------------------------------------------------------------===//

/// Whether `op` may stay between a PushInlineFrame/PopInlineFrame pair that
/// gets elided: it can neither take a side exit nor observe the frame.
static bool canElideEnclosingFrame(Operation *op) {
  // A Snapshot only matters as the deopt state of an op that can side-exit.
  if (llvm::isa<SnapshotOp>(op))
    return true;
  // LoadSP reads the frame-dependent SP register despite having no effects.
  if (llvm::isa<LoadSPOp>(op))
    return false;
  Effect effects = effectsOf(op);
  if (!(heaps::Stats.includes(effects.readBits()) &&
        heaps::Stats.includes(effects.writeBits())))
    return false;
  // Effects don't model deopt for otherwise pure ops like FixnumAdd, so an
  // op that carries a frame state counts as able to side-exit.
  for (Value operand : op->getOperands())
    if (llvm::isa<StateType>(operand.getType()))
      return false;
  return true;
}

void eliminateEmptyInlineFrames(FuncOp func) {
  struct PendingPush {
    Operation *push;
    /// Whether an op that may side-exit or observe the frame has been seen
    /// since the push. If so, the pair must be kept.
    bool frameObserved;
  };

  for (Block *block : reversePostOrder(func)) {
    std::vector<Operation *> elided;
    std::vector<PendingPush> pendingPushes;
    for (Operation &op : *block) {
      if (llvm::isa<PushInlineFrameOp>(&op)) {
        pendingPushes.push_back({&op, false});
      } else if (llvm::isa<PopInlineFrameOp>(&op)) {
        // With no pending push, the matching push is in another block; leave
        // the pop alone.
        if (pendingPushes.empty())
          continue;
        PendingPush pending = pendingPushes.back();
        pendingPushes.pop_back();
        if (!pending.frameObserved) {
          elided.push_back(pending.push);
          elided.push_back(&op);
        } else if (!pendingPushes.empty()) {
          // A kept pair observes the frame chain, so the enclosing pair must
          // be kept too.
          pendingPushes.back().frameObserved = true;
        }
      } else if (!pendingPushes.empty() && !canElideEnclosingFrame(&op)) {
        pendingPushes.back().frameObserved = true;
      }
    }
    // With --zjit-stats, ZJIT replaces the push with a counter instead of
    // dropping it. Stats builds are not modelled here.
    for (Operation *op : elided)
      op->erase();
  }
}

//===----------------------------------------------------------------------===//
// eliminate_dead_code
//===----------------------------------------------------------------------===//

/// `Insn::is_elidable`: the op writes nothing, or only allocates.
static bool isElidable(Operation *op) {
  // Comments have no semantic effect, but should survive DCE as diagnostics.
  if (llvm::isa<CommentOp>(op))
    return false;
  return heaps::Allocator.includes(effectsOf(op).writeBits());
}

void eliminateDeadCode(FuncOp func) {
  std::vector<Block *> rpo = reversePostOrder(func);
  // Start from everything that has side effects or is control flow, and mark
  // what those ops depend on.
  std::deque<Operation *> worklist;
  for (Block *block : rpo)
    for (Operation &op : *block)
      if (!isElidable(&op))
        worklist.push_back(&op);
  llvm::DenseSet<Operation *> necessary;
  while (!worklist.empty()) {
    Operation *op = worklist.front();
    worklist.pop_front();
    if (!necessary.insert(op).second)
      continue;
    for (Value operand : op->getOperands())
      if (Operation *def = operand.getDefiningOp())
        worklist.push_back(def);
  }

  std::vector<Operation *> dead;
  for (Block *block : rpo)
    for (Operation &op : *block)
      if (!necessary.contains(&op))
        dead.push_back(&op);
  // Dead ops may use each other, so sever everything first.
  for (Operation *op : dead)
    op->dropAllReferences();
  for (Operation *op : dead)
    op->erase();
}

//===----------------------------------------------------------------------===//
// optimize
//===----------------------------------------------------------------------===//

LogicalResult runPipeline(FuncOp func, const Runtime &rt) {
  pruneUnreachableBlocks(func);
  removeTrivialBlockParams(func, rt);
  optimizeLoadStore(func, rt);
  canonicalize(func, rt);
  if (failed(foldConstants(func, rt)))
    return failure();
  cleanCFG(func, rt);
  removeRedundantPatchPoints(func);
  removeDuplicateCheckInterrupts(func);
  if (auto inlined = func->getAttrOfType<BoolAttr>("has_ever_inlined"))
    if (inlined.getValue())
      eliminateEmptyInlineFrames(func);
  eliminateDeadCode(func);
  layoutBlocks(func);
  return success();
}

//===----------------------------------------------------------------------===//
// Pass registration
//===----------------------------------------------------------------------===//

namespace {
/// Runs one of the functions above over every `zjit.func` in a module, with
/// the module's VM snapshot.
class FunctionPass : public PassWrapper<FunctionPass, OperationPass<ModuleOp>> {
public:
  using Fn = std::function<LogicalResult(FuncOp, const Runtime &)>;

  FunctionPass(StringRef argument, StringRef description, Fn fn)
      : argument(argument), description(description), fn(std::move(fn)) {}
  FunctionPass(const FunctionPass &other)
      : PassWrapper(other), argument(other.argument),
        description(other.description), fn(other.fn) {}

  StringRef getArgument() const override { return argument; }
  StringRef getDescription() const override { return description; }
  StringRef getName() const override { return argument; }

  void runOnOperation() override {
    ModuleOp module = getOperation();
    Runtime rt;
    if (!rt.load(module))
      return signalPassFailure();
    for (Operation &op : llvm::make_early_inc_range(*module.getBody()))
      if (auto func = llvm::dyn_cast<FuncOp>(&op))
        if (failed(fn(func, rt)))
          return signalPassFailure();
  }

private:
  std::string argument;
  std::string description;
  Fn fn;
};
} // namespace

static void registerFunctionPass(StringRef argument, StringRef description,
                                 FunctionPass::Fn fn) {
  std::string arg = argument.str();
  std::string desc = description.str();
  registerPass([arg, desc, fn]() -> std::unique_ptr<Pass> {
    return std::make_unique<FunctionPass>(arg, desc, fn);
  });
}

void registerPasses() {
  auto withRuntime = [](void (*pass)(FuncOp, const Runtime &)) {
    return [pass](FuncOp func, const Runtime &rt) {
      pass(func, rt);
      return success();
    };
  };
  auto withoutRuntime = [](void (*pass)(FuncOp)) {
    return [pass](FuncOp func, const Runtime &) {
      pass(func);
      return success();
    };
  };

  registerFunctionPass("zjit-infer-types", "Flow-sensitive type inference",
                       withRuntime(inferTypes));
  registerFunctionPass("zjit-remove-trivial-block-params",
                       "Replace block params that only ever hold one value",
                       withRuntime(removeTrivialBlockParams));
  registerFunctionPass("zjit-optimize-load-store",
                       "Forward stored and loaded fields within a block",
                       withRuntime(optimizeLoadStore));
  registerFunctionPass("zjit-canonicalize",
                       "Forward guarded values to dominated uses",
                       withRuntime(canonicalize));
  registerFunctionPass("zjit-fold-constants",
                       "Fold ops and branches whose outcome the types decide",
                       foldConstants);
  registerFunctionPass("zjit-clean-cfg", "Merge straight-line chains of blocks",
                       withRuntime(cleanCFG));
  registerFunctionPass("zjit-remove-redundant-patch-points",
                       "Drop repeated patch points within a block",
                       withoutRuntime(removeRedundantPatchPoints));
  registerFunctionPass("zjit-remove-duplicate-check-interrupts",
                       "Keep only the last interrupt check in a block",
                       withoutRuntime(removeDuplicateCheckInterrupts));
  registerFunctionPass("zjit-eliminate-empty-inline-frames",
                       "Drop inline frames whose body was optimized away",
                       withoutRuntime(eliminateEmptyInlineFrames));
  registerFunctionPass("zjit-eliminate-dead-code",
                       "Drop unused ops that have no side effects",
                       withoutRuntime(eliminateDeadCode));
  registerFunctionPass("zjit-layout",
                       "Erase unreachable blocks; sort the rest in RPO",
                       withoutRuntime(layoutBlocks));
  registerFunctionPass("zjit-pipeline",
                       "ZJIT's optimization pipeline, minus the passes that "
                       "need the live VM",
                       runPipeline);
}

} // namespace zjit
