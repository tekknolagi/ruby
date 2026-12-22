//===- FoldConstants.cpp - Port of Function::fold_constants ---------------===//
//
// Uses the types left by type inference to fold away ops that can be
// evaluated at compile time: fixnum math, truthiness tests, guards that
// always pass, and branches on constant conditions.
//
// Some of ZJIT's folds evaluate Ruby objects at compile time (the length of
// a frozen array, a lookup in a frozen hash, ...). Those need the live VM, so
// this port reports failure when it meets one instead of silently producing
// different IR than ZJIT would.
//
//===----------------------------------------------------------------------===//

#include "Utils.h"
#include "ZJIT/Passes.h"

using namespace mlir;

namespace zjit {

namespace {

bool isPowerOfTwo(int64_t d) { return d > 0 && (d & (d - 1)) == 0; }

bool inFixnumRange(int64_t n) { return n >= FixnumMin && n <= FixnumMax; }

/// Ruby's Integer#/ rounds towards negative infinity.
int64_t floorDiv(int64_t l, int64_t r) {
  int64_t q = l / r;
  if (l % r != 0 && ((l < 0) != (r < 0)))
    q--;
  return q;
}

/// Ruby's Integer#% takes the sign of the divisor.
int64_t floorMod(int64_t l, int64_t r) {
  int64_t m = l % r;
  if (m != 0 && ((m < 0) != (r < 0)))
    m += r;
  return m;
}

/// `Type::has_value`, with the expected `Const` given as its type.
bool hasValue(Ty self, Ty expected, const Runtime &rt) {
  if (expected.isSubtypeOfBits(bits::RubyValue)) {
    std::optional<VALUE> object = self.rubyObject();
    return object && object == expected.rubyObject();
  }
  if (expected.specKind() == Spec::Int)
    return self.specKind() == Spec::Int &&
           self.isSubtypeOfBits(expected.typeBits()) &&
           self.specValue() == expected.specValue();
  if (expected.specKind() == Spec::Double)
    return self.specKind() == Spec::Double &&
           self.specValue() == expected.specValue();
  return false;
}

/// `Function::is_bit_equal`
bool isBitEqual(Value left, Value right) {
  if (left == right)
    return true;
  std::optional<VALUE> leftObj = typeOf(left).rubyObject();
  std::optional<VALUE> rightObj = typeOf(right).rubyObject();
  return leftObj && rightObj && leftObj == rightObj;
}

/// `Function::is_bit_not_equal`: true only if we know statically that
/// `left != right`.
bool isBitNotEqual(Value left, Value right, const Runtime &rt) {
  Ty leftType = typeOf(left);
  Ty rightType = typeOf(right);
  // Don't consider primitive integer width fiddliness; only Ruby objects.
  if (!leftType.isSubtypeOfBits(bits::RubyValue) ||
      !rightType.isSubtypeOfBits(bits::RubyValue))
    return false;
  return !leftType.couldBe(rt, rightType);
}

/// The exporter records an instruction's non-operand fields as its Rust
/// `Debug` text. A guard that always fails becomes a SideExit with the same
/// reason, so derive the SideExit's text from the guard's.
std::string sideExitPayload(Operation *guard) {
  auto payload = guard->getAttrOfType<StringAttr>("payload");
  if (!payload)
    return "";
  StringRef text = payload.getValue();
  size_t reasonStart = text.find("reason: ");
  size_t end = text.rfind(" }");
  if (reasonStart == StringRef::npos || end == StringRef::npos)
    return "";
  StringRef reason = text.slice(reasonStart, end);
  return ("SideExit { state: InsnId(0), " + reason + ", recompile: None }")
      .str();
}

/// What to do with the op being visited.
struct Folder {
  const Runtime &rt;
  OpBuilder builder;
  /// Ops cut off by a new terminator. They may still be used by blocks that
  /// just became unreachable, so they are destroyed only after those are gone.
  std::vector<Operation *> graveyard;
  bool needsVM = false;
  /// Set when the rest of the current block was cut off.
  bool blockTruncated = false;

  Folder(MLIRContext *context, const Runtime &rt)
      : rt(rt), builder(context) {}

  Value boolConst(Operation *op, bool value) {
    VALUE object = value ? Qtrue : Qfalse;
    return createConst(builder, op->getLoc(), "Value", object,
                       Ty::fromImmediate(object));
  }
  Value cboolConst(Operation *op, bool value) {
    return createConst(builder, op->getLoc(), "CBool", value,
                       Ty::fromCBool(value));
  }
  Value cint64Const(Operation *op, int64_t value) {
    return createConst(builder, op->getLoc(), "CInt64",
                       static_cast<uint64_t>(value),
                       Ty::fromCInt(types::CInt64, value));
  }
  Value fixnumConst(Operation *op, int64_t value) {
    return createConst(builder, op->getLoc(), "Value", intToFixnum(value),
                       Ty::fixnum(value));
  }

