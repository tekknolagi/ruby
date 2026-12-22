//===- InProcess.cpp - Run the passes inside ZJIT -------------------------===//

#include "ZJIT/InProcess.h"
#include "Utils.h"
#include "ZJIT/Passes.h"
#include "mlir/IR/Diagnostics.h"
#include "mlir/IR/Verifier.h"
#include "mlir/Parser/Parser.h"
#include "llvm/Support/raw_ostream.h"
#include <cstdlib>
#include <cstring>

using namespace mlir;
using namespace zjit;

namespace {
/// Write what became of `func` in the format that InProcess.h documents.
void describe(FuncOp func, const InProcessState &state, raw_ostream &os) {
  os << "N " << state.numNewOps << "\n";
  for (Block &block : func.getBody()) {
    os << "B " << state.blocks.lookup(&block) << " " << block.getNumArguments();
    for (BlockArgument arg : block.getArguments())
      os << " " << state.nameOf(arg);
    os << "\n";
    for (Operation &op : block) {
      StringRef name = op.getName().getStringRef();
      name.consume_front("zjit.");
      os << "O " << name << " " << state.nameOf(&op);

      os << " " << op.getNumOperands();
      for (Value operand : op.getOperands())
        os << " " << state.nameOf(operand);

      os << " " << op.getNumSuccessors();
      bool carriesArgs = !llvm::isa<EntriesOp>(op);
      for (unsigned i = 0, e = op.getNumSuccessors(); i < e; i++)
        os << " " << state.blocks.lookup(op.getSuccessor(i)) << " "
           << (carriesArgs ? Edge{&op, i}.numArgs() : 0);

      if (op.getAttrOfType<IntegerAttr>("id").getInt() < 0) {
        if (llvm::isa<ConstOp>(op))
          os << " kind " << op.getAttrOfType<StringAttr>("kind").getValue()
             << " value " << op.getAttrOfType<IntegerAttr>("value").getInt();
        else if (auto from = op.getAttrOfType<IntegerAttr>("from"))
          os << " from " << from.getInt();
      }
      os << "\n";
    }
  }
  for (const auto &[from, to] : state.replacements)
    os << "E " << from << " " << to << "\n";
}

MLIRContext &context() {
  // ZJIT compiles one function at a time while holding the VM lock
  static MLIRContext *instance = [] {
    auto *context = new MLIRContext(MLIRContext::Threading::DISABLED);
    context->loadDialect<ZJITDialect>();
    return context;
  }();
  return *instance;
}

bool optimize(StringRef text, const zjit_mlir_vm *vm, std::string &out) {
  MLIRContext &ctx = context();
  std::string diagnostics;
  ScopedDiagnosticHandler handler(&ctx, [&](Diagnostic &diagnostic) {
    if (!diagnostics.empty())
      diagnostics += "; ";
    diagnostics += diagnostic.str();
    return success();
  });
  auto fail = [&](StringRef what) {
    out = what.str();
    if (!diagnostics.empty())
      out += ": " + diagnostics;
    return false;
  };

  OwningOpRef<ModuleOp> module = parseSourceString<ModuleOp>(text, &ctx);
  if (!module)
    return fail("could not parse the function");
  FuncOp func;
  for (Operation &op : *module->getBody())
    if (auto candidate = llvm::dyn_cast<FuncOp>(&op))
      func = candidate;
  if (!func)
    return fail("no zjit.func in the module");
  Runtime rt;
  rt.setVM(vm);
  if (!rt.load(*module))
    return fail("bad zjit.runtime attribute");

  for (Block &block : func.getBody())
    for (Operation &op : block)
      if (!op.getAttrOfType<IntegerAttr>("id"))
        return fail("an operation has no id");

  InProcessState state(func);
  inProcess = &state;
  LogicalResult result = runPipeline(func, rt);
  inProcess = nullptr;
  if (failed(result))
    return fail("pipeline failed");
  if (failed(verify(*module)))
    return fail("the optimized function does not verify");

  llvm::raw_string_ostream os(out);
  describe(func, state, os);
  return true;
}
} // namespace

int zjit_mlir_optimize(const char *text, size_t length, const zjit_mlir_vm *vm,
                       char **out) {
  std::string result;
  bool ok = optimize(StringRef(text, length), vm, result);
  *out = strdup(result.c_str());
  return ok ? 0 : 1;
}

void zjit_mlir_free(char *out) { free(out); }
