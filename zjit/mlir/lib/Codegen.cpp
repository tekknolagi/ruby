//===- Codegen.cpp - Native code through the LLVM dialect -----------------===//
//
// See ZJIT/Codegen.h. A function is built as an `llvm.func` in a module of its
// own, translated to LLVM IR, compiled to an object file in memory and loaded
// into the arena with RuntimeDyld.
//
//===----------------------------------------------------------------------===//

#include "ZJIT/Codegen.h"
#include "llvm/Analysis/AssumptionCache.h"
#include "llvm/ExecutionEngine/RTDyldMemoryManager.h"
#include "llvm/ExecutionEngine/RuntimeDyld.h"
#include "llvm/IR/BuiltinGCs.h"
#include "llvm/IR/DiagnosticInfo.h"
#include "llvm/IR/DiagnosticPrinter.h"
#include "llvm/IR/Dominators.h"
#include "llvm/IR/IRBuilder.h"
#include "llvm/IR/Instructions.h"
#include "llvm/IR/Intrinsics.h"
#include "llvm/IR/Operator.h"
#include "llvm/IR/Statepoint.h"
#include "llvm/IR/LegacyPassManager.h"
#include "llvm/IR/Module.h"
#include "llvm/MC/MCContext.h"
#include "llvm/MC/TargetRegistry.h"
#include "llvm/Object/ObjectFile.h"
#include "llvm/Passes/PassBuilder.h"
#include "llvm/Support/CommandLine.h"
#include "llvm/Support/TargetSelect.h"
#include "llvm/Target/TargetMachine.h"
#include "llvm/TargetParser/Host.h"
#include "llvm/Transforms/Utils/Cloning.h"
#include "llvm/Transforms/Utils/PromoteMemToReg.h"
#include "mlir/Dialect/LLVMIR/LLVMDialect.h"
#include "mlir/IR/Builders.h"
#include "mlir/IR/BuiltinOps.h"
#include "mlir/IR/Verifier.h"
#include "mlir/Target/LLVMIR/Dialect/Builtin/BuiltinToLLVMIRTranslation.h"
#include "mlir/Target/LLVMIR/Dialect/LLVMIR/LLVMToLLVMIRTranslation.h"
#include "mlir/Target/LLVMIR/Export.h"

using namespace mlir;

namespace {

/// The MLIR context functions are built in. Constants and types are uniqued
/// in it for good, so it is replaced now and then when nothing is using it.
struct Contexts {
  std::unique_ptr<MLIRContext> current;
  unsigned live = 0;
  unsigned built = 0;

  MLIRContext &acquire() {
    if (!current || (live == 0 && built >= 256)) {
      current = std::make_unique<MLIRContext>(MLIRContext::Threading::DISABLED);
      current->loadDialect<LLVM::LLVMDialect>();
      registerBuiltinDialectTranslation(*current);
      registerLLVMDialectTranslation(*current);
      built = 0;
    }
    live++;
    built++;
    return *current;
  }

  void release() { live--; }
};

Contexts &contexts() {
  static Contexts instance;
  return instance;
}

/// LLVM's code generator for this machine, one per optimization level.
llvm::TargetMachine *targetMachine(int optLevel, std::string &error) {
  static bool initialized = [] {
    llvm::InitializeNativeTarget();
    llvm::InitializeNativeTargetAsmPrinter();
    llvm::InitializeNativeTargetAsmParser();
    llvm::linkAllBuiltinGCs();
    // Frame map values go to a call in registers, like any other operand. The
    // register allocator points the map at the stack slot of a value that it
    // spills over the call, and spills the others there.
    // Without this, instruction selection stores every value at every call.
    // A value in a register at such a call counts as needed after it, and the
    // call saves no register, so the allocator has to fold all of them into
    // stack slots: it must not rematerialize one into a register instead.
    auto &options = llvm::cl::getRegisteredOptions();
    for (const char *name :
         {"use-registers-for-deopt-values", "restrict-statepoint-remat"}) {
      auto option = options.find(name);
      if (option != options.end())
        option->second->addOccurrence(1, option->first, "true");
    }
    return true;
  }();
  (void)initialized;
  static std::unique_ptr<llvm::TargetMachine> machines[4];
  optLevel = std::clamp(optLevel, 0, 3);
  if (machines[optLevel])
    return machines[optLevel].get();

  llvm::Triple triple(llvm::sys::getProcessTriple());
  const llvm::Target *target = llvm::TargetRegistry::lookupTarget(triple, error);
  if (!target)
    return nullptr;
  llvm::StringMap<bool> hostFeatures = llvm::sys::getHostCPUFeatures();
  std::string features;
  for (auto &feature : hostFeatures) {
    if (!features.empty())
      features += ",";
    features += (feature.second ? "+" : "-") + feature.first().str();
  }
  llvm::TargetOptions options;
  machines[optLevel].reset(target->createTargetMachine(
      triple, llvm::sys::getHostCPUName(), features, options,
      llvm::Reloc::PIC_, llvm::CodeModel::Small,
      static_cast<llvm::CodeGenOptLevel>(optLevel), /*JIT=*/true));
  if (!machines[optLevel])
    error = "no target machine";
  return machines[optLevel].get();
}

/// Lays out what the code needs at run time as it will sit at `target`, but
/// builds it in a staging buffer: the caller copies the bytes into
/// executable memory itself. What only the compiler reads goes on the heap.
class ArenaMemoryManager : public llvm::RTDyldMemoryManager {
public:
  ArenaMemoryManager(uint64_t target, size_t size, size_t stagingSize)
      : target(target), size(size), staging(std::min(size, stagingSize)) {}

