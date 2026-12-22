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
/// Names the values and blocks of the optimized function in terms of the
/// input, which is all the caller knows about.
class Describer {
public:
  /// Record where the blocks and their parameters are, before any pass runs.
  /// The passes never create blocks or parameters, so a pointer seen here
  /// cannot later come to mean something else.
  explicit Describer(FuncOp func) {
    unsigned blockIndex = 0;
    for (Block &block : func.getBody()) {
      blocks[&block] = blockIndex;
      for (BlockArgument arg : block.getArguments())
        params[arg] = {blockIndex, arg.getArgNumber()};
      blockIndex++;
    }
  }

  bool describe(FuncOp func, raw_ostream &os, std::string &error) {
    // Number the new ops first, since a use can come before its definition
    // in layout order.
    unsigned numNew = 0;
    for (Block &block : func.getBody())
      for (Operation &op : block)
        if (!originOf(&op) && op.getNumResults() == 1)
          newOps[&op] = numNew++;

    for (Block &block : func.getBody()) {
      auto blockIt = blocks.find(&block);
      if (blockIt == blocks.end()) {
        error = "the passes created a block";
        return false;
      }
      os << "B " << blockIt->second << " " << block.getNumArguments();
      for (BlockArgument arg : block.getArguments()) {
        os << " ";
        if (!value(arg, os, error))
          return false;
      }
      os << "\n";
      for (Operation &op : block)
        if (!operation(&op, os, error))
          return false;
    }
    return true;
  }

private:
  static std::optional<int64_t> originOf(Operation *op) {
    if (auto id = op->getAttrOfType<IntegerAttr>("id"))
      return id.getInt();
    return std::nullopt;
  }

  bool value(Value v, raw_ostream &os, std::string &error) {
    if (auto arg = llvm::dyn_cast<BlockArgument>(v)) {
      auto it = params.find(arg);
      if (it == params.end()) {
        error = "the passes created a block parameter";
        return false;
      }
      os << "p" << it->second.first << "." << it->second.second;
      return true;
    }
    Operation *def = v.getDefiningOp();
    if (std::optional<int64_t> id = originOf(def))
      os << "v" << *id;
    else
      os << "n" << newOps.lookup(def);
    return true;
  }

  bool operation(Operation *op, raw_ostream &os, std::string &error) {
    StringRef name = op->getName().getStringRef();
    name.consume_front("zjit.");
    os << "O " << name << " ";
    std::optional<int64_t> id = originOf(op);
    if (id)
      os << "v" << *id;
    else if (op->getNumResults() == 1)
      os << "n" << newOps.lookup(op);
    else
      os << "-";

    os << " " << op->getNumOperands();
    for (Value operand : op->getOperands()) {
      os << " ";
      if (!value(operand, os, error))
        return false;
    }

    os << " " << op->getNumSuccessors();
    bool carriesArgs = !llvm::isa<EntriesOp>(op);
    for (unsigned i = 0, e = op->getNumSuccessors(); i < e; i++) {
      auto it = blocks.find(op->getSuccessor(i));
      if (it == blocks.end()) {
        error = "the passes created a block";
        return false;
      }
      os << " " << it->second << " "
         << (carriesArgs ? Edge{op, i}.numArgs() : 0);
    }

    if (!id) {
      if (llvm::isa<ConstOp>(op)) {
        os << " kind " << op->getAttrOfType<StringAttr>("kind").getValue()
           << " value " << op->getAttrOfType<IntegerAttr>("value").getInt();
      } else if (auto from = op->getAttrOfType<IntegerAttr>("from")) {
        os << " from " << from.getInt();
      }
    }
    os << "\n";
    return true;
  }

  llvm::DenseMap<Block *, unsigned> blocks;
  llvm::DenseMap<Value, std::pair<unsigned, unsigned>> params;
  llvm::DenseMap<Operation *, unsigned> newOps;
};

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

  Describer describer(func);
  if (failed(runPipeline(func, rt)))
    return fail("pipeline failed");
  if (failed(verify(*module)))
    return fail("the optimized function does not verify");

  std::string error;
  llvm::raw_string_ostream os(out);
  if (!describer.describe(func, os, error)) {
    out.clear();
    return fail(error);
  }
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
