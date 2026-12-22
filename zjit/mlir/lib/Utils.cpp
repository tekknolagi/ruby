//===- Utils.cpp - Helpers shared by the pass ports -----------------------===//

#include "Utils.h"
#include "llvm/ADT/DenseSet.h"

using namespace mlir;

namespace zjit {

Effect effectsOf(Operation *op) {
  if (auto iface = llvm::dyn_cast<EffectOpInterface>(op))
    return iface.getEffects();
  llvm::report_fatal_error("op has no effects: " +
                           op->getName().getStringRef());
}

std::vector<Block *> reversePostOrder(FuncOp func) {
  std::vector<Block *> result;
  if (func.getBody().empty())
    return result;
  llvm::DenseSet<Block *> seen;
  // (block, visit self?)
  std::vector<std::pair<Block *, bool>> stack;
  stack.push_back({&func.getBody().front(), false});
  while (!stack.empty()) {
    auto [block, visitSelf] = stack.back();
    stack.pop_back();
    if (visitSelf) {
      result.push_back(block);
      continue;
    }
    if (!seen.insert(block).second)
      continue;
    stack.push_back({block, true});
    if (block->empty())
      continue;
    for (Block *successor : block->back().getSuccessors())
      stack.push_back({successor, false});
  }
  std::reverse(result.begin(), result.end());
  return result;
}

Value chase(Value value) {
  while (Operation *def = value.getDefiningOp()) {
    if (!llvm::isa<GuardTypeOp, GuardBitEqualsOp, GuardAnyBitSetOp,
                   GuardNoBitsSetOp, GuardNotNullOp, RefineTypeOp>(def))
      break;
    value = def->getOperand(0);
  }
  return value;
}

static llvm::ArrayRef<int32_t> segmentSizes(Operation *op) {
  return op->getAttrOfType<DenseI32ArrayAttr>("operandSegmentSizes")
      .asArrayRef();
}

unsigned Edge::argStart() const {
  if (llvm::isa<JumpOp>(terminator))
    return 0;
  // val, trueArgs, falseArgs
  llvm::ArrayRef<int32_t> sizes = segmentSizes(terminator);
  return successorIndex == 0 ? sizes[0] : sizes[0] + sizes[1];
}

unsigned Edge::numArgs() const {
  if (llvm::isa<JumpOp>(terminator))
    return terminator->getNumOperands();
  return segmentSizes(terminator)[1 + successorIndex];
}

std::vector<Value> Edge::args() const {
  std::vector<Value> result;
  for (unsigned i = 0, e = numArgs(); i < e; ++i)
    result.push_back(arg(i));
  return result;
}

void Edge::eraseArg(unsigned i) const {
  unsigned operandIndex = argStart() + i;
  terminator->eraseOperand(operandIndex);
  if (llvm::isa<JumpOp>(terminator))
    return;
  llvm::SmallVector<int32_t, 3> sizes(segmentSizes(terminator));
  sizes[1 + successorIndex]--;
  terminator->setAttr(
      "operandSegmentSizes",
      DenseI32ArrayAttr::get(terminator->getContext(), sizes));
}

llvm::SmallVector<Edge, 2> outgoingEdges(Block *block) {
  llvm::SmallVector<Edge, 2> edges;
  if (block->empty())
    return edges;
  Operation *terminator = &block->back();
  if (llvm::isa<JumpOp>(terminator)) {
    edges.push_back({terminator, 0});
  } else if (llvm::isa<CondBranchOp, CondBranchTestOp, CondBranchHasTypeOp>(
                 terminator)) {
    edges.push_back({terminator, 0});
    edges.push_back({terminator, 1});
  }
  return edges;
}

InProcessState *zjit::inProcess = nullptr;

InProcessState::InProcessState(FuncOp func) {
  unsigned blockIndex = 0;
  for (Block &block : func.getBody()) {
    blocks[&block] = blockIndex;
    for (BlockArgument arg : block.getArguments())
      params[arg] = {blockIndex, arg.getArgNumber()};
    blockIndex++;
  }
}

std::string InProcessState::nameOf(Operation *op) const {
  int64_t id = op->getAttrOfType<IntegerAttr>("id").getInt();
  return id >= 0 ? "v" + std::to_string(id) : "n" + std::to_string(-id - 1);
}

std::string InProcessState::nameOf(Value value) const {
  if (llvm::isa<BlockArgument>(value)) {
    std::pair<unsigned, unsigned> param = params.lookup(value);
    return "p" + std::to_string(param.first) + "." +
           std::to_string(param.second);
  }
  return nameOf(value.getDefiningOp());
}

void zjit::replaceAllUses(Value from, Value to) {
  if (inProcess)
    inProcess->replacements.push_back(
        {inProcess->nameOf(from), inProcess->nameOf(to)});
  from.replaceAllUsesWith(to);
}

Operation *createOp(OpBuilder &builder, Location loc, StringRef name,
                    llvm::ArrayRef<Value> operands,
                    llvm::ArrayRef<Type> resultTypes,
                    llvm::ArrayRef<NamedAttribute> attrs,
                    llvm::ArrayRef<Block *> successors) {
  OperationState state(loc, name);
  state.addOperands(operands);
  state.addTypes(resultTypes);
  state.addAttributes(attrs);
  if (inProcess)
    state.addAttribute("id", builder.getI64IntegerAttr(
                                 -static_cast<int64_t>(++inProcess->numNewOps)));
  for (Block *successor : successors)
    state.addSuccessors(successor);
  return builder.create(state);
}

Value createConst(OpBuilder &builder, Location loc, StringRef kind,
                  uint64_t value, Ty ty) {
  Type type = ValType::get(builder.getContext(), ty);
  Operation *op = createOp(
      builder, loc, ConstOp::getOperationName(), {}, {type},
      {builder.getNamedAttr("kind", builder.getStringAttr(kind)),
       builder.getNamedAttr(
           "value", builder.getI64IntegerAttr(static_cast<int64_t>(value))),
       builder.getNamedAttr("return_type", TypeAttr::get(type))});
  return op->getResult(0);
}

Operation *createJump(OpBuilder &builder, Location loc, Edge edge) {
  return createOp(builder, loc, JumpOp::getOperationName(), edge.args(), {}, {},
                  {edge.target()});
}

} // namespace zjit