  uint8_t *allocateCodeSection(uintptr_t bytes, unsigned alignment, unsigned,
                               StringRef) override {
    return allocate(bytes, alignment);
  }

  uint8_t *allocateDataSection(uintptr_t bytes, unsigned alignment, unsigned,
                               StringRef name, bool) override {
    bool isStackMaps = name.contains("llvm_stackmaps");
    if (isStackMaps || name.contains("eh_frame") || name.contains("unwind")) {
      uint8_t *memory = allocateOnHeap(bytes, alignment);
      if (isStackMaps) {
        stackMaps = memory;
        stackMapsSize = bytes;
      }
      return memory;
    }
    return allocate(bytes, alignment);
  }

  bool finalizeMemory(std::string *) override { return false; }
  void registerEHFrames(uint8_t *, uint64_t, size_t) override {}
  void deregisterEHFrames() override {}

  /// Tell the loader where each staged section will really live
  void mapSections(llvm::RuntimeDyld &loader) {
    for (size_t offset : sections)
      loader.mapSectionAddress(staging.data() + offset, target + offset);
  }

  uint64_t target;
  size_t size;
  std::vector<uint8_t> staging;
  std::vector<size_t> sections;
  size_t used = 0;
  bool overflowed = false;
  uint8_t *stackMaps = nullptr;
  size_t stackMapsSize = 0;

private:
  uint8_t *allocate(uintptr_t bytes, unsigned alignment) {
    alignment = std::max(alignment, 1u);
    size_t offset = llvm::alignTo(target + used, alignment) - target;
    if (offset + bytes > staging.size()) {
      // RuntimeDyld cannot be told no. Let it finish somewhere harmless.
      overflowed = true;
      return allocateOnHeap(bytes, alignment);
    }
    used = offset + bytes;
    sections.push_back(offset);
    return staging.data() + offset;
  }

  uint8_t *allocateOnHeap(uintptr_t bytes, unsigned alignment) {
    alignment = std::max(alignment, 16u);
    heap.emplace_back(bytes + alignment);
    uintptr_t start = llvm::alignTo(
        reinterpret_cast<uintptr_t>(heap.back().data()), alignment);
    return reinterpret_cast<uint8_t *>(start);
  }

  std::vector<std::vector<uint8_t>> heap;
};

} // namespace

struct zjit_cg_function {
  MLIRContext &ctx;
  OpBuilder builder;
  Location loc;
  OwningOpRef<ModuleOp> module;
  std::string name;
  Type i64, i1, ptr;
  std::vector<Value> values;
  std::vector<Block *> blocks;
  std::vector<Value> vars;
  /// The first operation after the allocas, which all go at the top of the
  /// entry block
  Operation *frameAlloca = nullptr;
  /// The constants that depend on the size of the frame area
  Operation *frameSlotsConst = nullptr, *frameBytesConst = nullptr;
  Value frameBase;
  /// The operation after which the home slots of parameters are filled
  Operation *afterFrame = nullptr;
  int frameSlots;
  llvm::DenseMap<Value, int32_t> homeSlots;
  std::string error;
  std::string dumpText, llvmText, asmText;
  bool keepDumps = false;
  bool jitCC = false;
  int callPatchBytes = 0;
  Operation *funcOp = nullptr;
  int numParams = 0;
  /// What generated code returns: the result, and then the three values that
  /// its caller wants back in registers
  Type jitReturn;

  /// The result of a call to generated code, and the three values after it
  zjit_cg_value jitResults(Value aggregate, zjit_cg_value *pinned) {
    for (int64_t i = 1; i < 4; i++)
      pinned[i - 1] = define(LLVM::ExtractValueOp::create(builder, loc, aggregate, ArrayRef<int64_t>{i}));
    return define(LLVM::ExtractValueOp::create(builder, loc, aggregate, ArrayRef<int64_t>{0}));
  }
  Type jitFunctionType(int numArgs) {
    SmallVector<Type> paramTypes(numArgs, i64);
    return LLVM::LLVMFunctionType::get(jitReturnType(), paramTypes);
  }
  Type jitReturnType() {
    if (!jitReturn)
      jitReturn = LLVM::LLVMStructType::getLiteral(&ctx, {i64, i64, i64, i64});
    return jitReturn;
  }
  std::vector<uint8_t> stackMaps;
  std::vector<uint8_t> staged;

  zjit_cg_function(const char *name, int numParams, int fixedFrameSlots)
      : ctx(contexts().acquire()), builder(&ctx), loc(UnknownLoc::get(&ctx)),
        name(name), frameSlots(fixedFrameSlots) {
    i64 = IntegerType::get(&ctx, 64);
    i1 = IntegerType::get(&ctx, 1);
    ptr = LLVM::LLVMPointerType::get(&ctx);
    module = ModuleOp::create(loc);
    builder.setInsertionPointToEnd(module->getBody());
    SmallVector<Type> paramTypes(numParams, i64);
    auto func = LLVM::LLVMFuncOp::create(builder, loc, this->name, LLVM::LLVMFunctionType::get(i64, paramTypes));
    funcOp = func;
    this->numParams = numParams;
    Block *entry = func.addEntryBlock(builder);
    blocks.push_back(entry);
    builder.setInsertionPointToEnd(entry);

    frameSlotsConst = LLVM::ConstantOp::create(builder, loc, i64, int64_t(0));
    frameAlloca = LLVM::AllocaOp::create(builder, loc, ptr, i64, frameSlotsConst->getResult(0), 8);
    Value address =
        LLVM::PtrToIntOp::create(builder, loc, i64, frameAlloca->getResult(0));
    frameBytesConst = LLVM::ConstantOp::create(builder, loc, i64, int64_t(0));
    afterFrame = LLVM::AddOp::create(builder, loc, address,
                                             frameBytesConst->getResult(0));
    frameBase = afterFrame->getResult(0);
  }

