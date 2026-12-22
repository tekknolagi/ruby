//===- InProcess.cpp - Run the passes inside ZJIT -------------------------===//

#include "ZJIT/InProcess.h"
#include "Utils.h"
#include "ZJIT/Passes.h"
#include "mlir/IR/Diagnostics.h"
#include "mlir/IR/Verifier.h"

using namespace mlir;
using namespace zjit;

static MLIRContext &context() {
  // ZJIT compiles one function at a time while holding the VM lock
  static MLIRContext *instance = [] {
    auto *context = new MLIRContext(MLIRContext::Threading::DISABLED);
    context->loadDialect<ZJITDialect>();
    return context;
  }();
  return *instance;
}

struct zjit_mlir_function {
  Runtime rt;
  /// The `zjit.func`. It is not in a module.
  Operation *func = nullptr;
  std::vector<Block *> blocks;
  /// By instruction id
  std::vector<Value> values;
  InProcessState state;
  llvm::StringMap<OperationName> opNames;
  std::vector<int64_t> description;
  std::string error;

  ~zjit_mlir_function() {
    if (func)
      func->destroy();
  }

  Type type(const zjit_mlir_type &type) {
    if (type.spec_kind == ZJIT_MLIR_STATE_TYPE)
      return StateType::get(&context());
    return ValType::get(&context(), Ty(type.bits,
                                       static_cast<Spec>(type.spec_kind),
                                       type.spec_value));
  }

  void define(uint32_t id, Value value) {
    if (values.size() <= id)
      values.resize(id + 1);
    values[id] = value;
  }

  int fail(const Twine &what) {
    error = what.str();
    return 1;
  }

  int addOp(uint32_t blockIndex, const zjit_mlir_op &op);
  int optimize();
  void describe();
};

int zjit_mlir_function::addOp(uint32_t blockIndex, const zjit_mlir_op &op) {
  MLIRContext &ctx = context();
  Builder builder(&ctx);
  if (blockIndex >= blocks.size())
    return fail("no such block");

  StringRef name(op.name, op.name_length);
  auto nameIt = opNames.find(name);
  if (nameIt == opNames.end())
    nameIt = opNames.try_emplace(name, ("zjit." + name).str(), &ctx).first;
  OperationState opState(UnknownLoc::get(&ctx), nameIt->second);

  for (size_t i = 0; i < op.num_operands; i++) {
    uint32_t id = op.operands[i];
    if (id >= values.size() || !values[id])
      return fail("operand of " + name + " used before its definition");
    opState.operands.push_back(values[id]);
  }
  for (size_t i = 0; i < op.num_successors; i++) {
    if (op.successors[i] >= blocks.size())
      return fail("no such successor");
    opState.addSuccessors(blocks[op.successors[i]]);
  }
  if (op.has_result)
    opState.addTypes(type(op.result_type));

  opState.addAttribute("id", builder.getI64IntegerAttr(op.id));
  for (size_t i = 0; i < op.num_attrs; i++) {
    const zjit_mlir_attr &attr = op.attrs[i];
    Attribute value;
    switch (attr.kind) {
    case ZJIT_MLIR_ATTR_INT:
      value = builder.getI64IntegerAttr(attr.integer);
      break;
    case ZJIT_MLIR_ATTR_INT32:
      value = builder.getI32IntegerAttr(static_cast<int32_t>(attr.integer));
      break;
    case ZJIT_MLIR_ATTR_BOOL:
      value = builder.getBoolAttr(attr.integer != 0);
      break;
    case ZJIT_MLIR_ATTR_STRING:
      value = builder.getStringAttr(StringRef(attr.string, attr.string_length));
      break;
    case ZJIT_MLIR_ATTR_TYPE:
      value = TypeAttr::get(type(attr.type));
      break;
    case ZJIT_MLIR_ATTR_INT32_ARRAY:
      value = builder.getDenseI32ArrayAttr(
          llvm::ArrayRef<int32_t>(attr.array, attr.array_length));
      break;
    default:
      return fail("bad attribute kind");
    }
    opState.addAttribute(StringRef(attr.name, attr.name_length), value);
  }

  Operation *created = Operation::create(opState);
  blocks[blockIndex]->push_back(created);
  if (op.has_result)
    define(op.id, created->getResult(0));
  return 0;
}

int zjit_mlir_function::optimize() {
  std::string diagnostics;
  ScopedDiagnosticHandler handler(&context(), [&](Diagnostic &diagnostic) {
    if (!diagnostics.empty())
      diagnostics += "; ";
    diagnostics += diagnostic.str();
    return success();
  });

  inProcess = &state;
  LogicalResult result = runPipeline(llvm::cast<FuncOp>(func), rt);
  inProcess = nullptr;
  if (failed(result))
    return fail("pipeline failed: " + diagnostics);
  if (failed(verify(func)))
    return fail("the optimized function does not verify: " + diagnostics);
  describe();
  return error.empty() ? 0 : 1;
}