  /// `make_equal_to(op, value)` and drop `op`.
  void replaceWith(Operation *op, Value value) {
    op->getResult(0).replaceAllUsesWith(value);
    op->erase();
  }

  /// Everything from `op` to the end of its block is now dead.
  void truncateFrom(Operation *op) {
    Block *block = op->getBlock();
    while (&block->back() != op) {
      graveyard.push_back(&block->back());
      block->back().remove();
    }
    graveyard.push_back(op);
    op->remove();
    blockTruncated = true;
  }

  void replaceTerminator(Operation *op, Operation *replacement) {
    (void)replacement;
    op->erase();
  }

  void vmNeeded(Operation *op, StringRef what) {
    op->emitError("fold_constants needs the live VM: ") << what;
    needsVM = true;
  }

  /// Replace `op` with what the VM says it evaluates to, if the VM is there
  /// and can tell. `what` is a zjit_mlir_fold.
  void foldWithVM(Operation *op, int what, uint64_t a, int64_t b,
                  StringRef description) {
    const zjit_mlir_vm *vm = rt.getVM();
    if (!vm)
      return vmNeeded(op, description);
    zjit_mlir_const constant;
    if (!vm->fold(what, a, b, &constant))
      return;
    StringRef kind = constant.kind == ZJIT_MLIR_CONST_VALUE    ? "Value"
                     : constant.kind == ZJIT_MLIR_CONST_CINT64 ? "CInt64"
                                                               : "CShape";
    Ty ty(constant.type_bits, static_cast<Spec>(constant.spec_kind),
          constant.spec_value);
    replaceWith(op, createConst(builder, op->getLoc(), kind,
                                static_cast<uint64_t>(constant.bits), ty));
  }

  /// `fold_fixnum_bop`: replace `op` with a constant if `result` is a fixnum.
  void foldFixnum(Operation *op, std::optional<int64_t> result) {
    if (result && inFixnumRange(*result))
      replaceWith(op, fixnumConst(op, *result));
  }