  ~zjit_cg_function() {
    module = nullptr;
    contexts().release();
  }

  zjit_cg_value define(Value value) {
    values.push_back(value);
    return static_cast<zjit_cg_value>(values.size() - 1);
  }

  Value value(zjit_cg_value id) { return values[id]; }

  Type intType(int bits) { return IntegerType::get(&ctx, bits); }

  Value constant(int64_t value) {
    return LLVM::ConstantOp::create(builder, loc, i64, value);
  }

  /// The low `bits` bits of a value.
  Value narrow(Value value, int bits) {
    if (bits == 64)
      return value;
    return LLVM::TruncOp::create(builder, loc, intType(bits), value);
  }

  Value widen(Value value, bool signExtend = false) {
    if (value.getType() == i64)
      return value;
    if (signExtend)
      return LLVM::SExtOp::create(builder, loc, i64, value);
    return LLVM::ZExtOp::create(builder, loc, i64, value);
  }

  Value address(Value base, int64_t disp) {
    if (disp != 0)
      base = LLVM::AddOp::create(builder, loc, base, constant(disp));
    return LLVM::IntToPtrOp::create(builder, loc, ptr, base);
  }

  SmallVector<Value> valueList(const zjit_cg_value *ids, int count) {
    SmallVector<Value> result;
    for (int i = 0; i < count; i++)
      result.push_back(values[ids[i]]);
    return result;
  }

  Value alloca(int numSlots) {
    OpBuilder::InsertionGuard guard(builder);
    builder.setInsertionPoint(frameSlotsConst);
    Value count = constant(numSlots);
    return LLVM::AllocaOp::create(builder, loc, ptr, i64, count, 8);
  }

  int fail(const Twine &what, int code = 2) {
    error = what.str();
    return code;
  }

  int compile(int scratchSlots, int optLevel, uint8_t *arena, size_t arenaSize,
              zjit_cg_code *code);
};

