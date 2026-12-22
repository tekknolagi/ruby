//===- ZJITOps.td - ZJIT HIR as an MLIR dialect ------------*- tablegen -*-===//
//
// One op per `Insn` variant in zjit/src/hir.rs, with the same name. Operands
// appear in the order `Insn::for_each_operand` visits them, so the exporter in
// hir.rs can emit them generically.
//
// Each op declares only the attributes that the optimization passes read.
// Everything else an instruction carries (call data pointers, ISEQs, names,
// side-exit reasons, ...) rides along as undeclared attributes, which MLIR
// preserves but does not interpret.
//
//===----------------------------------------------------------------------===//

#ifndef ZJIT_OPS
#define ZJIT_OPS

include "mlir/IR/OpBase.td"
include "mlir/IR/AttrTypeBase.td"

//===----------------------------------------------------------------------===//
// Dialect
//===----------------------------------------------------------------------===//

def ZJIT_Dialect : Dialect {
  let name = "zjit";
  let summary = "ZJIT's high-level IR (HIR) for CRuby";
  let description = [{
    A typed SSA IR that YARV bytecode is lowered to. Values carry an element of
    ZJIT's type lattice (`!zjit.t<...>`); deoptimization state is threaded as
    `!zjit.state` values produced by `zjit.Snapshot`.
  }];
  let cppNamespace = "::zjit";
  let useDefaultTypePrinterParser = 0;
  let extraClassDeclaration = [{
    ::mlir::Type parseType(::mlir::DialectAsmParser &parser) const override;
    void printType(::mlir::Type type,
                   ::mlir::DialectAsmPrinter &printer) const override;
  }];
}

//===----------------------------------------------------------------------===//
// Types and attributes
//===----------------------------------------------------------------------===//

def ZJIT_Val : Type<CPred<"::llvm::isa<::zjit::ValType>($_self)">,
                    "ZJIT value", "::zjit::ValType">;
def ZJIT_State : Type<CPred<"::llvm::isa<::zjit::StateType>($_self)">,
                      "ZJIT frame state", "::zjit::StateType">;
def ZJIT_Any : AnyTypeOf<[ZJIT_Val, ZJIT_State]>;

def ZJIT_TypeAttr : TypeAttrBase<"::zjit::ValType", "ZJIT type attribute">;

//===----------------------------------------------------------------------===//
// Effects
//===----------------------------------------------------------------------===//

def ZJIT_EffectInterface : OpInterface<"EffectOpInterface"> {
  let description = [{
    Which abstract heaps an op reads and writes. Port of `Insn::effects_of`.
  }];
  let cppNamespace = "::zjit";
  let methods = [
    InterfaceMethod<"Return the op's read and write effects.",
                    "::zjit::Effect", "getEffects">,
  ];
}

//===----------------------------------------------------------------------===//
// Op classes
//===----------------------------------------------------------------------===//

class ZJIT_Op<string mnemonic, code fx, list<Trait> traits = []>
    : Op<ZJIT_Dialect, mnemonic, traits # [ZJIT_EffectInterface]> {
  code extraDecls = [{}];
  let extraClassDeclaration =
      "::zjit::Effect getEffects() { return " # fx # "; }" # extraDecls;
}

/// An op that produces a value.
class ZV<string mnemonic, code fx, dag args, list<Trait> traits = []>
    : ZJIT_Op<mnemonic, fx, traits> {
  let arguments = args;
  let results = (outs ZJIT_Val:$result);
}

/// An op with no result.
class ZN<string mnemonic, code fx, dag args, list<Trait> traits = []>
    : ZJIT_Op<mnemonic, fx, traits> {
  let arguments = args;
}

defvar Empty = [{ effects::Empty }];
defvar Any = [{ effects::Any }];
defvar Allocates = [{ effects::Allocates }];
defvar Guard = [{ effects::Guard }];
defvar ReadsMemory = [{ Effect::readWrite(heaps::Memory, heaps::Empty) }];
defvar WritesAllocator = [{ Effect::writes(heaps::Allocator) }];