  void visit(Operation *op);
  void visitFixnumArith(Operation *op);
};

void Folder::visitFixnumArith(Operation *op) {
  Value left = op->getOperand(0);
  Value right = op->getOperand(1);
  std::optional<int64_t> l = typeOf(left).fixnumValue();
  std::optional<int64_t> r = typeOf(right).fixnumValue();
  int64_t result;

  if (llvm::isa<FixnumAddOp>(op)) {
    if (l == 0)
      return replaceWith(op, right);
    if (r == 0)
      return replaceWith(op, left);
    if (l && r && !__builtin_add_overflow(*l, *r, &result))
      foldFixnum(op, result);
  } else if (llvm::isa<FixnumSubOp>(op)) {
    if (r == 0)
      return replaceWith(op, left);
    if (l && r && !__builtin_sub_overflow(*l, *r, &result))
      foldFixnum(op, result);
  } else if (llvm::isa<FixnumMultOp>(op)) {
    if (l == 1)
      return replaceWith(op, right);
    if (r == 1)
      return replaceWith(op, left);
    if (l && r) {
      if (!__builtin_mul_overflow(*l, *r, &result))
        foldFixnum(op, result);
    } else if (l == 0 || r == 0) {
      foldFixnum(op, 0);
    }
  } else if (llvm::isa<FixnumDivOp>(op)) {
    if (r == 1)
      return replaceWith(op, left);
    // Strength-reduce division by a power of two to an arithmetic right
    // shift. Both round the quotient towards negative infinity.
    if (!l && r && isPowerOfTwo(*r)) {
      Value shift = fixnumConst(op, llvm::countr_zero(static_cast<uint64_t>(*r)));
      Operation *replacement = createOp(
          builder, op->getLoc(), FixnumRShiftOp::getOperationName(),
          {left, shift}, {ValType::get(builder.getContext(), types::Fixnum)});
      return replaceWith(op, replacement->getResult(0));
    }
    if (l && r) {
      if (*l == FixnumMin && *r == -1)
        return; // Avoid Fixnum overflow
      if (*r == 0)
        return; // Avoid divide by zero
      foldFixnum(op, floorDiv(*l, *r));
    }
  } else if (llvm::isa<FixnumModOp>(op)) {
    // Strength-reduce modulo by a power of two to a bitwise AND. The result
    // of Integer#% is in [0, d), which matches two's complement AND.
    if (!l && r && isPowerOfTwo(*r)) {
      Value mask = fixnumConst(op, *r - 1);
      Operation *replacement = createOp(
          builder, op->getLoc(), FixnumAndOp::getOperationName(), {left, mask},
          {ValType::get(builder.getContext(), types::Fixnum)});
      return replaceWith(op, replacement->getResult(0));
    }
    if (l && r && *r != 0)
      foldFixnum(op, floorMod(*l, *r));
  } else if (l && r) {
    if (llvm::isa<FixnumXorOp>(op))
      foldFixnum(op, *l ^ *r);
    else if (llvm::isa<FixnumAndOp>(op))
      foldFixnum(op, *l & *r);
    else if (llvm::isa<FixnumOrOp>(op))
      foldFixnum(op, *l | *r);
    else if (llvm::isa<FixnumEqOp>(op))
      replaceWith(op, boolConst(op, *l == *r));
    else if (llvm::isa<FixnumLtOp>(op))
      replaceWith(op, boolConst(op, *l < *r));
    else if (llvm::isa<FixnumLeOp>(op))
      replaceWith(op, boolConst(op, *l <= *r));
    else if (llvm::isa<FixnumGtOp>(op))
      replaceWith(op, boolConst(op, *l > *r));
    else if (llvm::isa<FixnumGeOp>(op))
      replaceWith(op, boolConst(op, *l >= *r));
  }
}

void Folder::visit(Operation *op) {
  // New ops go where the old one was.
  builder.setInsertionPoint(op);

  if (auto guard = llvm::dyn_cast<GuardTypeOp>(op)) {
    if (typeOf(guard.getVal()).isSubtype(rt, guard.getGuardType().getTy()))
      replaceWith(op, guard.getVal());
    return;
  }
  if (auto refine = llvm::dyn_cast<RefineTypeOp>(op)) {
    if (typeOf(refine.getVal()).isSubtype(rt, refine.getNewType().getTy()))
      replaceWith(op, refine.getVal());
    return;
  }
  if (auto load = llvm::dyn_cast<LoadFieldOp>(op)) {
    // ZJIT folds the shape of a frozen object with a stable ivar layout.
    Ty returnType =
        llvm::cast<ValType>(
            op->getAttrOfType<TypeAttr>("return_type").getValue())
            .getTy();
    std::optional<VALUE> recv = typeOf(load.getRecv()).rubyObject();
    if (returnType.isSubtypeOfBits(bits::CShape) && load.getOffset() >= 0 &&
        recv)
      foldWithVM(op, ZJIT_MLIR_FOLD_SHAPE, *recv, load.getOffset(),
                 "shape of a known object");
    return;
  }
  if (auto barrier = llvm::dyn_cast<WriteBarrierOp>(op)) {
    // The write barrier does nothing for immediates.
    if (typeOf(barrier.getVal()).isSubtypeOfBits(bits::Immediate))
      op->erase();
    return;
  }
  if (auto length = llvm::dyn_cast<ArrayLengthOp>(op)) {
    if (std::optional<VALUE> array = typeOf(length.getArray()).rubyObject())
      foldWithVM(op, ZJIT_MLIR_FOLD_ARRAY_LENGTH, *array, 0,
                 "length of a known array");
    return;
  }
  if (auto unbox = llvm::dyn_cast<UnboxFixnumOp>(op)) {
    if (std::optional<int64_t> value = typeOf(unbox.getVal()).fixnumValue())
      replaceWith(op, cint64Const(op, *value));
    return;
  }
  if (llvm::isa<GuardGreaterEqOp, GuardLessOp>(op)) {
    Value left = op->getOperand(0);
    std::optional<int64_t> l = typeOf(left).cint64Value();
    std::optional<int64_t> r = typeOf(op->getOperand(1)).cint64Value();
    if (!l || !r)
      return;
    bool passes = llvm::isa<GuardGreaterEqOp>(op) ? *l >= *r : *l < *r;
    if (passes)
      return replaceWith(op, left);
    // The guard always fails: everything after it is unreachable.
    llvm::SmallVector<NamedAttribute, 1> attrs;
    std::string payload = sideExitPayload(op);
    if (!payload.empty())
      attrs.push_back(
          builder.getNamedAttr("payload", builder.getStringAttr(payload)));
    // In process, the caller still has the guard and takes the reason from it
    if (Attribute id = op->getAttr("id"))
      attrs.push_back(builder.getNamedAttr("from", id));
    createOp(builder, op->getLoc(), SideExitOp::getOperationName(),
             {op->getOperand(2)}, {}, attrs);
    truncateFrom(op);
    return;
  }
  if (auto guard = llvm::dyn_cast<GuardBitEqualsOp>(op)) {
    if (hasValue(typeOf(guard.getVal()), guard.getExpected().getTy(), rt))
      replaceWith(op, guard.getVal());
    return;
  }
  if (auto isA = llvm::dyn_cast<IsAOp>(op)) {
    Ty classType = typeOf(isA.getKlass());
    if (!classType.isSubtypeOfBits(bits::Class))
      return;
    std::optional<VALUE> classValue = classType.rubyObject();
    if (!classValue)
      return;
    Ty valType = typeOf(isA.getVal());
    Ty theClass = Ty::fromClassInexact(rt, *classValue);
    if (valType.isSubtype(rt, theClass))
      replaceWith(op, boolConst(op, true));
    else if (!valType.couldBe(rt, theClass))
      replaceWith(op, boolConst(op, false));
    return;
  }
  if (auto equal = llvm::dyn_cast<StringEqualOp>(op)) {
    // If both operands are the same SSA value, String#== is true.
    if (equal.getLeft() == equal.getRight())
      replaceWith(op, boolConst(op, true));
    else if (typeOf(equal.getLeft()).rubyObject() &&
             typeOf(equal.getRight()).rubyObject())
      foldWithVM(op, ZJIT_MLIR_FOLD_STRING_EQUAL,
                 *typeOf(equal.getLeft()).rubyObject(),
                 static_cast<int64_t>(*typeOf(equal.getRight()).rubyObject()),
                 "contents of two known strings");
    return;
  }
  if (auto equal = llvm::dyn_cast<IsBitEqualOp>(op)) {
    if (isBitEqual(equal.getLeft(), equal.getRight()))
      replaceWith(op, cboolConst(op, true));
    else if (isBitNotEqual(equal.getLeft(), equal.getRight(), rt))
      replaceWith(op, cboolConst(op, false));
    return;
  }
  if (llvm::isa<FixnumAddOp, FixnumSubOp, FixnumMultOp, FixnumDivOp,
                FixnumModOp, FixnumXorOp, FixnumAndOp, FixnumOrOp, FixnumEqOp,
                FixnumLtOp, FixnumLeOp, FixnumGtOp, FixnumGeOp>(op))
    return visitFixnumArith(op);
  if (llvm::isa<ArrayArefOp, ArrayArefCheckedOp>(op)) {
    Ty arrayType = typeOf(op->getOperand(0));
    Ty indexType = typeOf(op->getOperand(1));
    if (arrayType.rubyObjectKnown() &&
        indexType.isSubtypeOfBits(bits::CInt64) && indexType.cint64Value())
      foldWithVM(op,
                 llvm::isa<ArrayArefOp>(op) ? ZJIT_MLIR_FOLD_ARRAY_AREF
                                            : ZJIT_MLIR_FOLD_ARRAY_AREF_CHECKED,
                 *arrayType.rubyObject(), *indexType.cint64Value(),
                 "element of a known array");
    return;
  }
  if (auto aref = llvm::dyn_cast<HashArefOp>(op)) {
    if (typeOf(aref.getHash()).rubyObject() &&
        typeOf(aref.getKey()).rubyObject())
      foldWithVM(op, ZJIT_MLIR_FOLD_HASH_AREF,
                 *typeOf(aref.getHash()).rubyObject(),
                 static_cast<int64_t>(*typeOf(aref.getKey()).rubyObject()),
                 "lookup in a known hash");
    return;
  }
  if (auto adjust = llvm::dyn_cast<AdjustBoundsOp>(op)) {
    Ty indexType = typeOf(adjust.getIndex());
    // If index is known nonnegative, there are no bounds to adjust.
    if (indexType.knownNonnegative())
      return replaceWith(op, adjust.getIndex());
    std::optional<int64_t> index = indexType.cint64Value();
    std::optional<int64_t> length = typeOf(adjust.getLength()).cint64Value();
    // index is negative and length is nonnegative, so this cannot overflow.
    if (index && length)
      replaceWith(op, cint64Const(op, *index + *length));
    return;
  }
  if (auto test = llvm::dyn_cast<TestOp>(op)) {
    Ty valType = typeOf(test.getVal());
    if (valType.isKnownFalsy())
      replaceWith(op, cboolConst(op, false));
    else if (valType.isKnownTruthy())
      replaceWith(op, cboolConst(op, true));
    else if (auto box = test.getVal().getDefiningOp<BoxBoolOp>())
      replaceWith(op, box.getVal());
    return;
  }
  if (auto negate = llvm::dyn_cast<BoolNegateOp>(op)) {
    Ty valType = typeOf(negate.getVal());
    if (valType.isKnownFalsy())
      replaceWith(op, boolConst(op, true));
    else if (valType.isKnownTruthy())
      replaceWith(op, boolConst(op, false));
    return;
  }
  if (auto box = llvm::dyn_cast<BoxBoolOp>(op)) {
    Ty valType = typeOf(box.getVal());
    if (valType.isSubtype(rt, Ty::fromCBool(true))) {
      replaceWith(op, boolConst(op, true));
    } else if (valType.isSubtype(rt, Ty::fromCBool(false))) {
      replaceWith(op, boolConst(op, false));
    } else if (auto test = box.getVal().getDefiningOp<TestOp>()) {
      // Test+BoxBool of something that is already true or false is the
      // thing itself.
      if (typeOf(test.getVal()).isSubtypeOfBits(bits::BoolExact))
        replaceWith(op, test.getVal());
    }
    return;
  }
  if (auto branch = llvm::dyn_cast<CondBranchOp>(op)) {
    Ty valType = typeOf(branch.getVal());
    if (valType.isSubtype(rt, Ty::fromCBool(true)))
      replaceTerminator(op, createJump(builder, op->getLoc(), {op, 0}));
    else if (valType.isSubtype(rt, Ty::fromCBool(false)))
      replaceTerminator(op, createJump(builder, op->getLoc(), {op, 1}));
    return;
  }
  if (auto branch = llvm::dyn_cast<CondBranchHasTypeOp>(op)) {
    // Matches the treatment of CondBranchHasType in type inference.
    Ty valType = typeOf(branch.getVal());
    Ty expected = branch.getExpected().getTy();
    if (valType.isEmpty())
      replaceTerminator(op, createOp(builder, op->getLoc(),
                                     UnreachableOp::getOperationName(), {}));
    else if (valType.isSubtype(rt, expected))
      replaceTerminator(op, createJump(builder, op->getLoc(), {op, 0}));
    else if (!valType.couldBe(rt, expected))
      replaceTerminator(op, createJump(builder, op->getLoc(), {op, 1}));
    return;
  }
  if (auto branch = llvm::dyn_cast<CondBranchTestOp>(op)) {
    Ty valType = typeOf(branch.getVal());
    if (valType.isEmpty()) {
      replaceTerminator(op, createOp(builder, op->getLoc(),
                                     UnreachableOp::getOperationName(), {}));
    } else if (valType.isKnownTruthy()) {
      replaceTerminator(op, createJump(builder, op->getLoc(), {op, 0}));
    } else if (!valType.couldBeBits(bits::Truthy)) {
      replaceTerminator(op, createJump(builder, op->getLoc(), {op, 1}));
    } else if (auto box = branch.getVal().getDefiningOp<BoxBoolOp>()) {
      // Testing a boxed CBool is the same as branching on the CBool itself.
      llvm::SmallVector<Value, 4> operands(op->getOperands());
      operands[0] = box.getVal();
      replaceTerminator(
          op, createOp(builder, op->getLoc(), CondBranchOp::getOperationName(),
                       operands, {},
                       {builder.getNamedAttr(
                           "operandSegmentSizes",
                           op->getAttr("operandSegmentSizes"))},
                       {op->getSuccessor(0), op->getSuccessor(1)}));
    }
    return;
  }
}

} // namespace

LogicalResult foldConstants(FuncOp func, const Runtime &rt) {
  Folder folder(func.getContext(), rt);
  // TODO(max): Determine if it's worth it for us to reflow types after each
  // branch simplification.
  for (Block *block : reversePostOrder(func)) {
    for (Operation &op : llvm::make_early_inc_range(*block)) {
      folder.visit(&op);
      if (folder.needsVM)
        return failure();
      if (folder.blockTruncated)
        break;
    }
    folder.blockTruncated = false;
  }

  // Folding branches and failing guards made some blocks unreachable. Erase
  // them before the ops that were cut off, which they may still use.
  for (Operation *op : folder.graveyard)
    op->dropAllReferences();
  pruneUnreachableBlocks(func);
  for (Operation *op : folder.graveyard)
    op->destroy();
  return success();
}

} // namespace zjit