int zjit_cg_function::compile(int scratchSlots, int optLevel, uint8_t *arena,
                              size_t arenaSize, zjit_cg_code *code) {
  // Now that every home slot is known, give the frame area its size. Keep
  // the native stack 16-byte aligned without relying on LLVM to pad.
  int64_t slots = frameSlots + scratchSlots;
  slots += slots % 2;
  frameSlotsConst->setAttr("value", IntegerAttr::get(i64, slots));
  frameBytesConst->setAttr("value", IntegerAttr::get(i64, slots * 8));

  // The translation to LLVM IR only handles blocks that can be reached
  {
    Region &body = blocks[0]->getParent()->getParentOp()->getRegion(0);
    llvm::SmallPtrSet<Block *, 32> reachable;
    SmallVector<Block *> worklist{&body.front()};
    reachable.insert(&body.front());
    while (!worklist.empty()) {
      Block *block = worklist.pop_back_val();
      for (Block *successor : block->getSuccessors())
        if (reachable.insert(successor).second)
          worklist.push_back(successor);
    }
    SmallVector<Block *> dead;
    for (Block &block : body)
      if (!reachable.count(&block))
        dead.push_back(&block);
    for (Block *block : dead)
      block->dropAllDefinedValueUses();
    for (Block *block : dead)
      for (Operation &op : *block)
        op.dropAllReferences();
    for (Block *block : dead)
      block->erase();
  }

  if (failed(verify(*module)))
    return fail("the function does not verify");

  llvm::TargetMachine *machine = targetMachine(optLevel, error);
  if (!machine)
    return 2;

  llvm::LLVMContext llvmContext;
  // LLVM reports some failures, like running out of registers, and then
  // carries on to emit code that must not be run
  std::string diagnostics;
  llvmContext.setDiagnosticHandlerCallBack(
      [](const llvm::DiagnosticInfo *info, void *context) {
        if (info->getSeverity() != llvm::DS_Error)
          return;
        auto *text = static_cast<std::string *>(context);
        llvm::raw_string_ostream stream(*text);
        llvm::DiagnosticPrinterRawOStream printer(stream);
        info->print(printer);
        stream << "; ";
      },
      &diagnostics);
  std::unique_ptr<llvm::Module> llvmModule =
      translateModuleToLLVMIR(*module, llvmContext, "zjit");
  if (!llvmModule)
    return fail("could not translate to LLVM IR");
  llvmModule->setTargetTriple(machine->getTargetTriple());
  llvmModule->setDataLayout(machine->createDataLayout());

  llvm::Function *function = llvmModule->getFunction(name);
  if (!function)
    return fail("the function is missing from the LLVM module");
  // The exit thunk reads values off the frame, and profilers walk it
  function->addFnAttr("frame-pointer", "all");
  function->addFnAttr(llvm::Attribute::NoUnwind);

  // The LLVM dialect has no name for the calling convention of generated code,
  // so calls to generated code say tailcc up to here
  if (jitCC)
    function->setCallingConv(llvm::CallingConv::PreserveNone);
  // Patchable calls say swifttailcc, and have the stack map ID for a callee.
  // They become statepoints.
  std::vector<llvm::CallInst *> patchable;
  for (llvm::BasicBlock &block : *function)
    for (llvm::Instruction &inst : block)
      if (auto *call = llvm::dyn_cast<llvm::CallInst>(&inst)) {
        if (call->getCallingConv() == llvm::CallingConv::Tail)
          call->setCallingConv(llvm::CallingConv::PreserveNone);
        else if (call->getCallingConv() == llvm::CallingConv::SwiftTail)
          patchable.push_back(call);
      }
  for (llvm::CallInst *call : patchable) {
    llvm::ConstantInt *id = nullptr;
    auto *callee = llvm::dyn_cast<llvm::Operator>(call->getCalledOperand());
    if (callee && callee->getOpcode() == llvm::Instruction::IntToPtr)
      id = llvm::dyn_cast<llvm::ConstantInt>(callee->getOperand(0));
    if (!id)
      return fail("a patchable call lost its stack map ID");

    // What the caller's interpreter frame is made of comes in a stack map
    // with the same ID, just before the call. The first value is the frame
    // area, which says where the rest are in relation to it.
    llvm::CallInst *marker = nullptr;
    for (llvm::Instruction *prev = call->getPrevNode(); prev && !marker;
         prev = prev->getPrevNode())
      if (auto *intrinsic = llvm::dyn_cast<llvm::IntrinsicInst>(prev))
        if (intrinsic->getIntrinsicID() ==
                llvm::Intrinsic::experimental_stackmap &&
            intrinsic->getArgOperand(0) == id)
          marker = intrinsic;
    if (!marker)
      return fail("a patchable call lost its frame map");
    std::vector<llvm::Value *> deopt;
    for (unsigned i = 2; i < marker->arg_size(); i++) {
      llvm::Value *value = marker->getArgOperand(i);
      if (i == 2)
        if (auto *cast = llvm::dyn_cast<llvm::PtrToIntInst>(value))
          value = cast->getPointerOperand();
      deopt.push_back(value);
    }
    if (deopt.empty() || !llvm::isa<llvm::AllocaInst>(deopt[0]))
      return fail("a frame map lost the frame area");

    // A statepoint with no target: the arguments are where the callee expects
    // them, the call instruction is left for ZJIT to write, and the register
    // allocator says where on the stack each of the frame's values is while
    // the callee runs. Values that are needed after the call have to be
    // spilled anyway, so those cost nothing more.
    std::vector<llvm::Value *> args(call->arg_begin(), call->arg_end());
    llvm::IRBuilder<> irBuilder(call);
    llvm::CallInst *statepoint = irBuilder.CreateGCStatepointCall(
        id->getZExtValue(), callPatchBytes,
        llvm::FunctionCallee(
            call->getFunctionType(),
            llvm::ConstantPointerNull::get(
                llvm::PointerType::getUnqual(llvmContext))),
        args, llvm::ArrayRef<llvm::Value *>(deopt), {});
    statepoint->setCallingConv(llvm::CallingConv::PreserveNone);
    llvm::Value *result = irBuilder.CreateGCResult(statepoint, call->getType());
    call->replaceAllUsesWith(result);
    call->eraseFromParent();
    marker->eraseFromParent();
    if (auto *cast = llvm::dyn_cast<llvm::Instruction>(callee))
      if (cast->use_empty())
        cast->eraseFromParent();
    function->setGC("statepoint-example");
  }

  // Variables become SSA values
  {
    std::vector<llvm::AllocaInst *> allocas;
    for (llvm::Instruction &inst : function->getEntryBlock())
      if (auto *alloca = llvm::dyn_cast<llvm::AllocaInst>(&inst))
        if (llvm::isAllocaPromotable(alloca))
          allocas.push_back(alloca);
    if (!allocas.empty()) {
      llvm::DominatorTree dominators(*function);
      llvm::PromoteMemToReg(allocas, dominators);
    }
  }

  // The shim writes straight-line code with no memory of what it wrote before,
  // like moving the frame pointers for a call and moving them back afterwards.
  // A little cleanup before instruction selection, which only sees one block
  // at a time, keeps such values out of the way of calls.
  if (optLevel > 0) {
    const char *pipeline = getenv("ZJIT_LLVM_PASSES");
    if (!pipeline)
      pipeline = "early-cse,instcombine<no-verify-fixpoint>";
    if (*pipeline) {
      llvm::PassBuilder passBuilder(machine);
      llvm::LoopAnalysisManager loopAnalyses;
      llvm::FunctionAnalysisManager functionAnalyses;
      llvm::CGSCCAnalysisManager cgsccAnalyses;
      llvm::ModuleAnalysisManager moduleAnalyses;
      passBuilder.registerModuleAnalyses(moduleAnalyses);
      passBuilder.registerCGSCCAnalyses(cgsccAnalyses);
      passBuilder.registerFunctionAnalyses(functionAnalyses);
      passBuilder.registerLoopAnalyses(loopAnalyses);
      passBuilder.crossRegisterProxies(loopAnalyses, functionAnalyses,
                                       cgsccAnalyses, moduleAnalyses);
      llvm::FunctionPassManager passes;
      if (auto err = passBuilder.parsePassPipeline(passes, pipeline))
        return fail("bad ZJIT_LLVM_PASSES: " + llvm::toString(std::move(err)));
      passes.run(*function, functionAnalyses);
    }
  }

  if (keepDumps) {
    llvm::raw_string_ostream os(llvmText);
    llvmModule->print(os, nullptr);

    std::unique_ptr<llvm::Module> copy = llvm::CloneModule(*llvmModule);
    llvm::SmallVector<char, 0> text;
    llvm::raw_svector_ostream textStream(text);
    llvm::legacy::PassManager passes;
    if (!machine->addPassesToEmitFile(passes, textStream, nullptr,
                                      llvm::CodeGenFileType::AssemblyFile)) {
      passes.run(*copy);
      asmText.assign(text.begin(), text.end());
    }
  }

  llvm::SmallVector<char, 0> object;
  {
    llvm::raw_svector_ostream objectStream(object);
    llvm::legacy::PassManager passes;
    llvm::MCContext *mcContext = nullptr;
    if (machine->addPassesToEmitMC(passes, mcContext, objectStream))
      return fail("LLVM cannot emit code for this machine");
    passes.run(*llvmModule);
  }
  if (!diagnostics.empty())
    return fail("LLVM: " + diagnostics);

  auto objectFile = llvm::object::ObjectFile::createObjectFile(
      llvm::MemoryBufferRef(StringRef(object.data(), object.size()), "zjit"));
  if (!objectFile)
    return fail("LLVM made an object file it cannot read: " +
                llvm::toString(objectFile.takeError()));

  ArenaMemoryManager memory(reinterpret_cast<uint64_t>(arena), arenaSize,
                            object.size() + 4096);
  llvm::RuntimeDyld loader(memory, memory);
  loader.loadObject(**objectFile);
  if (loader.hasError())
    return fail("could not load the code: " + loader.getErrorString());
  if (memory.overflowed)
    return fail("out of executable memory", 1);
  memory.mapSections(loader);
  loader.resolveRelocations();
  if (loader.hasError())
    return fail("could not relocate the code: " + loader.getErrorString());

  llvm::JITEvaluatedSymbol symbol = loader.getSymbol(name);
  if (!symbol)
    symbol = loader.getSymbol("_" + name);
  if (!symbol)
    return fail("the function is missing from the object file");

  stackMaps.assign(memory.stackMaps, memory.stackMaps + memory.stackMapsSize);
  code->entry = reinterpret_cast<const uint8_t *>(symbol.getAddress());
  staged = std::move(memory.staging);
  code->bytes = staged.data();
  code->arena_used = memory.used;
  code->stackmaps = stackMaps.data();
  code->stackmaps_size = stackMaps.size();
  return 0;
}