void zjit_mlir_function::describe() {
  std::vector<int64_t> &out = description;
  FuncOp funcOp = llvm::cast<FuncOp>(func);
  out.push_back(state.numNewOps);
  out.push_back(std::distance(funcOp.getBody().begin(), funcOp.getBody().end()));
  out.push_back(state.replacements.size());

  for (Block &block : funcOp.getBody()) {
    out.push_back(state.blocks.lookup(&block));
    out.push_back(block.getNumArguments());
    for (BlockArgument arg : block.getArguments())
      out.push_back(state.idOf(arg));
    out.push_back(std::distance(block.begin(), block.end()));

    for (Operation &op : block) {
      int64_t id = state.idOf(&op);
      out.push_back(id);
      int64_t kind = -1, a = 0, b = 0;
      if (id < 0) {
        if (llvm::isa<ConstOp>(op)) {
          kind = ZJIT_MLIR_NEW_CONST;
          a = llvm::StringSwitch<int64_t>(
                  op.getAttrOfType<StringAttr>("kind").getValue())
                  .Case("Value", ZJIT_MLIR_CONST_VALUE)
                  .Case("CInt64", ZJIT_MLIR_CONST_CINT64)
                  .Case("CShape", ZJIT_MLIR_CONST_CSHAPE)
                  .Case("CBool", ZJIT_MLIR_CONST_CBOOL)
                  .Default(-1);
          b = op.getAttrOfType<IntegerAttr>("value").getInt();
        } else if (llvm::isa<FixnumRShiftOp>(op)) {
          kind = ZJIT_MLIR_NEW_FIXNUM_RSHIFT;
        } else if (llvm::isa<FixnumAndOp>(op)) {
          kind = ZJIT_MLIR_NEW_FIXNUM_AND;
        } else if (llvm::isa<JumpOp>(op)) {
          kind = ZJIT_MLIR_NEW_JUMP;
        } else if (llvm::isa<CondBranchOp>(op)) {
          kind = ZJIT_MLIR_NEW_COND_BRANCH;
        } else if (llvm::isa<UnreachableOp>(op)) {
          kind = ZJIT_MLIR_NEW_UNREACHABLE;
        } else if (llvm::isa<SideExitOp>(op)) {
          kind = ZJIT_MLIR_NEW_SIDE_EXIT;
          auto from = op.getAttrOfType<IntegerAttr>("from");
          a = from ? from.getInt() : -1;
        }
        if (kind < 0 || a < 0) {
          error = ("the passes created a " + op.getName().getStringRef() +
                   " that ZJIT cannot rebuild")
                      .str();
          return;
        }
      }
      out.push_back(kind);

      out.push_back(op.getNumOperands());
      for (Value operand : op.getOperands())
        out.push_back(state.idOf(operand));

      out.push_back(op.getNumSuccessors());
      bool carriesArgs = !llvm::isa<EntriesOp>(op);
      for (unsigned i = 0, e = op.getNumSuccessors(); i < e; i++) {
        out.push_back(state.blocks.lookup(op.getSuccessor(i)));
        out.push_back(carriesArgs ? Edge{&op, i}.numArgs() : 0);
      }
      out.push_back(a);
      out.push_back(b);
    }
  }
  for (const auto &[from, to] : state.replacements) {
    out.push_back(from);
    out.push_back(to);
  }
}

zjit_mlir_function *zjit_mlir_function_new(const zjit_mlir_vm *vm,
                                           int has_ever_inlined) {
  MLIRContext &ctx = context();
  Builder builder(&ctx);
  auto *function = new zjit_mlir_function;
  function->rt.setVM(vm);
  OperationState state(UnknownLoc::get(&ctx), FuncOp::getOperationName());
  state.addAttribute("name", builder.getStringAttr(""));
  state.addAttribute("has_ever_inlined",
                     builder.getBoolAttr(has_ever_inlined != 0));
  state.addRegion();
  function->func = Operation::create(state);
  return function;
}

void zjit_mlir_function_free(zjit_mlir_function *function) { delete function; }

void zjit_mlir_set_builtin(zjit_mlir_function *function, const char *name,
                           size_t name_length, uint64_t klass) {
  function->rt.setBuiltin(StringRef(name, name_length), klass);
}

void zjit_mlir_add_block(zjit_mlir_function *function,
                         const uint32_t *param_ids,
                         const zjit_mlir_type *param_types, size_t num_params) {
  Block *block = new Block;
  function->func->getRegion(0).push_back(block);
  function->state.blocks[block] = function->blocks.size();
  function->blocks.push_back(block);
  for (size_t i = 0; i < num_params; i++) {
    Value param = block->addArgument(function->type(param_types[i]),
                                     UnknownLoc::get(&context()));
    function->state.params[param] = param_ids[i];
    function->define(param_ids[i], param);
  }
}

int zjit_mlir_add_op(zjit_mlir_function *function, uint32_t block,
                     const zjit_mlir_op *op) {
  return function->addOp(block, *op);
}

int zjit_mlir_optimize(zjit_mlir_function *function, const int64_t **result,
                       size_t *length) {
  int status = function->optimize();
  *result = function->description.data();
  *length = function->description.size();
  return status;
}

const char *zjit_mlir_error(const zjit_mlir_function *function) {
  return function->error.c_str();
}