//===----------------------------------------------------------------------===//
// Function
//===----------------------------------------------------------------------===//

def FuncOp : Op<ZJIT_Dialect, "func", [IsolatedFromAbove]> {
  let summary = "A compiled ISEQ";
  let description = [{
    The body's first block is the "entries" superblock: it ends in
    `zjit.Entries`, which targets the interpreter entry block and every JIT
    entry block so that CFG analyses see a single root.
  }];
  let arguments = (ins StrAttr:$name);
  let regions = (region AnyRegion:$body);
  let assemblyFormat = "$name attr-dict-with-keyword $body";
}

//===----------------------------------------------------------------------===//
// Constants, parameters, frame state
//===----------------------------------------------------------------------===//

def CommentOp : ZN<"Comment", Empty, (ins)>;

def ConstOp : ZV<"Const", Empty,
                 (ins StrAttr:$kind, I64Attr:$value)> {
  let description = [{
    `kind` is the `Const` variant (`Value`, `CBool`, `CInt64`, ...) and `value`
    its bit pattern. The result type carries the same value as a
    specialization.
  }];
}

def LoadArgOp : ZV<"LoadArg", Empty, (ins)>;

def SnapshotOp : ZJIT_Op<"Snapshot", Empty, [AttrSizedOperandSegments]> {
  let summary = "Frame state for deoptimization; generates no code";
  let arguments = (ins Variadic<ZJIT_Val>:$stack, Variadic<ZJIT_Val>:$locals,
                       Optional<ZJIT_State>:$caller);
  let results = (outs ZJIT_State:$result);
}

//===----------------------------------------------------------------------===//
// Control flow
//===----------------------------------------------------------------------===//

def EntriesOp : ZJIT_Op<"Entries", Any, [Terminator]> {
  let successors = (successor VariadicSuccessor<AnySuccessor>:$targets);
}

def EntryPointOp : ZN<"EntryPoint", Any, (ins)>;

def JumpOp : ZJIT_Op<"Jump", Any, [Terminator]> {
  let arguments = (ins Variadic<ZJIT_Val>:$args);
  let successors = (successor AnySuccessor:$target);
}

class ZJIT_CondBranch<string mnemonic, code fx, dag attrs = (ins)>
    : ZJIT_Op<mnemonic, fx, [Terminator, AttrSizedOperandSegments]> {
  let arguments = !con((ins ZJIT_Val:$val, Variadic<ZJIT_Val>:$trueArgs,
                            Variadic<ZJIT_Val>:$falseArgs), attrs);
  let successors = (successor AnySuccessor:$ifTrue, AnySuccessor:$ifFalse);
}

def CondBranchOp : ZJIT_CondBranch<"CondBranch", Any> {
  let summary = "Branch on a C boolean";
}
def CondBranchTestOp : ZJIT_CondBranch<"CondBranchTest", Guard> {
  let summary = "Branch on Ruby truthiness";
}
def CondBranchHasTypeOp : ZJIT_CondBranch<"CondBranchHasType", [{
    Effect::readWrite(getExpected().getTy().isSubtypeOfBits(bits::Immediate)
                          ? heaps::Empty : heaps::Memory,
                      heaps::Control) }],
    (ins ZJIT_TypeAttr:$expected)> {
  let summary = "Branch on a type test";
}

def ReturnOp : ZN<"Return", Any, (ins ZJIT_Val:$val), [Terminator]>;
def ThrowOp : ZN<"Throw", Any, (ins ZJIT_Val:$val, ZJIT_State:$state),
                 [Terminator]>;
def SideExitOp : ZN<"SideExit", Any, (ins ZJIT_State:$state), [Terminator]>;
def UnreachableOp : ZN<"Unreachable", Guard, (ins), [Terminator]>;
def BreakPointOp : ZN<"BreakPoint", Guard, (ins)>;

//===----------------------------------------------------------------------===//
// Guards and type refinement
//===----------------------------------------------------------------------===//

def RefineTypeOp : ZV<"RefineType", Empty,
                      (ins ZJIT_Val:$val, ZJIT_TypeAttr:$new_type)>;