extern "C" {

zjit_cg_function *zjit_cg_function_new(const char *name, int num_params,
                                       int fixed_frame_slots) {
  return new zjit_cg_function(name, num_params, fixed_frame_slots);
}

void zjit_cg_function_free(zjit_cg_function *function) { delete function; }

const char *zjit_cg_error(const zjit_cg_function *function) {
  return function->error.c_str();
}

zjit_cg_value zjit_cg_param(zjit_cg_function *f, int index) {
  return f->define(f->blocks[0]->getArgument(index));
}

zjit_cg_block zjit_cg_block_new(zjit_cg_function *f) {
  Block *block = new Block();
  f->blocks[0]->getParent()->push_back(block);
  f->blocks.push_back(block);
  return static_cast<zjit_cg_block>(f->blocks.size() - 1);
}

zjit_cg_value zjit_cg_block_add_param(zjit_cg_function *f,
                                      zjit_cg_block block) {
  return f->define(f->blocks[block]->addArgument(f->i64, f->loc));
}

void zjit_cg_set_block(zjit_cg_function *f, zjit_cg_block block) {
  f->builder.setInsertionPointToEnd(f->blocks[block]);
}

zjit_cg_value zjit_cg_const(zjit_cg_function *f, int64_t value) {
  return f->define(f->constant(value));
}

zjit_cg_value zjit_cg_binop(zjit_cg_function *f, int kind, int bits,
                            zjit_cg_value left, zjit_cg_value right) {
  OpBuilder &b = f->builder;
  Location loc = f->loc;
  Value lhs = f->narrow(f->value(left), bits);
  Value rhs = f->narrow(f->value(right), bits);
  Value result;
  switch (kind) {
  case ZJIT_CG_ADD:
    result = LLVM::AddOp::create(b, loc, lhs, rhs);
    break;
  case ZJIT_CG_SUB:
    result = LLVM::SubOp::create(b, loc, lhs, rhs);
    break;
  case ZJIT_CG_MUL:
    result = LLVM::MulOp::create(b, loc, lhs, rhs);
    break;
  case ZJIT_CG_AND:
    result = LLVM::AndOp::create(b, loc, lhs, rhs);
    break;
  case ZJIT_CG_OR:
    result = LLVM::OrOp::create(b, loc, lhs, rhs);
    break;
  case ZJIT_CG_XOR:
    result = LLVM::XOrOp::create(b, loc, lhs, rhs);
    break;
  case ZJIT_CG_SHL:
    result = LLVM::ShlOp::create(b, loc, lhs, rhs);
    break;
  case ZJIT_CG_ASHR:
    result = LLVM::AShrOp::create(b, loc, lhs, rhs);
    break;
  case ZJIT_CG_LSHR:
    result = LLVM::LShrOp::create(b, loc, lhs, rhs);
    break;
  default:
    llvm_unreachable("unknown binary operation");
  }
  return f->define(f->widen(result));
}

zjit_cg_value zjit_cg_overflow(zjit_cg_function *f, int kind, int bits,
                               zjit_cg_value left, zjit_cg_value right,
                               zjit_cg_value *result) {
  OpBuilder &b = f->builder;
  Location loc = f->loc;
  Value lhs = f->narrow(f->value(left), bits);
  Value rhs = f->narrow(f->value(right), bits);
  Type pair =
      LLVM::LLVMStructType::getLiteral(&f->ctx, {f->intType(bits), f->i1});
  Value both;
  switch (kind) {
  case ZJIT_CG_ADD:
    both = LLVM::SAddWithOverflowOp::create(b, loc, pair, lhs, rhs);
    break;
  case ZJIT_CG_SUB:
    both = LLVM::SSubWithOverflowOp::create(b, loc, pair, lhs, rhs);
    break;
  case ZJIT_CG_MUL:
    both = LLVM::SMulWithOverflowOp::create(b, loc, pair, lhs, rhs);
    break;
  default:
    llvm_unreachable("unknown overflowing operation");
  }
  Value value = LLVM::ExtractValueOp::create(b, loc, both, ArrayRef<int64_t>{0});
  Value overflowed =
      LLVM::ExtractValueOp::create(b, loc, both, ArrayRef<int64_t>{1});
  *result = f->define(f->widen(value));
  return f->define(overflowed);
}

zjit_cg_value zjit_cg_bswap(zjit_cg_function *f, int bits,
                            zjit_cg_value value) {
  Value narrow = f->narrow(f->value(value), bits);
  Value swapped = LLVM::ByteSwapOp::create(f->builder, f->loc, narrow);
  return f->define(f->widen(swapped));
}

zjit_cg_value zjit_cg_icmp(zjit_cg_function *f, int pred, int bits,
                           zjit_cg_value left, zjit_cg_value right) {
  static const LLVM::ICmpPredicate predicates[] = {
      LLVM::ICmpPredicate::eq,  LLVM::ICmpPredicate::ne,
      LLVM::ICmpPredicate::slt, LLVM::ICmpPredicate::sle,
      LLVM::ICmpPredicate::sgt, LLVM::ICmpPredicate::sge,
      LLVM::ICmpPredicate::ult, LLVM::ICmpPredicate::ule,
      LLVM::ICmpPredicate::ugt, LLVM::ICmpPredicate::uge,
  };
  Value lhs = f->narrow(f->value(left), bits);
  Value rhs = f->narrow(f->value(right), bits);
  return f->define(LLVM::ICmpOp::create(f->builder, f->loc, f->i1,
                                                   predicates[pred], lhs, rhs));
}

zjit_cg_value zjit_cg_select(zjit_cg_function *f, zjit_cg_value cond,
                             zjit_cg_value if_true, zjit_cg_value if_false) {
  return f->define(LLVM::SelectOp::create(f->builder, f->loc, f->i64, f->value(cond), f->value(if_true), f->value(if_false)));
}

zjit_cg_value zjit_cg_load(zjit_cg_function *f, zjit_cg_value base,
                           int64_t disp, int bits, int sign_extend) {
  Value address = f->address(f->value(base), disp);
  Value loaded =
      LLVM::LoadOp::create(f->builder, f->loc, f->intType(bits), address, 1);
  return f->define(f->widen(loaded, sign_extend));
}

void zjit_cg_store(zjit_cg_function *f, zjit_cg_value base, int64_t disp,
                   int bits, zjit_cg_value value) {
  Value address = f->address(f->value(base), disp);
  Value narrow = f->narrow(f->value(value), bits);
  LLVM::StoreOp::create(f->builder, f->loc, narrow, address, 1);
}

zjit_cg_value zjit_cg_call(zjit_cg_function *f, zjit_cg_value callee,
                           const zjit_cg_value *args, int num_args) {
  SmallVector<Value> operands;
  operands.push_back(
      LLVM::IntToPtrOp::create(f->builder, f->loc, f->ptr, f->value(callee)));
  for (int i = 0; i < num_args; i++)
    operands.push_back(f->value(args[i]));
  SmallVector<Type> paramTypes(num_args, f->i64);
  auto call = LLVM::CallOp::create(f->builder, f->loc, LLVM::LLVMFunctionType::get(f->i64, paramTypes), operands);
  return f->define(call.getResult());
}

zjit_cg_value zjit_cg_call_jit(zjit_cg_function *f, zjit_cg_value callee,
                               const zjit_cg_value *args, int num_args,
                               zjit_cg_value *pinned) {
  SmallVector<Value> operands;
  operands.push_back(
      LLVM::IntToPtrOp::create(f->builder, f->loc, f->ptr, f->value(callee)));
  for (int i = 0; i < num_args; i++)
    operands.push_back(f->value(args[i]));
  auto call = LLVM::CallOp::create(f->builder, f->loc, llvm::cast<LLVM::LLVMFunctionType>(f->jitFunctionType(num_args)), operands);
  call.setCConv(LLVM::cconv::CConv::Tail);
  return f->jitResults(call.getResult(), pinned);
}

zjit_cg_value zjit_cg_call_jit_patchable(zjit_cg_function *f, int64_t id,
                                         int num_bytes,
                                         const zjit_cg_value *args,
                                         int num_args,
                                         const zjit_cg_value *live,
                                         int num_live,
                                         zjit_cg_value *pinned) {
  OpBuilder &b = f->builder;
  // The frame map, which compile() makes part of the call
  SmallVector<Value> mapOperands;
  mapOperands.push_back(f->constant(id));
  mapOperands.push_back(
      LLVM::ConstantOp::create(b, f->loc, f->intType(32), int64_t(0)));
  mapOperands.push_back(
      LLVM::PtrToIntOp::create(b, f->loc, f->i64, f->frameAlloca->getResult(0)));
  for (int i = 0; i < num_live; i++)
    mapOperands.push_back(f->value(live[i]));

  SmallVector<Value> operands;
  operands.push_back(
      LLVM::IntToPtrOp::create(b, f->loc, f->ptr, f->constant(id)));
  for (int i = 0; i < num_args; i++)
    operands.push_back(f->value(args[i]));
  LLVM::CallIntrinsicOp::create(b, f->loc, b.getStringAttr("llvm.experimental.stackmap"), mapOperands);
  auto call = LLVM::CallOp::create(b, f->loc, llvm::cast<LLVM::LLVMFunctionType>(f->jitFunctionType(num_args)), operands);
  call.setCConv(LLVM::cconv::CConv::SwiftTail);
  f->callPatchBytes = num_bytes;
  return f->jitResults(call.getResult(), pinned);
}

zjit_cg_value zjit_cg_return_address(zjit_cg_function *f) {
  OpBuilder &b = f->builder;
  Value level = LLVM::ConstantOp::create(b, f->loc, f->intType(32), int64_t(0));
  auto address = LLVM::CallIntrinsicOp::create(b, f->loc, f->ptr, b.getStringAttr("llvm.returnaddress"), ValueRange(level));
  return f->define(LLVM::PtrToIntOp::create(b, f->loc, f->i64, address->getResult(0)));
}

void zjit_cg_set_jit_cc(zjit_cg_function *f) {
  f->jitCC = true;
  llvm::cast<LLVM::LLVMFuncOp>(f->funcOp)
      .setFunctionType(
          llvm::cast<LLVM::LLVMFunctionType>(f->jitFunctionType(f->numParams)));
}

int32_t zjit_cg_var_new(zjit_cg_function *f) {
  f->vars.push_back(f->alloca(1));
  return static_cast<int32_t>(f->vars.size() - 1);
}

zjit_cg_value zjit_cg_var_get(zjit_cg_function *f, int32_t var) {
  return f->define(
      LLVM::LoadOp::create(f->builder, f->loc, f->i64, f->vars[var], 8));
}

void zjit_cg_var_set(zjit_cg_function *f, int32_t var, zjit_cg_value value) {
  LLVM::StoreOp::create(f->builder, f->loc, f->value(value), f->vars[var], 8);
}

zjit_cg_value zjit_cg_alloc_stack(zjit_cg_function *f, int num_slots) {
  Value memory = f->alloca(num_slots);
  return f->define(LLVM::PtrToIntOp::create(f->builder, f->loc, f->i64, memory));
}

zjit_cg_value zjit_cg_frame_base(zjit_cg_function *f) {
  return f->define(f->frameBase);
}

int32_t zjit_cg_home_slot(zjit_cg_function *f, zjit_cg_value id) {
  Value value = f->value(id);
  auto [it, isNew] = f->homeSlots.try_emplace(value, 0);
  if (!isNew)
    return it->second;
  int32_t slot = ++f->frameSlots;
  it->second = slot;

  // Fill the slot where the value is defined
  OpBuilder::InsertionGuard guard(f->builder);
  if (Operation *def = value.getDefiningOp()) {
    f->builder.setInsertionPointAfter(def);
  } else {
    Block *block = llvm::cast<BlockArgument>(value).getOwner();
    if (block == f->blocks[0])
      f->builder.setInsertionPointAfter(f->afterFrame);
    else
      f->builder.setInsertionPointToStart(block);
  }
  Value address = f->address(f->frameBase, -8 * int64_t(slot));
  LLVM::StoreOp::create(f->builder, f->loc, value, address, 8);
  return slot;
}

int32_t zjit_cg_frame_slot_new(zjit_cg_function *f) { return ++f->frameSlots; }

int32_t zjit_cg_frame_slots(const zjit_cg_function *f) { return f->frameSlots; }

void zjit_cg_br(zjit_cg_function *f, zjit_cg_block dest,
                const zjit_cg_value *args, int num_args) {
  LLVM::BrOp::create(f->builder, f->loc, f->valueList(args, num_args),
                                f->blocks[dest]);
}

void zjit_cg_cond_br(zjit_cg_function *f, zjit_cg_value cond,
                     zjit_cg_block if_true, const zjit_cg_value *true_args,
                     int num_true_args, zjit_cg_block if_false,
                     const zjit_cg_value *false_args, int num_false_args) {
  LLVM::CondBrOp::create(f->builder, f->loc, f->value(cond), f->blocks[if_true],
      f->valueList(true_args, num_true_args), f->blocks[if_false],
      f->valueList(false_args, num_false_args));
}

void zjit_cg_switch(zjit_cg_function *f, zjit_cg_value value,
                    zjit_cg_block otherwise, const zjit_cg_block *cases,
                    int num_cases) {
  SmallVector<llvm::APInt> caseValues;
  SmallVector<Block *> caseBlocks;
  SmallVector<ValueRange> caseOperands;
  for (int i = 0; i < num_cases; i++) {
    caseValues.push_back(llvm::APInt(64, i));
    caseBlocks.push_back(f->blocks[cases[i]]);
    caseOperands.push_back(ValueRange());
  }
  LLVM::SwitchOp::create(f->builder, f->loc, f->value(value),
                                    f->blocks[otherwise], ValueRange(),
                                    ArrayRef<llvm::APInt>(caseValues),
                                    caseBlocks, caseOperands);
}

void zjit_cg_ret(zjit_cg_function *f, zjit_cg_value value) {
  LLVM::ReturnOp::create(f->builder, f->loc, f->value(value));
}

void zjit_cg_ret_jit(zjit_cg_function *f, zjit_cg_value value,
                     const zjit_cg_value *pinned) {
  OpBuilder &b = f->builder;
  Value aggregate = LLVM::PoisonOp::create(b, f->loc, f->jitReturnType());
  for (int64_t i = 0; i < (pinned ? 4 : 1); i++)
    aggregate = LLVM::InsertValueOp::create(
        b, f->loc, aggregate, f->value(i == 0 ? value : pinned[i - 1]),
        b.getDenseI64ArrayAttr({i}));
  LLVM::ReturnOp::create(b, f->loc, aggregate);
}

void zjit_cg_abort(zjit_cg_function *f) {
  LLVM::Trap::create(f->builder, f->loc);
  LLVM::UnreachableOp::create(f->builder, f->loc);
}

void zjit_cg_breakpoint(zjit_cg_function *f) {
  LLVM::CallIntrinsicOp::create(f->builder, f->loc, f->builder.getStringAttr("llvm.debugtrap"), ValueRange());
}

static Operation *patchpoint(zjit_cg_function *f, bool hasResult, int64_t id,
                             int num_bytes, int64_t target,
                             const zjit_cg_value *live, int num_live) {
  OpBuilder &b = f->builder;
  Type i32 = f->intType(32);
  SmallVector<Value> operands;
  operands.push_back(f->constant(id));
  operands.push_back(LLVM::ConstantOp::create(b, f->loc, i32, int64_t(num_bytes)));
  if (target)
    operands.push_back(
        LLVM::IntToPtrOp::create(b, f->loc, f->ptr, f->constant(target)));
  else
    operands.push_back(LLVM::ZeroOp::create(b, f->loc, f->ptr));
  operands.push_back(LLVM::ConstantOp::create(b, f->loc, i32, int64_t(0)));
  for (int i = 0; i < num_live; i++)
    operands.push_back(f->value(live[i]));
  if (hasResult)
    return LLVM::CallIntrinsicOp::create(b, f->loc, f->i64, b.getStringAttr("llvm.experimental.patchpoint.i64"), operands);
  return LLVM::CallIntrinsicOp::create(b, f->loc, b.getStringAttr("llvm.experimental.patchpoint.void"), operands);
}

void zjit_cg_patchpoint(zjit_cg_function *f, int64_t id, int num_bytes,
                        int64_t target, const zjit_cg_value *live,
                        int num_live) {
  patchpoint(f, false, id, num_bytes, target, live, num_live);
}

zjit_cg_value zjit_cg_patchpoint_value(zjit_cg_function *f, int64_t id,
                                       int num_bytes, int64_t target,
                                       const zjit_cg_value *live,
                                       int num_live) {
  Operation *op = patchpoint(f, true, id, num_bytes, target, live, num_live);
  return f->define(op->getResult(0));
}

void zjit_cg_stackmap(zjit_cg_function *f, int64_t id,
                      const zjit_cg_value *live, int num_live) {
  OpBuilder &b = f->builder;
  SmallVector<Value> operands;
  operands.push_back(f->constant(id));
  operands.push_back(
      LLVM::ConstantOp::create(b, f->loc, f->intType(32), int64_t(0)));
  for (int i = 0; i < num_live; i++)
    operands.push_back(f->value(live[i]));
  LLVM::CallIntrinsicOp::create(b, f->loc, b.getStringAttr("llvm.experimental.stackmap"), operands);
}

int zjit_cg_compile(zjit_cg_function *function, int scratch_slots,
                    int opt_level, uint8_t *arena, size_t arena_size,
                    struct zjit_cg_code *code) {
  return function->compile(scratch_slots, opt_level, arena, arena_size, code);
}

void zjit_cg_keep_dumps(zjit_cg_function *function) {
  function->keepDumps = true;
}

const char *zjit_cg_dump(zjit_cg_function *f, int what) {
  switch (what) {
  case ZJIT_CG_DUMP_MLIR: {
    f->dumpText.clear();
    llvm::raw_string_ostream os(f->dumpText);
    f->module->print(os);
    return f->dumpText.c_str();
  }
  case ZJIT_CG_DUMP_LLVM:
    return f->llvmText.c_str();
  case ZJIT_CG_DUMP_ASM:
    return f->asmText.c_str();
  }
  return "";
}

} // extern "C"
