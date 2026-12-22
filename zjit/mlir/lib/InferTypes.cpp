//===- InferTypes.cpp - Port of Function::infer_types ---------------------===//
//
// In HIR, types live in a side table that inference overwrites. Here the type
// is the SSA value's MLIR type, so inference rewrites value types in place.
//
//===----------------------------------------------------------------------===//

#include "Utils.h"
#include "ZJIT/Passes.h"
#include "llvm/ADT/DenseSet.h"
#include "llvm/ADT/StringMap.h"

using namespace mlir;

namespace zjit {

/// Ops whose result type depends only on which op it is.
#define ZJIT_FIXED_RESULT_TYPES(X)                                             \
  X(IsMethodCfunc, bits::CBool)                                                \
  X(IsBitEqual, bits::CBool)                                                   \
  X(IsBitNotEqual, bits::CBool)                                                \
  X(BoxBool, bits::BoolExact)                                                  \
  X(BoxFixnum, bits::Fixnum)                                                   \
  X(FixnumAref, bits::Fixnum)                                                  \
  X(StringCopy, bits::StringExact)                                             \
  X(StringIntern, bits::Symbol)                                                \
  X(StringConcat, bits::StringExact)                                           \
  X(StringCoderange, bits::CInt64)                                             \
  X(StringGetbyte, bits::Fixnum)                                               \
  X(StringByteslice, bits::StringExact | bits::NilClass)                       \
  X(StringSetbyteFixnum, bits::Fixnum)                                         \
  X(StringAppend, bits::StringExact)                                           \
  X(StringAppendCodepoint, bits::StringExact)                                  \
  X(StringEqual, bits::BoolExact)                                              \
  X(LoadFixnum, bits::Fixnum)                                                  \
  X(ToRegexp, bits::RegexpExact)                                               \
  X(NewArray, bits::ArrayExact)                                                \
  X(ArrayDup, bits::ArrayExact)                                                \
  X(ArrayAref, bits::BasicObject)                                              \
  X(ArrayArefChecked, bits::BasicObject)                                       \
  X(ArrayPop, bits::BasicObject)                                               \
  X(ArrayLength, bits::CInt64)                                                 \
  X(AdjustBounds, bits::CInt64)                                                \
  X(HashAref, bits::BasicObject)                                               \
  X(NewHash, bits::HashExact)                                                  \
  X(HashDup, bits::HashExact)                                                  \
  X(NewRange, bits::RangeExact)                                                \
  X(NewRangeFixnum, bits::RangeExact)                                          \
  X(ObjectAlloc, bits::HeapBasicObject)                                        \
  X(CheckMatch, bits::BasicObject)                                             \
  X(FixnumAdd, bits::Fixnum)                                                   \
  X(FixnumSub, bits::Fixnum)                                                   \
  X(FixnumMult, bits::Fixnum)                                                  \
  X(FixnumMod, bits::Fixnum)                                                   \
  X(FloatAdd, bits::Float)                                                     \
  X(FloatSub, bits::Float)                                                     \
  X(FloatMul, bits::Float)                                                     \
  X(FloatDiv, bits::Float)                                                     \
  X(FloatToInt, bits::Integer)                                                 \
  X(FixnumEq, bits::BoolExact)                                                 \
  X(FixnumLt, bits::BoolExact)                                                 \
  X(FixnumLe, bits::BoolExact)                                                 \
  X(FixnumGt, bits::BoolExact)                                                 \
  X(FixnumGe, bits::BoolExact)                                                 \
  X(FixnumAnd, bits::Fixnum)                                                   \
  X(FixnumOr, bits::Fixnum)                                                    \
  X(FixnumXor, bits::Fixnum)                                                   \
  X(IntAdd, bits::CInt64)                                                      \
  X(IntLt, bits::CBool)                                                        \
  X(IntAnd, bits::CInt64)                                                      \
  X(FixnumLShift, bits::Fixnum)                                                \
  X(FixnumRShift, bits::Fixnum)                                                \
  X(PutSpecialObject, bits::BasicObject)                                       \
  X(SendDirect, bits::BasicObject)                                             \
  X(Send, bits::BasicObject)                                                   \
  X(SendForward, bits::BasicObject)                                            \
  X(InvokeSuper, bits::BasicObject)                                            \
  X(InvokeSuperForward, bits::BasicObject)                                     \
  X(InvokeBlock, bits::BasicObject)                                            \
  X(InvokeBlockIfunc, bits::BasicObject)                                       \
  X(InvokeProc, bits::BasicObject)                                             \
  X(InvokeBlockIseqDirect, bits::BasicObject)                                  \
  X(GetConstant, bits::BasicObject)                                            \
  X(GetConstantPath, bits::BasicObject)                                        \
  X(IsBlockGiven, bits::BoolExact)                                             \
  X(ArrayMax, bits::BasicObject)                                               \
  X(ArrayMin, bits::BasicObject)                                               \
  X(ArrayInclude, bits::BoolExact)                                             \
  X(ArrayPackBuffer, bits::String)                                             \
  X(DupArrayInclude, bits::BoolExact)                                          \
  X(ArrayHash, bits::Fixnum)                                                   \
  X(GetGlobal, bits::BasicObject)                                              \
  X(GetIvar, bits::BasicObject)                                                \
  X(LoadPC, bits::CPtr)                                                        \
  X(LoadSP, bits::CPtr)                                                        \
  X(LoadEC, bits::CPtr)                                                        \
  X(GetEP, bits::CPtr)                                                         \
  X(GetSpecialSymbol, bits::StringExact | bits::NilClass)                      \
  X(GetSpecialNumber, bits::StringExact | bits::NilClass)                      \
  X(GetClassVar, bits::BasicObject)                                            \
  X(ToNewArray, bits::ArrayExact)                                              \
  X(ToArray, bits::ArrayExact)                                                 \
  X(AnyToString, bits::StringExact)                                            \
  X(FixnumToString, bits::StringExact)                                         \
  X(IsBlockParamModified, bits::CBool)                                         \
  X(GetBlockParam, bits::BasicObject)                                          \
  X(SymToProc, bits::BasicObject)                                              \
  X(IsA, bits::BoolExact)

static const llvm::StringMap<uint64_t> &fixedResultTypes() {
  static const llvm::StringMap<uint64_t> table = {
#define X(name, typeBits) {"zjit." #name, typeBits},
      ZJIT_FIXED_RESULT_TYPES(X)
#undef X
  };
  return table;
}

/// `Function::infer_type`, for an op with one `!zjit.t` result.
Ty inferType(Operation *op, const Runtime &rt) {
  // Ops whose type comes from their payload (the constant's value, the C
  // function's signature, ...) carry it as an attribute.
  if (auto returnType = op->getAttrOfType<TypeAttr>("return_type"))
    return llvm::cast<ValType>(returnType.getValue()).getTy();

  if (auto test = llvm::dyn_cast<TestOp>(op)) {
    Ty val = typeOf(test.getVal());
    if (val.isKnownFalsy())
      return Ty::fromCBool(false);
    if (val.isKnownTruthy())
      return Ty::fromCBool(true);
    return types::CBool;
  }
  if (auto negate = llvm::dyn_cast<BoolNegateOp>(op)) {
    Ty val = typeOf(negate.getVal());
    if (val.isKnownFalsy())
      return types::TrueClass;
    if (val.isKnownTruthy())
      return types::FalseClass;
    return types::BoolExact;
  }
  if (auto unbox = llvm::dyn_cast<UnboxFixnumOp>(op)) {
    if (std::optional<int64_t> fixnum = typeOf(unbox.getVal()).fixnumValue())
      return Ty::fromCInt(types::CInt64, *fixnum);
    return types::CInt64;
  }
  if (auto guard = llvm::dyn_cast<GuardTypeOp>(op))
    return typeOf(guard.getVal())
        .intersection(rt, guard.getGuardType().getTy());
  if (auto refine = llvm::dyn_cast<RefineTypeOp>(op))
    return typeOf(refine.getVal())
        .intersection(rt, refine.getNewType().getTy());
  if (auto guard = llvm::dyn_cast<GuardBitEqualsOp>(op))
    return typeOf(guard.getVal()).intersection(rt, guard.getExpected().getTy());
  if (llvm::isa<GuardAnyBitSetOp, GuardNoBitsSetOp, GuardNotNullOp, GuardLessOp,
                GuardGreaterEqOp>(op))
    return typeOf(op->getOperand(0));
  if (auto div = llvm::dyn_cast<FixnumDivOp>(op)) {
    std::optional<int64_t> left = typeOf(div.getLeft()).fixnumValue();
    std::optional<int64_t> right = typeOf(div.getRight()).fixnumValue();
    // FIXNUM_MIN / -1 overflows to a Bignum, but no other combination does.
    if ((left && *left != FixnumMin) || (right && *right != -1))
      return types::Fixnum;
    return types::Integer;
  }
  if (auto intOr = llvm::dyn_cast<IntOrOp>(op))
    return typeOf(intOr.getLeft()).unspecialized();
  if (auto check = llvm::dyn_cast<FixnumBitCheckOp>(op)) {
    // Like checkkeyword: true iff bit `index` is clear.
    if (std::optional<int64_t> kwBits = typeOf(check.getVal()).fixnumValue())
      return Ty::fromImmediate(((*kwBits >> check.getIndex()) & 1) == 0
                                   ? Qtrue
                                   : Qfalse);
    return types::BoolExact;
  }

  const llvm::StringMap<uint64_t> &fixed = fixedResultTypes();
  auto it = fixed.find(op->getName().getStringRef());
  if (it == fixed.end())
    llvm::report_fatal_error("no type rule for " +
                             op->getName().getStringRef());
  return Ty::fromBits(it->second);
}

void inferTypes(FuncOp func, const Runtime &rt) {
  std::vector<Block *> rpo = reversePostOrder(func);
  if (rpo.empty())
    return;
  Block *entries = rpo.front();

  // The parameters of JIT entry blocks are the function's parameters. Nothing
  // flows into them, so their types are inputs to inference, not outputs.
  llvm::DenseSet<Block *> entryBlocks;
  if (!entries->empty() && llvm::isa<EntriesOp>(entries->back()))
    for (Block *target : entries->back().getSuccessors())
      entryBlocks.insert(target);

  // Reset all types.
  for (Block &block : func.getBody()) {
    if (!entryBlocks.contains(&block))
      for (BlockArgument arg : block.getArguments())
        setType(arg, types::Empty);
    for (Operation &op : block)
      for (Value result : op.getResults())
        if (hasValType(result))
          setType(result, types::Empty);
  }

  llvm::DenseMap<Block *, size_t> rpoOrder;
  for (size_t i = 0; i < rpo.size(); ++i)
    rpoOrder[rpo[i]] = i;

  llvm::DenseSet<Block *> reachable;
  reachable.insert(entries);

  auto setTypeIfChanged = [](Value value, Ty newType) {
    if (typeOf(value).bitEqual(newType))
      return false;
    setType(value, newType);
    return true;
  };

  // Walk the graph in RPO until fixpoint. If a walk traverses no back edge,
  // types only flowed forwards and one walk suffices.
  while (true) {
    bool changed = false;
    bool traversedBackEdge = false;
    for (size_t rpoIndex = 0; rpoIndex < rpo.size(); ++rpoIndex) {
      Block *block = rpo[rpoIndex];
      if (!reachable.contains(block))
        continue;

      // Mark an edge reachable and flow its arg types into the target's
      // params. Read all arg types before updating any param so that
      // phi-style updates happen in parallel.
      auto markReachable = [&](Edge edge) {
        Block *target = edge.target();
        reachable.insert(target);
        llvm::SmallVector<Ty, 4> argTypes;
        for (Value arg : edge.args())
          argTypes.push_back(typeOf(arg));
        for (unsigned i = 0; i < argTypes.size(); ++i) {
          BlockArgument param = target->getArgument(i);
          changed |= setTypeIfChanged(
              param, typeOf(param).unionWith(rt, argTypes[i]));
        }
        traversedBackEdge |= rpoOrder[target] <= rpoIndex;
      };

      for (Operation &op : *block) {
        if (auto branch = llvm::dyn_cast<CondBranchOp>(&op)) {
          Ty val = typeOf(branch.getVal());
          if (val.couldBe(rt, Ty::fromCBool(true)))
            markReachable({&op, 0});
          if (val.couldBe(rt, Ty::fromCBool(false)))
            markReachable({&op, 1});
          continue;
        }
        if (auto branch = llvm::dyn_cast<CondBranchHasTypeOp>(&op)) {
          // Two sequential, not mutually exclusive checks:
          // * if v could be a T, then if_true is reachable
          // * if v is not a T, then if_false is reachable
          Ty val = typeOf(branch.getVal());
          Ty expected = branch.getExpected().getTy();
          if (val.couldBe(rt, expected))
            markReachable({&op, 0});
          if (!val.isSubtype(rt, expected))
            markReachable({&op, 1});
          continue;
        }
        if (auto branch = llvm::dyn_cast<CondBranchTestOp>(&op)) {
          Ty val = typeOf(branch.getVal());
          if (val.couldBeBits(bits::Truthy))
            markReachable({&op, 0});
          if (val.couldBeBits(bits::Falsy))
            markReachable({&op, 1});
          continue;
        }
        if (llvm::isa<JumpOp>(&op)) {
          markReachable({&op, 0});
          continue;
        }
        if (llvm::isa<EntriesOp>(&op)) {
          for (Block *target : op.getSuccessors())
            reachable.insert(target);
          continue;
        }
        if (op.getNumResults() == 1 && hasValType(op.getResult(0)))
          changed |= setTypeIfChanged(op.getResult(0), inferType(&op, rt));
      }
    }
    if (!changed || !traversedBackEdge)
      return;
  }
}

} // namespace zjit