def GuardTypeOp : ZV<"GuardType", [{
    Effect::readWrite(getGuardType().getTy().isSubtypeOfBits(bits::Immediate)
                          ? heaps::Empty : heaps::Memory,
                      heaps::Control) }],
    (ins ZJIT_Val:$val, ZJIT_State:$state, ZJIT_TypeAttr:$guard_type)>;
def GuardBitEqualsOp : ZV<"GuardBitEquals", Guard,
    (ins ZJIT_Val:$val, ZJIT_State:$state, ZJIT_TypeAttr:$expected)> {
  let description = [{
    `expected` is the type of the expected `Const` (`Type::from_const`), which
    pins down both its kind and its value.
  }];
}
def GuardAnyBitSetOp : ZV<"GuardAnyBitSet", Guard,
                          (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def GuardNoBitsSetOp : ZV<"GuardNoBitsSet", Guard,
                          (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def GuardNotNullOp : ZV<"GuardNotNull", Guard,
                        (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def GuardGreaterEqOp : ZV<"GuardGreaterEq", Guard,
    (ins ZJIT_Val:$left, ZJIT_Val:$right, ZJIT_State:$state)>;
def GuardLessOp : ZV<"GuardLess", Guard,
    (ins ZJIT_Val:$left, ZJIT_Val:$right, ZJIT_State:$state)>;

def PatchPointOp : ZN<"PatchPoint",
    [{ Effect::readWrite(heaps::PatchPoint, heaps::Control) }],
    (ins ZJIT_State:$state, StrAttr:$invariant)> {
  let description = [{
    `invariant` spells out every field of the `Invariant`, so two patch points
    assert the same invariant iff the strings are equal.
  }];
}
def CheckInterruptsOp : ZN<"CheckInterrupts",
    [{ Effect::readWrite(heaps::InterruptFlag, heaps::Control) }],
    (ins ZJIT_State:$state)>;
def IncrCounterOp : ZN<"IncrCounter",
    [{ Effect::readWrite(heaps::Empty, heaps::Stats) }], (ins)>;
def IncrCounterPtrOp : ZN<"IncrCounterPtr",
    [{ Effect::readWrite(heaps::Empty, heaps::Stats) }], (ins)>;

//===----------------------------------------------------------------------===//
// Booleans and integers
//===----------------------------------------------------------------------===//

def TestOp : ZV<"Test", Empty, (ins ZJIT_Val:$val)>;
def IsBitEqualOp : ZV<"IsBitEqual", Empty,
                      (ins ZJIT_Val:$left, ZJIT_Val:$right)>;
def IsBitNotEqualOp : ZV<"IsBitNotEqual", Empty,
                         (ins ZJIT_Val:$left, ZJIT_Val:$right)>;
def BoxBoolOp : ZV<"BoxBool", Empty, (ins ZJIT_Val:$val)>;
def BoolNegateOp : ZV<"BoolNegate", Empty, (ins ZJIT_Val:$val)>;
def BoxFixnumOp : ZV<"BoxFixnum", Empty,
                     (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def UnboxFixnumOp : ZV<"UnboxFixnum", Empty, (ins ZJIT_Val:$val)>;
def FixnumArefOp : ZV<"FixnumAref", Empty,
                      (ins ZJIT_Val:$recv, ZJIT_Val:$index)>;
def FixnumBitCheckOp : ZV<"FixnumBitCheck", Empty,
                          (ins ZJIT_Val:$val, I64Attr:$index)>;

class ZJIT_BinOpWithState<string mnemonic, code fx>
    : ZV<mnemonic, fx,
         (ins ZJIT_Val:$left, ZJIT_Val:$right, ZJIT_State:$state)>;
class ZJIT_BinOp<string mnemonic>
    : ZV<mnemonic, Empty, (ins ZJIT_Val:$left, ZJIT_Val:$right)>;

def FixnumAddOp : ZJIT_BinOpWithState<"FixnumAdd", Empty>;
def FixnumSubOp : ZJIT_BinOpWithState<"FixnumSub", Empty>;
def FixnumMultOp : ZJIT_BinOpWithState<"FixnumMult", Empty>;
def FixnumDivOp : ZJIT_BinOpWithState<"FixnumDiv", Any>;
def FixnumModOp : ZJIT_BinOpWithState<"FixnumMod", Any>;
def FixnumLShiftOp : ZJIT_BinOpWithState<"FixnumLShift", Empty>;
def FixnumEqOp : ZJIT_BinOp<"FixnumEq">;
def FixnumLtOp : ZJIT_BinOp<"FixnumLt">;
def FixnumLeOp : ZJIT_BinOp<"FixnumLe">;
def FixnumGtOp : ZJIT_BinOp<"FixnumGt">;
def FixnumGeOp : ZJIT_BinOp<"FixnumGe">;
def FixnumAndOp : ZJIT_BinOp<"FixnumAnd">;
def FixnumOrOp : ZJIT_BinOp<"FixnumOr">;
def FixnumXorOp : ZJIT_BinOp<"FixnumXor">;
def FixnumRShiftOp : ZJIT_BinOp<"FixnumRShift">;
def IntAddOp : ZJIT_BinOp<"IntAdd">;
def IntLtOp : ZJIT_BinOp<"IntLt">;
def IntAndOp : ZJIT_BinOp<"IntAnd">;
def IntOrOp : ZJIT_BinOp<"IntOr">;

class ZJIT_FloatBinOp<string mnemonic>
    : ZV<mnemonic, Any,
         (ins ZJIT_Val:$recv, ZJIT_Val:$other, ZJIT_State:$state)>;
def FloatAddOp : ZJIT_FloatBinOp<"FloatAdd">;
def FloatSubOp : ZJIT_FloatBinOp<"FloatSub">;
def FloatMulOp : ZJIT_FloatBinOp<"FloatMul">;
def FloatDivOp : ZJIT_FloatBinOp<"FloatDiv">;
def FloatToIntOp : ZV<"FloatToInt", Any,
                      (ins ZJIT_Val:$recv, ZJIT_State:$state)>;

//===----------------------------------------------------------------------===//
// Strings
//===----------------------------------------------------------------------===//

def StringCopyOp : ZV<"StringCopy", Allocates,
                      (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def StringInternOp : ZV<"StringIntern", Any,
                        (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def StringConcatOp : ZV<"StringConcat", Any,
    (ins Variadic<ZJIT_Val>:$strings, ZJIT_State:$state)>;
def StringCoderangeOp : ZV<"StringCoderange",
    [{ Effect::readWrite(heaps::Other, heaps::Other) }],
    (ins ZJIT_Val:$string, ZJIT_Val:$cached)>;
def StringGetbyteOp : ZV<"StringGetbyte",
    [{ Effect::readWrite(heaps::Other, heaps::Empty) }],
    (ins ZJIT_Val:$string, ZJIT_Val:$index)>;
def StringBytesliceOp : ZV<"StringByteslice",
    [{ effects::Allocates.unionWith(Effect::reads(heaps::Other)) }],
    (ins ZJIT_Val:$string, ZJIT_Val:$beg, ZJIT_Val:$len, ZJIT_State:$state)>;
def StringSetbyteFixnumOp : ZV<"StringSetbyteFixnum", Any,
    (ins ZJIT_Val:$string, ZJIT_Val:$index, ZJIT_Val:$value)>;
def StringAppendOp : ZV<"StringAppend", Any,
    (ins ZJIT_Val:$recv, ZJIT_Val:$other, ZJIT_State:$state)>;
def StringAppendCodepointOp : ZV<"StringAppendCodepoint", Any,
    (ins ZJIT_Val:$recv, ZJIT_Val:$other, ZJIT_State:$state)>;
def StringEqualOp : ZV<"StringEqual", WritesAllocator,
                       (ins ZJIT_Val:$left, ZJIT_Val:$right)>;
def LoadFixnumOp : ZV<"LoadFixnum", [{ Effect::reads(heaps::Other) }],
                      (ins ZJIT_Val:$ptr)>;
def ToRegexpOp : ZV<"ToRegexp", Any,
                    (ins Variadic<ZJIT_Val>:$values, ZJIT_State:$state)>;
def AnyToStringOp : ZV<"AnyToString", Any,
                       (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def FixnumToStringOp : ZV<"FixnumToString", Allocates,
                          (ins ZJIT_Val:$val, ZJIT_State:$state)>;

//===----------------------------------------------------------------------===//
// Arrays, hashes, ranges, allocation
//===----------------------------------------------------------------------===//

def PutSpecialObjectOp : ZV<"PutSpecialObject", Any, (ins ZJIT_State:$state)>;
def ToArrayOp : ZV<"ToArray", Any, (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def ToNewArrayOp : ZV<"ToNewArray", Any,
                      (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def NewArrayOp : ZV<"NewArray", Allocates,
                    (ins Variadic<ZJIT_Val>:$elements, ZJIT_State:$state)>;
def NewHashOp : ZV<"NewHash", [{
    // Operands may be hashed and compared, which can run arbitrary code. Empty
    // hashes are definitely elidable.
    getElements().empty() ? Effect::writes(heaps::Allocator) : effects::Any }],
    (ins Variadic<ZJIT_Val>:$elements, ZJIT_State:$state)>;
def NewRangeOp : ZV<"NewRange", Any,
    (ins ZJIT_Val:$low, ZJIT_Val:$high, ZJIT_State:$state)>;
def NewRangeFixnumOp : ZV<"NewRangeFixnum", Allocates,
    (ins ZJIT_Val:$low, ZJIT_Val:$high, ZJIT_State:$state)>;
def ArrayDupOp : ZV<"ArrayDup", Allocates,
                    (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def ArrayHashOp : ZV<"ArrayHash", Any,
                     (ins Variadic<ZJIT_Val>:$elements, ZJIT_State:$state)>;
def ArrayMaxOp : ZV<"ArrayMax", Any,
                    (ins Variadic<ZJIT_Val>:$elements, ZJIT_State:$state)>;
def ArrayMinOp : ZV<"ArrayMin", Any,
                    (ins Variadic<ZJIT_Val>:$elements, ZJIT_State:$state)>;
def ArrayIncludeOp : ZV<"ArrayInclude", Any,
    (ins Variadic<ZJIT_Val>:$elements, ZJIT_Val:$target, ZJIT_State:$state)>;
def ArrayPackBufferOp : ZV<"ArrayPackBuffer", Any,
    (ins Variadic<ZJIT_Val>:$elements, ZJIT_Val:$fmt,
         Optional<ZJIT_Val>:$buffer, ZJIT_State:$state),
    [AttrSizedOperandSegments]>;
def DupArrayIncludeOp : ZV<"DupArrayInclude", Any,
                           (ins ZJIT_Val:$target, ZJIT_State:$state)>;
def ArrayExtendOp : ZN<"ArrayExtend", Any,
    (ins ZJIT_Val:$left, ZJIT_Val:$right, ZJIT_State:$state)>;
def ArrayPushOp : ZN<"ArrayPush", Any,
    (ins ZJIT_Val:$array, ZJIT_Val:$val, ZJIT_State:$state)>;
def ArrayArefOp : ZV<"ArrayAref", ReadsMemory,
                     (ins ZJIT_Val:$array, ZJIT_Val:$index)>;
def ArrayArefCheckedOp : ZV<"ArrayArefChecked", ReadsMemory,
    (ins ZJIT_Val:$array, ZJIT_Val:$index, ZJIT_Val:$length)>;
def ArrayStoreOp : ZN<"ArrayStore", Any,
    (ins ZJIT_Val:$array, ZJIT_Val:$index, ZJIT_Val:$val, ZJIT_State:$state)>;
def ArrayPopOp : ZV<"ArrayPop", Any,
                    (ins ZJIT_Val:$array, ZJIT_State:$state)>;
def ArrayLengthOp : ZV<"ArrayLength", [{ Effect::writes(heaps::Empty) }],
                       (ins ZJIT_Val:$array)>;
def AdjustBoundsOp : ZV<"AdjustBounds", Empty,
                        (ins ZJIT_Val:$index, ZJIT_Val:$length)>;
def HashArefOp : ZV<"HashAref", Any,
    (ins ZJIT_Val:$hash, ZJIT_Val:$key, ZJIT_State:$state)>;
def HashAsetOp : ZN<"HashAset", Any,
    (ins ZJIT_Val:$hash, ZJIT_Val:$key, ZJIT_Val:$val, ZJIT_State:$state)>;
def HashDupOp : ZV<"HashDup", Allocates,
                   (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def ObjectAllocOp : ZV<"ObjectAlloc", Any,
                       (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def ObjectAllocClassOp : ZV<"ObjectAllocClass", Allocates,
                            (ins ZJIT_State:$state)>;

//===----------------------------------------------------------------------===//
// Type and definedness queries
//===----------------------------------------------------------------------===//

def IsMethodCfuncOp : ZV<"IsMethodCfunc", Any,
                         (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def DefinedOp : ZV<"Defined", Any, (ins ZJIT_Val:$v, ZJIT_State:$state)>;
def GetConstantOp : ZV<"GetConstant", Any,
    (ins ZJIT_Val:$klass, ZJIT_Val:$allow_nil, ZJIT_State:$state)>;
def GetConstantPathOp : ZV<"GetConstantPath", Any, (ins ZJIT_State:$state)>;
def IsBlockGivenOp : ZV<"IsBlockGiven", Empty, (ins ZJIT_Val:$block_handler)>;
def IsAOp : ZV<"IsA", ReadsMemory, (ins ZJIT_Val:$val, ZJIT_Val:$klass)> {
  let description = [{
    Reads the class of the value and walks the class hierarchy, which is
    modelled as reading Memory.
  }];
}
def CheckMatchOp : ZV<"CheckMatch", Any,
    (ins ZJIT_Val:$target, ZJIT_Val:$pattern, ZJIT_State:$state)>;

//===----------------------------------------------------------------------===//
// Variables
//===----------------------------------------------------------------------===//

def GetGlobalOp : ZV<"GetGlobal", Any, (ins ZJIT_State:$state)>;
def SetGlobalOp : ZN<"SetGlobal", Any, (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def GetIvarOp : ZV<"GetIvar", Any, (ins ZJIT_Val:$self_val, ZJIT_State:$state)>;
def SetIvarOp : ZN<"SetIvar", Any,
    (ins ZJIT_Val:$self_val, ZJIT_Val:$val, ZJIT_State:$state)>;
def DefinedIvarOp : ZV<"DefinedIvar", Any,
                       (ins ZJIT_Val:$self_val, ZJIT_State:$state)>;
def GetClassVarOp : ZV<"GetClassVar", Any, (ins ZJIT_State:$state)>;
def SetClassVarOp : ZN<"SetClassVar", Any,
                       (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def GetBlockParamOp : ZV<"GetBlockParam", Any, (ins ZJIT_State:$state)>;
def SymToProcOp : ZV<"SymToProc", Any, (ins ZJIT_State:$state)>;
def SetLocalOp : ZN<"SetLocal", Any, (ins ZJIT_Val:$val, ZJIT_State:$state)>;
def GetSpecialSymbolOp : ZV<"GetSpecialSymbol", Any, (ins ZJIT_State:$state)>;
def GetSpecialNumberOp : ZV<"GetSpecialNumber", Any, (ins ZJIT_State:$state)>;
def IsBlockParamModifiedOp : ZV<"IsBlockParamModified", Empty,
                                (ins ZJIT_Val:$flags)>;

//===----------------------------------------------------------------------===//
// Frame and memory access
//===----------------------------------------------------------------------===//

def LoadPCOp : ZV<"LoadPC", [{ Effect::readWrite(heaps::PC, heaps::Empty) }],
                  (ins)>;
def LoadECOp : ZV<"LoadEC", Empty, (ins)>;
def LoadSPOp : ZV<"LoadSP", Empty, (ins)>;
def LoadSelfOp : ZV<"LoadSelf",
    [{ Effect::readWrite(heaps::Frame, heaps::Empty) }], (ins)>;
def GetEPOp : ZV<"GetEP", ReadsMemory, (ins)>;
def LoadFieldOp : ZV<"LoadField", ReadsMemory,
                     (ins ZJIT_Val:$recv, I32Attr:$offset)>;
def StoreFieldOp : ZN<"StoreField",
    [{ Effect::readWrite(heaps::Empty, heaps::Memory) }],
    (ins ZJIT_Val:$recv, ZJIT_Val:$val, I32Attr:$offset)>;
def WriteBarrierOp : ZN<"WriteBarrier", [{
    // Can write object flags and mark bits.
    Effect::readWrite(heaps::Allocator,
                      heaps::Allocator.unionWith(heaps::Memory)) }],
    (ins ZJIT_Val:$recv, ZJIT_Val:$val)>;

//===----------------------------------------------------------------------===//
// Calls
//===----------------------------------------------------------------------===//

def CCallOp : ZV<"CCall",
    [{ getElidable() ? Effect::writes(heaps::Allocator) : effects::Any }],
    (ins ZJIT_Val:$recv, Variadic<ZJIT_Val>:$args, BoolAttr:$elidable)>;
def CCallWithFrameOp : ZV<"CCallWithFrame",
    [{ getElidable() ? Effect::writes(heaps::Allocator) : effects::Any }],
    (ins ZJIT_Val:$recv, Variadic<ZJIT_Val>:$args, ZJIT_State:$state,
         BoolAttr:$elidable)>;
def CCallVariadicOp : ZV<"CCallVariadic", Any,
    (ins ZJIT_Val:$recv, Variadic<ZJIT_Val>:$args, ZJIT_State:$state)>;

class ZJIT_Send<string mnemonic>
    : ZV<mnemonic, Any,
         (ins ZJIT_Val:$recv, Variadic<ZJIT_Val>:$args, ZJIT_State:$state)>;
def SendOp : ZJIT_Send<"Send">;
def SendForwardOp : ZJIT_Send<"SendForward">;
def InvokeSuperOp : ZJIT_Send<"InvokeSuper">;
def InvokeSuperForwardOp : ZJIT_Send<"InvokeSuperForward">;
def InvokeProcOp : ZJIT_Send<"InvokeProc">;
def InvokeBuiltinOp : ZJIT_Send<"InvokeBuiltin">;
def InvokeBlockOp : ZV<"InvokeBlock", Any,
                       (ins Variadic<ZJIT_Val>:$args, ZJIT_State:$state)>;
def InvokeBlockIfuncOp : ZV<"InvokeBlockIfunc", Any,
    (ins ZJIT_Val:$block_handler, Variadic<ZJIT_Val>:$args,
         ZJIT_State:$state)>;
def InvokeBlockIseqDirectOp : ZV<"InvokeBlockIseqDirect", Any,
    (ins ZJIT_Val:$captured, Variadic<ZJIT_Val>:$args, ZJIT_State:$state)>;
def SendDirectOp : ZV<"SendDirect", Any,
    (ins ZJIT_Val:$recv, Variadic<ZJIT_Val>:$args, Optional<ZJIT_Val>:$block,
         ZJIT_State:$state, ZJIT_State:$exit_state),
    [AttrSizedOperandSegments]>;

def PushInlineFrameOp : ZN<"PushInlineFrame", [{
    // Spills caller PC, SP, locals, and stack and installs a new CFP. May side
    // exit on stack overflow. Does not allocate or invalidate patch points.
    Effect::readWrite(heaps::Memory,
                      heaps::Frame.unionWith(heaps::Other)
                          .unionWith(heaps::Control)) }],
    (ins ZJIT_Val:$recv, Optional<ZJIT_Val>:$block, ZJIT_State:$state,
         ZJIT_State:$exit_state, Optional<ZJIT_Val>:$captured),
    [AttrSizedOperandSegments]>;
def PopInlineFrameOp : ZN<"PopInlineFrame",
    [{ Effect::readWrite(heaps::Empty, heaps::Other) }],
    (ins ZJIT_State:$state)>;

#endif // ZJIT_OPS
