//! The way from HIR to machine code: an assembler-like interface that builds a function in
//! MLIR's LLVM dialect through libzjit-mlir, which has LLVM compile it.
//!
//! There are no physical registers here. [EC] is a parameter of the function, [CFP] and [SP]
//! are variables that LLVM turns into SSA values, and [NATIVE_BASE_PTR] is the top of an area
//! of the native frame that we lay out ourselves, since the VM reads it while the function is
//! in a call.

use std::collections::HashMap;
use std::ffi::{c_int, CStr, CString};
use std::fmt;

use crate::cruby::*;
use crate::hir::{self, Invariant, SideExitReason};
use crate::jit_frame::PendingJITFrame;
use crate::options::{get_option, get_option_ref, DumpDisasm, TraceExits};
use crate::payload::JITFrame;
use crate::stats::{incr_counter_by, side_exit_counter, CompileError, Counter};
use crate::virtualmem::CodePtr;

mod code_block;
pub mod exit;
pub mod llvm;

pub use code_block::CodeBlock;
use exit::{Capture, ExitSite, EXIT_CALL_BYTES, PATCH_POINT_BYTES};
use llvm::*;

/// A basic block of the function being built
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct BlockId(pub usize);

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "l{}", self.0)
    }
}

/// The values that generated code always has at hand
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Reg {
    /// The execution context
    Ec,
    /// The control frame of the frame being run, which changes around inlined calls
    Cfp,
    /// The base of the operand stack of the frame being run
    Sp,
    /// The top of the frame area: slot `i` is at `NATIVE_BASE_PTR - 8 * i`
    NativeBase,
}

pub const EC: Opnd = Opnd::Reg(Reg::Ec);
pub const CFP: Opnd = Opnd::Reg(Reg::Cfp);
pub const SP: Opnd = Opnd::Reg(Reg::Sp);
pub const NATIVE_BASE_PTR: Opnd = Opnd::Reg(Reg::NativeBase);

/// Memory operand base
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum MemBase {
    Reg(Reg),
    VReg(CgValue),
}

/// Memory location
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Mem {
    pub base: MemBase,
    pub disp: i32,
    pub num_bits: u8,
}

/// Operand to an instruction
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Opnd {
    None,
    /// Ruby object. A heap object is read out of the oopmap wherever it is used.
    Value(VALUE),
    /// Result of an earlier instruction, or a parameter. `num_bits` is how many
    /// of its bits are meaningful; the others are zero.
    VReg { idx: CgValue, num_bits: u8 },
    Imm(i64),
    UImm(u64),
    Mem(Mem),
    Reg(Reg),
}

impl fmt::Debug for Opnd {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        use Opnd::*;
        match self {
            Self::None => write!(fmt, "None"),
            Value(val) => write!(fmt, "Value({val:?})"),
            VReg { idx, num_bits } if *num_bits == 64 => write!(fmt, "v{idx}"),
            VReg { idx, num_bits } => write!(fmt, "v{idx}:i{num_bits}"),
            Imm(signed) => write!(fmt, "{signed:x}_i64"),
            UImm(unsigned) => write!(fmt, "{unsigned:x}_u64"),
            Mem(mem) => write!(fmt, "{mem:?}"),
            Reg(reg) => write!(fmt, "{reg:?}"),
        }
    }
}

impl fmt::Display for Opnd {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl Opnd {
    /// Convenience constructor for memory operands
    pub fn mem(num_bits: u8, base: Opnd, disp: i32) -> Self {
        let base = match base {
            Opnd::Reg(reg) => MemBase::Reg(reg),
            Opnd::VReg { idx, .. } => MemBase::VReg(idx),
            _ => unreachable!("memory operand with non-register base: {base:?}"),
        };
        Opnd::Mem(Mem { base, disp, num_bits })
    }

    /// Constructor for constant pointer operand
    pub fn const_ptr<T>(ptr: *const T) -> Self {
        Opnd::UImm(ptr as u64)
    }

    pub fn is_vreg(&self) -> bool {
        matches!(self, Opnd::VReg { .. })
    }

    /// Get the size in bits for this operand if there is one.
    pub fn num_bits(&self) -> Option<u8> {
        match *self {
            Opnd::Mem(Mem { num_bits, .. }) => Some(num_bits),
            Opnd::VReg { num_bits, .. } => Some(num_bits),
            Opnd::Reg(_) => Some(64),
            _ => None,
        }
    }

    /// Return Opnd with a given num_bits if self has num_bits. Panic otherwise.
    #[track_caller]
    pub fn with_num_bits(&self, num_bits: u8) -> Opnd {
        assert!(num_bits == 8 || num_bits == 16 || num_bits == 32 || num_bits == 64);
        match *self {
            Opnd::Mem(Mem { base, disp, .. }) => Opnd::Mem(Mem { base, disp, num_bits }),
            Opnd::VReg { idx, .. } => Opnd::VReg { idx, num_bits },
            _ => unreachable!("with_num_bits should not be used for: {self:?}"),
        }
    }
}

impl From<usize> for Opnd {
    fn from(value: usize) -> Self {
        Opnd::UImm(value as u64)
    }
}

impl From<u64> for Opnd {
    fn from(value: u64) -> Self {
        Opnd::UImm(value)
    }
}

impl From<i64> for Opnd {
    fn from(value: i64) -> Self {
        Opnd::Imm(value)
    }
}

impl From<i32> for Opnd {
    fn from(value: i32) -> Self {
        Opnd::Imm(value.into())
    }
}

impl From<u32> for Opnd {
    fn from(value: u32) -> Self {
        Opnd::UImm(value as u64)
    }
}

impl From<VALUE> for Opnd {
    fn from(value: VALUE) -> Self {
        Opnd::Value(value)
    }
}

/// Block handler of a frame that generated code pushes
#[derive(Clone, Copy, Debug)]
pub enum BlockHandler {
    Iseq(IseqPtr),
    Proc(Opnd),
}

/// Context for a side exit. If `SideExit` matches, it reuses the same code.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SideExit {
    pub pc: Opnd,
    pub vm_stack_size: usize,
    pub iseq: IseqPtr,
    /// Stack map for the top-most frame and any inlined frames below.
    pub stack_map: SideExitStackMap,
    /// If set, the side exit will invalidate the compiled ISEQ for recompilation.
    pub recompile: Option<SideExitRecompile>,
}

/// The stack map of a side exit. The `JITFrame` that carries it is allocated once the
/// function compiles.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SideExitStackMap {
    pub stack: Vec<StackMapEntry>,
    pub frame_depth: usize,
    pub jit_frame: PendingJITFrame,
}

/// Metadata for the recompile callback on side exit.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SideExitRecompile {
    /// The compiled unit whose version must be invalidated to force a recompile. For inlined
    /// methods, this will be the outer function it was inlined into.
    pub compiled_iseq: Opnd,
}

/// Payload of `Target::SideExit`
#[derive(Clone)]
pub struct SideExitTarget {
    /// Context used for compiling the side exit.
    pub exit: SideExit,
    /// We use this to increment exit counters.
    pub reason: SideExitReason,
}

/// An edge to a block, with the arguments for its parameters
#[derive(Clone, Debug)]
pub struct BranchEdge {
    pub target: BlockId,
    pub args: Vec<Opnd>,
}

/// Branch target (something that we can jump to)
#[derive(Clone)]
pub enum Target {
    /// A block of the function
    Block(Box<BranchEdge>),
    /// Leave the function for the interpreter, which resumes from the given state
    SideExit(Box<SideExitTarget>),
    /// Return `Qundef` from the function. For when the frames are already what the
    /// interpreter expects.
    ExitRet,
}

impl Target {
    pub fn block(target: BlockId, args: Vec<Opnd>) -> Target {
        Target::Block(Box::new(BranchEdge { target, args }))
    }
}

/// Entry in a JITFrame stack map. These are opcodes for zjit_materialize_frames(),
/// which walks them in order moving a write cursor down the VM stack.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum StackMapEntry {
    /// Immediate Ruby VALUE or VReg to materialize.
    Opnd(Opnd),
    /// Number of VM stack slots to skip when materializing across inlined frames.
    Skip(usize),
    /// Anchor the write cursor on the SP saved in the frame area at
    /// `cfp->jit_return[-slot_index]`, plus `stack_size` VM slots. Emitted as
    /// the first entry by gen_prepare_non_leaf_call(); see
    /// [crate::jit_frame::StackMapWriter::base_ptr].
    BasePtr { slot_index: u32, stack_size: u32 },
    /// Move the write cursor past the frame's env data (me/cref, specval, flags),
    /// which already lives in VM stack memory, and start the frame's locals area.
    SkipVmEnvData,
    /// Boundary between two control frames that one stack map describes, emitted
    /// by `build_stack_map()` between an inlined callee and its caller. Moves the
    /// cursor past the callee's receiver slot if `receiver`, and resets the cursor
    /// to be not in the locals area. An inlined block has no receiver slot.
    PrevFrame { receiver: bool },
}

/// Conditions that the last [Assembler::cmp] or [Assembler::test] can be asked about
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cond {
    E, Ne, L, Le, G, Ge, B, Be, Z, Nz,
}

/// What the last [Assembler::cmp] or [Assembler::test] looked at
#[derive(Clone, Copy)]
struct Flags {
    test: bool,
    bits: c_int,
    left: CgValue,
    right: CgValue,
}

/// What the assembler knows about a block
#[derive(Clone, Copy)]
pub struct BlockInfo {
    pub hir_block_id: hir::BlockId,
    pub rpo_index: usize,
    terminated: bool,
}

/// The heap objects that generated code refers to. Each one lives in a slot that the code
/// reads, so that the GC can move the object; the ISEQ version keeps the slots and has the GC
/// mark them.
#[derive(Default)]
pub struct OopMap {
    slots: Vec<*mut VALUE>,
    index: HashMap<VALUE, *mut VALUE>,
}

impl OopMap {
    /// The slot that holds `value`
    pub fn slot(&mut self, value: VALUE) -> *const VALUE {
        debug_assert!(!value.special_const_p());
        *self.index.entry(value).or_insert_with(|| {
            let slot = Box::into_raw(Box::new(value));
            self.slots.push(slot);
            slot
        })
    }

    /// Hand the slots over to whoever keeps them alive from now on
    pub fn take(&mut self) -> Vec<*mut VALUE> {
        self.index.clear();
        std::mem::take(&mut self.slots)
    }
}

impl Drop for OopMap {
    fn drop(&mut self) {
        for slot in self.slots.drain(..) {
            drop(unsafe { Box::from_raw(slot) });
        }
    }
}

/// A side exit or patch point that is waiting for the function to compile
struct PendingSite {
    exit: SideExit,
    reason: SideExitReason,
    count_reason: bool,
    trace: bool,
    /// The VRegs that go in the interpreter's frames
    lives: Vec<CgValue>,
    /// For each `StackMapEntry::Opnd` of the exit that isn't an immediate, where its value comes from
    captures: Vec<Capture>,
    /// The assumptions, if this is a patch point
    invariants: Vec<Invariant>,
}

/// The result of [Assembler::compile]
pub struct CompiledCode {
    /// Where the function starts
    pub entry: CodePtr,
    /// The address of each patch point
    pub patch_points: Vec<(Invariant, CodePtr)>,
    /// The slots of the heap objects that the code refers to
    pub oops: Vec<*mut VALUE>,
    /// For each [Assembler::jit_call_patchable], where its call instruction is. It's in several
    /// places when LLVM made copies of the call, and nowhere when LLVM found it to be unreachable.
    pub calls: Vec<Vec<CodePtr>>,
}

/// Stack map IDs from here on are for patchable calls
const CALL_ID_BASE: u64 = 1 << 32;

/// Number of the function parameters that aren't arguments: ec, cfp, sp and the entry to run
pub const NUM_FIXED_PARAMS: usize = 4;

/// Object through which we build one function
pub struct Assembler {
    lib: &'static CgLibrary,
    f: *mut CgFunction,
    blocks: Vec<BlockInfo>,
    current: usize,
    /// Whether the function has the calling convention of generated code
    jit: bool,
    ec_var: CgVar,
    cfp_var: CgVar,
    sp_var: CgVar,
    frame_base: CgValue,
    flags: Option<Flags>,
    oopmap: OopMap,
    /// Frame slots that stack maps of non-leaf calls refer to for heap objects
    oop_frame_slots: HashMap<VALUE, i32>,
    /// The block that returns `Qundef`
    exit_ret: Option<CgBlock>,
    sites: Vec<PendingSite>,
    exit_blocks: HashMap<(SideExit, Option<String>), CgBlock>,
    /// The number of calls emitted so far, to tell if there's one between two patch points
    num_calls: usize,
    /// The number of patchable calls emitted so far
    num_patchable_calls: usize,
    /// The frame map that the next [Self::jit_call_patchable] takes
    pending_frame_map: Option<FrameMap>,
    /// The frame map of each patchable call
    frame_maps: Vec<FrameMap>,
    /// The block, `num_calls`, and site of the patch point emitted last
    last_patch_point: Option<(usize, usize, usize)>,
    /// The size of the VM stack that the next C call must leave alone
    leaf_ccall_stack_size: Option<usize>,
}

impl Drop for Assembler {
    fn drop(&mut self) {
        unsafe { (self.lib.function_free)(self.f) };
    }
}

impl Assembler {
    /// Start a function that takes ec, cfp, sp, the index of the entry to run, and `num_args`
    /// arguments. The first `fixed_frame_slots` slots of the frame area are the caller's to use.
    /// The current block is the one the function starts at. The function has the calling
    /// convention of generated code: [Assembler::jit_call_opnd] and [exit::zjit_enter] call it.
    pub fn new(num_args: usize, fixed_frame_slots: usize) -> Self {
        Self::new_with_cc(num_args, fixed_frame_slots, true)
    }

    /// Like [Assembler::new], but the function has the C calling convention
    pub fn new_c(num_args: usize, fixed_frame_slots: usize) -> Self {
        Self::new_with_cc(num_args, fixed_frame_slots, false)
    }

    fn new_with_cc(num_args: usize, fixed_frame_slots: usize, jit: bool) -> Self {
        let lib = CgLibrary::get();
        let f = unsafe { (lib.function_new)(c"zjit_fn".as_ptr(), (NUM_FIXED_PARAMS + num_args) as c_int, fixed_frame_slots as c_int) };
        unsafe {
            if jit {
                (lib.set_jit_cc)(f);
            }
            let ec_var = (lib.var_new)(f);
            (lib.var_set)(f, ec_var, (lib.param)(f, 0));
            let cfp_var = (lib.var_new)(f);
            (lib.var_set)(f, cfp_var, (lib.param)(f, 1));
            let sp_var = (lib.var_new)(f);
            (lib.var_set)(f, sp_var, (lib.param)(f, 2));
            let frame_base = (lib.frame_base)(f);
            Assembler {
                lib,
                f,
                blocks: vec![BlockInfo { hir_block_id: hir::BlockId(0), rpo_index: 0, terminated: false }],
                current: 0,
                jit,
                ec_var,
                cfp_var,
                sp_var,
                frame_base,
                flags: None,
                oopmap: OopMap::default(),
                oop_frame_slots: HashMap::new(),
                exit_ret: None,
                sites: vec![],
                exit_blocks: HashMap::new(),
                num_calls: 0,
                num_patchable_calls: 0,
                pending_frame_map: None,
                frame_maps: vec![],
                last_patch_point: None,
                leaf_ccall_stack_size: None,
            }
        }
    }

    // ---- Blocks ----

    fn new_cg_block(&mut self, hir_block_id: hir::BlockId, rpo_index: usize) -> usize {
        let block = unsafe { (self.lib.block_new)(self.f) } as usize;
        assert_eq!(block, self.blocks.len());
        self.blocks.push(BlockInfo { hir_block_id, rpo_index, terminated: false });
        block
    }

    /// Make a block for (part of) an HIR block
    pub fn new_block(&mut self, hir_block_id: hir::BlockId, _is_entry: bool, rpo_index: usize) -> BlockId {
        BlockId(self.new_cg_block(hir_block_id, rpo_index))
    }

    /// Make a block that continues the HIR block being compiled
    pub fn new_block_here(&mut self) -> BlockId {
        let BlockInfo { hir_block_id, rpo_index, .. } = self.blocks[self.current];
        BlockId(self.new_cg_block(hir_block_id, rpo_index))
    }

    pub fn set_current_block(&mut self, block: BlockId) {
        self.current = block.0;
        self.flags = None;
        unsafe { (self.lib.set_block)(self.f, block.0 as CgBlock) };
    }

    pub fn current_block(&self) -> BlockInfo {
        self.blocks[self.current]
    }

    pub fn current_block_id(&self) -> BlockId {
        BlockId(self.current)
    }

    /// Give the current block one more parameter
    pub fn new_block_param(&mut self, num_bits: u8) -> Opnd {
        let idx = unsafe { (self.lib.block_add_param)(self.f, self.current as CgBlock) };
        Opnd::VReg { idx, num_bits }
    }

    /// The function's `idx`-th argument
    pub fn param(&mut self, idx: usize) -> Opnd {
        let idx = unsafe { (self.lib.param)(self.f, (NUM_FIXED_PARAMS + idx) as c_int) };
        Opnd::VReg { idx, num_bits: 64 }
    }

    /// The entry that the caller asked for
    pub fn selector(&mut self) -> Opnd {
        let idx = unsafe { (self.lib.param)(self.f, (NUM_FIXED_PARAMS - 1) as c_int) };
        Opnd::VReg { idx, num_bits: 64 }
    }

    /// The address that the function returns to
    pub fn return_address(&mut self) -> Opnd {
        let f = self.open();
        let idx = unsafe { (self.lib.return_address)(f) };
        Opnd::VReg { idx, num_bits: 64 }
    }

    /// End the block the function starts at by going to the entry that the caller asked for:
    /// `entries[i]` when it passed `i`.
    pub fn entry_switch(&mut self, entries: &[BlockId]) {
        let f = self.open();
        let BlockInfo { hir_block_id, rpo_index, .. } = self.blocks[self.current];
        let selector = unsafe { (self.lib.param)(f, 3) };
        let otherwise = self.new_cg_block(hir_block_id, rpo_index);
        let mut cases: Vec<CgBlock> = entries.iter().map(|block| block.0 as CgBlock).collect();
        // The exit handler continues at the block that returns Qundef. When the function only gets
        // there through patch points, nothing in it branches there, so keep the block with a
        // selector that no caller passes.
        if let Some(exit_ret) = self.exit_ret {
            cases.push(exit_ret);
        }
        unsafe { (self.lib.switch)(f, selector, otherwise as CgBlock, cases.as_ptr(), cases.len() as c_int) };
        self.blocks[self.current].terminated = true;
    }

    /// The function to emit into. Code after the end of a block can't be reached, but has to go
    /// somewhere.
    fn open(&mut self) -> *mut CgFunction {
        if self.blocks[self.current].terminated {
            let block = self.new_block_here();
            self.set_current_block(block);
        }
        self.f
    }

    fn terminate(&mut self) {
        self.blocks[self.current].terminated = true;
        self.flags = None;
    }

    // ---- Operands ----

    fn constant(&mut self, value: i64) -> CgValue {
        let f = self.open();
        unsafe { (self.lib.constant)(f, value) }
    }

    fn reg(&mut self, reg: Reg) -> CgValue {
        let f = self.open();
        match reg {
            Reg::Ec => unsafe { (self.lib.var_get)(f, self.ec_var) },
            Reg::Cfp => unsafe { (self.lib.var_get)(f, self.cfp_var) },
            Reg::Sp => unsafe { (self.lib.var_get)(f, self.sp_var) },
            Reg::NativeBase => self.frame_base,
        }
    }

    fn mem_base(&mut self, base: MemBase) -> CgValue {
        match base {
            MemBase::Reg(reg) => self.reg(reg),
            MemBase::VReg(idx) => idx,
        }
    }

    /// The value of an operand, as a 64-bit integer
    fn val(&mut self, opnd: Opnd) -> CgValue {
        match opnd {
            Opnd::VReg { idx, .. } => idx,
            Opnd::Imm(value) => self.constant(value),
            Opnd::UImm(value) => self.constant(value as i64),
            Opnd::Value(value) if value.special_const_p() => self.constant(value.as_i64()),
            Opnd::Value(value) => {
                let slot = self.oopmap.slot(value);
                let address = self.constant(slot as i64);
                let f = self.open();
                unsafe { (self.lib.load)(f, address, 0, 64, 0) }
            }
            Opnd::Mem(Mem { base, disp, num_bits }) => {
                let base = self.mem_base(base);
                let f = self.open();
                unsafe { (self.lib.load)(f, base, disp as i64, num_bits as c_int, 0) }
            }
            Opnd::Reg(reg) => self.reg(reg),
            Opnd::None => unreachable!("Opnd::None has no value"),
        }
    }

    fn vals(&mut self, opnds: &[Opnd]) -> Vec<CgValue> {
        opnds.iter().map(|&opnd| self.val(opnd)).collect()
    }

    /// The number of bits that an operation on these operands works on
    fn bits_of(left: Opnd, right: Opnd) -> u8 {
        left.num_bits().or(right.num_bits()).unwrap_or(64)
    }

    // ---- Arithmetic ----

    fn binop(&mut self, kind: c_int, left: Opnd, right: Opnd) -> Opnd {
        let num_bits = Self::bits_of(left, right);
        let (left, right) = (self.val(left), self.val(right));
        let f = self.open();
        let idx = unsafe { (self.lib.binop)(f, kind, num_bits as c_int, left, right) };
        Opnd::VReg { idx, num_bits }
    }

    pub fn add(&mut self, left: Opnd, right: Opnd) -> Opnd { self.binop(BINOP_ADD, left, right) }
    pub fn sub(&mut self, left: Opnd, right: Opnd) -> Opnd { self.binop(BINOP_SUB, left, right) }
    pub fn mul(&mut self, left: Opnd, right: Opnd) -> Opnd { self.binop(BINOP_MUL, left, right) }
    pub fn and(&mut self, left: Opnd, right: Opnd) -> Opnd { self.binop(BINOP_AND, left, right) }
    pub fn or(&mut self, left: Opnd, right: Opnd) -> Opnd { self.binop(BINOP_OR, left, right) }
    pub fn xor(&mut self, left: Opnd, right: Opnd) -> Opnd { self.binop(BINOP_XOR, left, right) }
    pub fn lshift(&mut self, opnd: Opnd, shift: Opnd) -> Opnd {
        let num_bits = opnd.num_bits().unwrap_or(64);
        self.shift(BINOP_SHL, num_bits, opnd, shift)
    }
    /// Arithmetic shift right
    pub fn rshift(&mut self, opnd: Opnd, shift: Opnd) -> Opnd {
        let num_bits = opnd.num_bits().unwrap_or(64);
        self.shift(BINOP_ASHR, num_bits, opnd, shift)
    }
    /// Logical shift right
    pub fn urshift(&mut self, opnd: Opnd, shift: Opnd) -> Opnd {
        let num_bits = opnd.num_bits().unwrap_or(64);
        self.shift(BINOP_LSHR, num_bits, opnd, shift)
    }

    fn shift(&mut self, kind: c_int, num_bits: u8, opnd: Opnd, shift: Opnd) -> Opnd {
        let (opnd, shift) = (self.val(opnd), self.val(shift));
        let f = self.open();
        let idx = unsafe { (self.lib.binop)(f, kind, num_bits as c_int, opnd, shift) };
        Opnd::VReg { idx, num_bits }
    }

    fn overflow(&mut self, kind: c_int, left: Opnd, right: Opnd) -> (Opnd, CgValue) {
        let (left, right) = (self.val(left), self.val(right));
        let f = self.open();
        let mut result: CgValue = 0;
        let overflowed = unsafe { (self.lib.overflow)(f, kind, 64, left, right, &mut result) };
        (Opnd::VReg { idx: result, num_bits: 64 }, overflowed)
    }

    /// `left + right` as signed 64-bit integers; go to `target` if that overflows
    pub fn add_jo(&mut self, left: Opnd, right: Opnd, target: Target) -> Opnd {
        let (result, overflowed) = self.overflow(BINOP_ADD, left, right);
        self.jump_if(overflowed, target);
        result
    }

    /// `left - right` as signed 64-bit integers; go to `target` if that overflows
    pub fn sub_jo(&mut self, left: Opnd, right: Opnd, target: Target) -> Opnd {
        let (result, overflowed) = self.overflow(BINOP_SUB, left, right);
        self.jump_if(overflowed, target);
        result
    }

    /// `left * right` as signed 64-bit integers; go to `target` if that overflows
    pub fn mul_jo(&mut self, left: Opnd, right: Opnd, target: Target) -> Opnd {
        let (result, overflowed) = self.overflow(BINOP_MUL, left, right);
        self.jump_if(overflowed, target);
        result
    }

    pub fn byteswap(&mut self, opnd: Opnd) -> Opnd {
        let num_bits = opnd.num_bits().unwrap_or(64);
        let value = self.val(opnd);
        let f = self.open();
        let idx = unsafe { (self.lib.bswap)(f, num_bits as c_int, value) };
        Opnd::VReg { idx, num_bits }
    }

    // ---- Memory ----

    /// The value of an operand as a VReg. Reads memory operands.
    pub fn load(&mut self, opnd: Opnd) -> Opnd {
        let num_bits = match opnd {
            Opnd::Mem(Mem { num_bits, .. }) | Opnd::VReg { num_bits, .. } => num_bits,
            _ => 64,
        };
        let idx = self.val(opnd);
        Opnd::VReg { idx, num_bits }
    }

    /// Emits a load for memory based operands and returns a vreg,
    /// otherwise returns recv.
    pub fn load_mem(&mut self, recv: Opnd) -> Opnd {
        match recv {
            Opnd::VReg { .. } => recv,
            _ => self.load(recv),
        }
    }

    /// Emits a load for constant based operands and returns a vreg,
    /// otherwise returns recv.
    pub fn load_imm(&mut self, recv: Opnd) -> Opnd {
        match recv {
            Opnd::Value { .. } | Opnd::UImm(_) | Opnd::Imm(_) => self.load(recv),
            _ => recv,
        }
    }

    /// The address of a memory operand
    pub fn lea(&mut self, opnd: Opnd) -> Opnd {
        let Opnd::Mem(Mem { base, disp, .. }) = opnd else {
            unreachable!("lea of a non-memory operand: {opnd:?}");
        };
        let base = self.mem_base(base);
        if disp == 0 {
            return Opnd::VReg { idx: base, num_bits: 64 };
        }
        let disp = self.constant(disp as i64);
        let f = self.open();
        let idx = unsafe { (self.lib.binop)(f, BINOP_ADD, 64, base, disp) };
        Opnd::VReg { idx, num_bits: 64 }
    }

    /// Write to memory
    pub fn store(&mut self, dest: Opnd, src: Opnd) {
        let Opnd::Mem(Mem { base, disp, num_bits }) = dest else {
            unreachable!("store to a non-memory operand: {dest:?}");
        };
        let value = self.val(src);
        let base = self.mem_base(base);
        let f = self.open();
        unsafe { (self.lib.store)(f, base, disp as i64, num_bits as c_int, value) };
    }

    /// Write to memory, or change what [CFP] or [SP] is from here on
    pub fn mov(&mut self, dest: Opnd, src: Opnd) {
        match dest {
            Opnd::Mem(_) => self.store(dest, src),
            Opnd::Reg(reg @ (Reg::Cfp | Reg::Sp)) => {
                let value = self.val(src);
                let var = if reg == Reg::Cfp { self.cfp_var } else { self.sp_var };
                let f = self.open();
                unsafe { (self.lib.var_set)(f, var, value) };
            }
            _ => unreachable!("mov to {dest:?}"),
        }
    }

    pub fn incr_counter(&mut self, mem: Opnd, value: Opnd) {
        let address = self.val(mem);
        let value = self.val(value);
        let f = self.open();
        unsafe {
            let old = (self.lib.load)(f, address, 0, 64, 0);
            let new = (self.lib.binop)(f, BINOP_ADD, 64, old, value);
            (self.lib.store)(f, address, 0, 64, new);
        }
    }

    /// Room in the native frame for `num_slots` values. Returns the address of the first.
    pub fn alloc_stack(&mut self, num_slots: usize) -> Opnd {
        let f = self.open();
        let idx = unsafe { (self.lib.alloc_stack)(f, num_slots as c_int) };
        Opnd::VReg { idx, num_bits: 64 }
    }

    // ---- Conditions ----

    pub fn cmp(&mut self, left: Opnd, right: Opnd) {
        let bits = Self::bits_of(left, right) as c_int;
        let (left, right) = (self.val(left), self.val(right));
        self.open();
        self.flags = Some(Flags { test: false, bits, left, right });
    }

    pub fn test(&mut self, left: Opnd, right: Opnd) {
        let bits = Self::bits_of(left, right) as c_int;
        let (left, right) = (self.val(left), self.val(right));
        self.open();
        self.flags = Some(Flags { test: true, bits, left, right });
    }

    /// Whether `cond` holds for the last cmp or test, as a value for a branch or a select
    fn cond(&mut self, cond: Cond) -> CgValue {
        let Flags { test, bits, left, right } = self.flags.expect("a condition needs a cmp or a test before it");
        let f = self.f;
        if test {
            let pred = match cond {
                Cond::E | Cond::Z => ICMP_EQ,
                Cond::Ne | Cond::Nz => ICMP_NE,
                Cond::L => ICMP_SLT,
                Cond::Ge => ICMP_SGE,
                _ => unreachable!("{cond:?} after a test"),
            };
            unsafe {
                let masked = (self.lib.binop)(f, BINOP_AND, bits, left, right);
                let zero = (self.lib.constant)(f, 0);
                (self.lib.icmp)(f, pred, bits, masked, zero)
            }
        } else {
            let pred = match cond {
                Cond::E | Cond::Z => ICMP_EQ,
                Cond::Ne | Cond::Nz => ICMP_NE,
                Cond::L => ICMP_SLT,
                Cond::Le => ICMP_SLE,
                Cond::G => ICMP_SGT,
                Cond::Ge => ICMP_SGE,
                Cond::B => ICMP_ULT,
                Cond::Be => ICMP_ULE,
            };
            unsafe { (self.lib.icmp)(f, pred, bits, left, right) }
        }
    }

    fn csel(&mut self, cond: Cond, truthy: Opnd, falsy: Opnd) -> Opnd {
        let (truthy, falsy) = (self.val(truthy), self.val(falsy));
        let cond = self.cond(cond);
        let idx = unsafe { (self.lib.select)(self.f, cond, truthy, falsy) };
        Opnd::VReg { idx, num_bits: 64 }
    }

    pub fn csel_e(&mut self, truthy: Opnd, falsy: Opnd) -> Opnd { self.csel(Cond::E, truthy, falsy) }
    pub fn csel_ne(&mut self, truthy: Opnd, falsy: Opnd) -> Opnd { self.csel(Cond::Ne, truthy, falsy) }
    pub fn csel_z(&mut self, truthy: Opnd, falsy: Opnd) -> Opnd { self.csel(Cond::Z, truthy, falsy) }
    pub fn csel_nz(&mut self, truthy: Opnd, falsy: Opnd) -> Opnd { self.csel(Cond::Nz, truthy, falsy) }
    pub fn csel_l(&mut self, truthy: Opnd, falsy: Opnd) -> Opnd { self.csel(Cond::L, truthy, falsy) }
    pub fn csel_le(&mut self, truthy: Opnd, falsy: Opnd) -> Opnd { self.csel(Cond::Le, truthy, falsy) }
    pub fn csel_g(&mut self, truthy: Opnd, falsy: Opnd) -> Opnd { self.csel(Cond::G, truthy, falsy) }
    pub fn csel_ge(&mut self, truthy: Opnd, falsy: Opnd) -> Opnd { self.csel(Cond::Ge, truthy, falsy) }

    // ---- Control flow ----

    /// The block to go to for a target, and the arguments to pass it
    fn resolve_target(&mut self, target: Target) -> (CgBlock, Vec<CgValue>) {
        match target {
            Target::Block(edge) => {
                let args = self.vals(&edge.args);
                (edge.target.0 as CgBlock, args)
            }
            Target::SideExit(exit) => (self.exit_block(*exit), vec![]),
            Target::ExitRet => (self.exit_ret_block(), vec![]),
        }
    }

    pub fn jmp(&mut self, target: Target) {
        let f = self.open();
        let (block, args) = self.resolve_target(target);
        unsafe { (self.lib.br)(f, block, args.as_ptr(), args.len() as c_int) };
        self.terminate();
    }

    /// Go to `target` if `cond`, or else carry on
    fn jump_if(&mut self, cond: CgValue, target: Target) {
        let f = self.open();
        let (block, args) = self.resolve_target(target);
        let flags = self.flags;
        let fall_through = self.new_block_here();
        unsafe { (self.lib.cond_br)(f, cond, block, args.as_ptr(), args.len() as c_int, fall_through.0 as CgBlock, std::ptr::null(), 0) };
        self.blocks[self.current].terminated = true;
        self.set_current_block(fall_through);
        // What the flags were computed from is still there after the branch
        self.flags = flags;
    }

    /// Go to `target` if `cond` holds for the last cmp or test, or else carry on
    pub fn jcc(&mut self, cond: Cond, target: Target) {
        self.open();
        let cond = self.cond(cond);
        self.jump_if(cond, target);
    }

    /// Go to `if_true` if `cond` holds for the last cmp or test, or else to `if_false`
    pub fn branch(&mut self, cond: Cond, if_true: Target, if_false: Target) {
        let f = self.open();
        let cond = self.cond(cond);
        let (true_block, true_args) = self.resolve_target(if_true);
        let (false_block, false_args) = self.resolve_target(if_false);
        unsafe {
            (self.lib.cond_br)(f, cond, true_block, true_args.as_ptr(), true_args.len() as c_int,
                               false_block, false_args.as_ptr(), false_args.len() as c_int);
        }
        self.terminate();
    }

    pub fn je(&mut self, target: Target) { self.jcc(Cond::E, target) }
    pub fn jne(&mut self, target: Target) { self.jcc(Cond::Ne, target) }
    pub fn jz(&mut self, target: Target) { self.jcc(Cond::Z, target) }
    pub fn jnz(&mut self, target: Target) { self.jcc(Cond::Nz, target) }
    pub fn jl(&mut self, target: Target) { self.jcc(Cond::L, target) }
    pub fn jg(&mut self, target: Target) { self.jcc(Cond::G, target) }
    pub fn jge(&mut self, target: Target) { self.jcc(Cond::Ge, target) }
    pub fn jb(&mut self, target: Target) { self.jcc(Cond::B, target) }
    pub fn jbe(&mut self, target: Target) { self.jcc(Cond::Be, target) }

    /// Return from the function
    pub fn cret(&mut self, opnd: Opnd) {
        let value = self.val(opnd);
        let f = self.open();
        if self.jit {
            // The caller gets these back in registers, as no register survives the call:
            // EC, the caller's CFP now that the frame is popped, and this function's SP
            let pinned = [self.reg(Reg::Ec), self.reg(Reg::Cfp), self.reg(Reg::Sp)];
            unsafe { (self.lib.ret_jit)(f, value, pinned.as_ptr()) };
        } else {
            unsafe { (self.lib.ret)(f, value) };
        }
        self.terminate();
    }

    /// Crash
    pub fn abort(&mut self) {
        let f = self.open();
        unsafe { (self.lib.abort)(f) };
        self.terminate();
    }

    /// Stop in a debugger
    pub fn breakpoint(&mut self) {
        let f = self.open();
        unsafe { (self.lib.breakpoint)(f) };
    }

    // ---- Calls ----

    /// Promise that the next C call doesn't look at the VM stack above `stack_size`,
    /// which `runtime_checks` builds verify with a canary.
    pub fn expect_leaf_ccall(&mut self, stack_size: usize) {
        self.leaf_ccall_stack_size = Some(stack_size);
    }

    fn call_value(&mut self, callee: CgValue, opnds: Vec<Opnd>, jit: bool) -> Opnd {
        let args = self.vals(&opnds);
        let f = self.open();
        let canary = self.leaf_ccall_stack_size.take().filter(|_| cfg!(feature = "runtime_checks"));
        if let Some(stack_size) = canary {
            let sp = self.reg(Reg::Sp);
            let canary = self.constant(vm_stack_canary() as i64);
            unsafe { (self.lib.store)(f, sp, (stack_size * SIZEOF_VALUE) as i64, 64, canary) };
        }
        self.num_calls += 1;
        let idx = if jit {
            let mut pinned = [0; 3];
            let idx = unsafe { (self.lib.call_jit)(f, callee, args.as_ptr(), args.len() as c_int, pinned.as_mut_ptr()) };
            self.set_pinned(pinned);
            idx
        } else {
            unsafe { (self.lib.call)(f, callee, args.as_ptr(), args.len() as c_int) }
        };
        if let Some(stack_size) = canary {
            let sp = self.reg(Reg::Sp);
            let zero = self.constant(0);
            unsafe { (self.lib.store)(f, sp, (stack_size * SIZEOF_VALUE) as i64, 64, zero) };
        }
        Opnd::VReg { idx, num_bits: 64 }
    }

    /// Generated code returns EC, the caller's CFP, and the SP that it was called with, in registers.
    /// Take them from there instead of keeping them on the stack over the call.
    fn set_pinned(&mut self, pinned: [CgValue; 3]) {
        for (var, value) in [self.ec_var, self.cfp_var, self.sp_var].into_iter().zip(pinned) {
            unsafe { (self.lib.var_set)(self.f, var, value) };
        }
    }

    /// Call a C function
    pub fn ccall(&mut self, fptr: *const u8, opnds: Vec<Opnd>) -> Opnd {
        let callee = self.constant(fptr as i64);
        self.call_value(callee, opnds, false)
    }

    /// Call the C function whose address is `callee`
    pub fn ccall_opnd(&mut self, callee: Opnd, opnds: Vec<Opnd>) -> Opnd {
        let callee = self.val(callee);
        self.call_value(callee, opnds, false)
    }

    /// Call the generated function whose address is `callee`
    pub fn jit_call_opnd(&mut self, callee: Opnd, opnds: Vec<Opnd>) -> Opnd {
        let callee = self.val(callee);
        self.call_value(callee, opnds, true)
    }

    /// Call a generated function that isn't known yet. The call instruction is left out:
    /// [CompiledCode::calls] says where it goes, at the index that this returns with the result,
    /// and [write_call] writes it.
    pub fn jit_call_patchable(&mut self, opnds: Vec<Opnd>) -> (Opnd, usize) {
        let args = self.vals(&opnds);
        // The caller's frame map goes with the call, for LLVM to say where the values are
        let frame_map = self.pending_frame_map.take().expect("a call to generated code needs a frame map");
        let live: Vec<CgValue> = frame_map.stack.iter().filter_map(|entry| match *entry {
            StackMapEntry::Opnd(Opnd::Value(value)) if value.special_const_p() => None,
            StackMapEntry::Opnd(opnd @ Opnd::Value(_)) => Some(self.val(opnd)),
            StackMapEntry::Opnd(Opnd::VReg { idx, .. }) => Some(idx),
            _ => None,
        }).collect();
        let f = self.open();
        let index = self.num_patchable_calls;
        self.num_patchable_calls += 1;
        self.num_calls += 1;
        self.frame_maps.push(frame_map);
        let mut pinned = [0; 3];
        let idx = unsafe {
            (self.lib.call_jit_patchable)(f, (CALL_ID_BASE + index as u64) as i64, PATCH_POINT_BYTES as c_int,
                args.as_ptr(), args.len() as c_int, live.as_ptr(), live.len() as c_int, pinned.as_mut_ptr())
        };
        self.set_pinned(pinned);
        (Opnd::VReg { idx, num_bits: 64 }, index)
    }

    /// Describe to the VM where the values of the interpreter's frames are while the function
    /// is in the call to generated code that comes next. Unlike [Self::stack_map], this leaves
    /// it to LLVM to put the values on the stack, which it does at the call, and only for
    /// the ones that it does not already have there.
    pub fn stack_map_at_jit_call(&mut self, stack: Vec<StackMapEntry>, jit_frame: *const zjit_jit_frame, frame_depth: usize) {
        self.pending_frame_map = Some(FrameMap { stack, jit_frame, frame_depth });
    }

    pub fn count_call_to(&mut self, fn_name: &str) {
        self.count_call_to_with(|| fn_name.to_string());
    }

    /// Like [`Assembler::count_call_to`], but only builds the name when stats are
    /// enabled. Use for callers where computing the name is non-trivial (e.g.
    /// resolving a `Class#method` string) so no-stats builds don't pay for it.
    pub fn count_call_to_with(&mut self, fn_name: impl FnOnce() -> String) {
        if crate::state::ZJITState::has_instance() && get_option!(stats) {
            let ccall_counter_pointers = crate::state::ZJITState::get_ccall_counter_pointers();
            let counter_ptr = ccall_counter_pointers.entry(fn_name()).or_insert_with(|| Box::new(0));
            let counter_ptr: &mut u64 = counter_ptr.as_mut();
            self.incr_counter(Opnd::const_ptr(counter_ptr), 1.into());
        }
    }

    // ---- Stack maps ----

    /// The address of slot `slot` of the frame area
    fn frame_slot_store(&mut self, slot: i32, value: CgValue) {
        let f = self.open();
        unsafe { (self.lib.store)(f, self.frame_base, -8 * slot as i64, 64, value) };
    }

    /// Describe to the VM where the values of the interpreter's frames are while the function
    /// is in the C call that comes next. `frame_depth` is the inlining depth of the frame that
    /// `jit_frame` is for: stack map indexes count from that frame's `cfp->jit_return`.
    pub fn stack_map(&mut self, stack: Vec<StackMapEntry>, jit_frame: *const zjit_jit_frame, frame_depth: usize) {
        let jit_frame = unsafe { &mut *(jit_frame as *mut JITFrame) };
        let mut writer = jit_frame.stack_map_writer();
        let depth = frame_depth as i32;
        for entry in stack {
            match entry {
                StackMapEntry::Opnd(Opnd::Value(value)) if value.special_const_p() => writer.imm(value),
                StackMapEntry::Opnd(Opnd::UImm(value)) => writer.imm(VALUE(value as usize)),
                StackMapEntry::Opnd(opnd @ Opnd::Value(value)) => {
                    // A heap object that the code only knows as a constant. Keep it in a frame slot.
                    let slot = match self.oop_frame_slots.get(&value) {
                        Some(&slot) => slot,
                        None => {
                            let slot = unsafe { (self.lib.frame_slot_new)(self.f) };
                            self.oop_frame_slots.insert(value, slot);
                            slot
                        }
                    };
                    let object = self.val(opnd);
                    self.frame_slot_store(slot, object);
                    writer.vreg((slot - depth) as usize);
                }
                StackMapEntry::Opnd(Opnd::VReg { idx, .. }) => {
                    let slot = unsafe { (self.lib.home_slot)(self.f, idx) };
                    writer.vreg((slot - depth) as usize);
                }
                StackMapEntry::Opnd(opnd) => unreachable!("unexpected operand in a stack map: {opnd:?}"),
                StackMapEntry::Skip(size) => writer.skip(size),
                StackMapEntry::BasePtr { slot_index, stack_size } => writer.base_ptr(slot_index, stack_size),
                StackMapEntry::SkipVmEnvData => writer.skip_vm_env_data(),
                StackMapEntry::PrevFrame { receiver } => writer.prev_frame(receiver),
            }
        }
        jit_frame.set_stack_map(writer);
    }

    // ---- Side exits ----

    /// The block that returns `Qundef`. It starts with a stack map with nothing in it, which
    /// tells the exit handler where the block is, to continue there.
    fn exit_ret_block(&mut self) -> CgBlock {
        if let Some(block) = self.exit_ret {
            return block;
        }
        let saved = self.current;
        let block = self.new_block_here();
        self.set_current_block(block);
        unsafe {
            // The exit handler continues here, which it finds with the stack map.
            // MLIR only declares the intrinsic as variadic when it has a value to record.
            let live = [(self.lib.constant)(self.f, 0)];
            (self.lib.stackmap)(self.f, 0, live.as_ptr(), 1);
            let result = (self.lib.constant)(self.f, Qundef.as_i64());
            if self.jit {
                // The caller returns Qundef too, without looking at the rest
                (self.lib.ret_jit)(self.f, result, std::ptr::null());
            } else {
                (self.lib.ret)(self.f, result);
            }
        }
        self.blocks[block.0].terminated = true;
        self.restore_block(saved);
        self.exit_ret = Some(block.0 as CgBlock);
        block.0 as CgBlock
    }

    /// Go back to emitting into `block` after a detour, keeping the flags
    fn restore_block(&mut self, block: usize) {
        let flags = self.flags;
        self.set_current_block(BlockId(block));
        self.flags = flags;
    }

    fn new_site(&mut self, target: SideExitTarget, invariants: Vec<Invariant>) -> usize {
        let SideExitTarget { exit, reason } = target;
        let (count_reason, trace) = Self::exit_instrumentation(reason);
        let mut lives: Vec<CgValue> = vec![];
        let mut captures = vec![];
        for entry in exit.stack_map.stack.iter() {
            match *entry {
                StackMapEntry::Opnd(Opnd::Value(value)) if !value.special_const_p() => {
                    captures.push(Capture::Oop(self.oopmap.slot(value)));
                }
                StackMapEntry::Opnd(Opnd::VReg { idx, .. }) => {
                    let position = lives.iter().position(|&live| live == idx).unwrap_or_else(|| {
                        lives.push(idx);
                        lives.len() - 1
                    });
                    captures.push(Capture::Live(position));
                }
                _ => {}
            }
        }
        self.sites.push(PendingSite { exit, reason, count_reason, trace, lives, captures, invariants });
        self.sites.len() - 1
    }

    /// Whether an exit for this reason is counted by its reason, and whether it is traced
    fn exit_instrumentation(reason: SideExitReason) -> (bool, bool) {
        let trace = get_option!(trace_side_exits).map(|trace| match trace {
            TraceExits::All => true,
            TraceExits::Counter(counter) if counter == side_exit_counter(reason) => true,
            _ => false,
        }).unwrap_or(false);
        (get_option!(stats) || cfg!(test), trace)
    }

    /// Emit the call that the exit handler recognizes for a site, or leave room for it
    fn emit_site(&mut self, site: usize, call: bool) {
        let f = self.f;
        let mut live = vec![self.reg(Reg::Ec), self.reg(Reg::Cfp), self.reg(Reg::Sp), self.frame_base];
        live.extend(self.sites[site].lives.iter());
        let (target, num_bytes) = if call { (exit::exit_thunk_addr() as i64, EXIT_CALL_BYTES) } else { (0, PATCH_POINT_BYTES) };
        unsafe { (self.lib.patchpoint)(f, site as i64 + 1, num_bytes as c_int, target, live.as_ptr(), live.len() as c_int) };
    }

    /// The block that leaves the function through a side exit
    fn exit_block(&mut self, target: SideExitTarget) -> CgBlock {
        let (count_reason, trace) = Self::exit_instrumentation(target.reason);
        let reason_key = (count_reason || trace).then(|| format!("{:?}", target.reason));
        let key = (target.exit.clone(), reason_key);
        if let Some(&block) = self.exit_blocks.get(&key) {
            return block;
        }
        let exit_ret = self.exit_ret_block();
        let site = self.new_site(target, vec![]);
        let saved = self.current;
        let block = self.new_block_here();
        self.set_current_block(block);
        self.emit_site(site, true);
        unsafe { (self.lib.br)(self.f, exit_ret, std::ptr::null(), 0) };
        self.blocks[block.0].terminated = true;
        self.restore_block(saved);
        self.exit_blocks.insert(key, block.0 as CgBlock);
        block.0 as CgBlock
    }

    /// Leave room for a call that takes the side exit `target`, to be written when `invariant`
    /// stops holding. [CompiledCode::patch_points] has its address.
    pub fn patch_point(&mut self, target: Target, invariant: Invariant) {
        let Target::SideExit(target) = target else {
            unreachable!("a patch point needs a side exit");
        };
        self.open();
        // Patch points for several assumptions often follow each other. When the function can't
        // have called anything since the last one, which is the only way for an assumption to stop
        // holding, and that one leaves for the same place in the interpreter, taking that exit is
        // as good as taking one from here. It's counted by the reason of the first one.
        if let Some((block, num_calls, site)) = self.last_patch_point {
            if block == self.current && num_calls == self.num_calls && self.sites[site].exit == target.exit {
                self.sites[site].invariants.push(invariant);
                return;
            }
        }
        // The handler continues in this block
        self.exit_ret_block();
        let site = self.new_site(*target, vec![invariant]);
        self.emit_site(site, false);
        self.last_patch_point = Some((self.current, self.num_calls, site));
    }

    // ---- Compiling ----

    /// Have LLVM compile the function, and put the code in `cb`.
    pub fn compile(mut self, cb: &mut CodeBlock) -> Result<CompiledCode, CompileError> {
        let lib = self.lib;
        let f = self.f;

        // Every block has to end somehow
        for block in 0..self.blocks.len() {
            if !self.blocks[block].terminated {
                unsafe {
                    (lib.set_block)(f, block as CgBlock);
                    (lib.abort)(f);
                }
                self.blocks[block].terminated = true;
            }
        }

        // The exit handler copies what the interpreter's frames need into slots
        // past the ones that the function itself uses.
        let scratch_base = unsafe { (lib.frame_slots)(f) };
        let scratch_slots = self.sites.iter().map(|site| site.captures.len()).max().unwrap_or(0);

        let dump_mlir = get_option!(dump_lir);
        let dump_disasm = get_option_ref!(dump_disasm);
        if dump_mlir {
            let text = unsafe { CStr::from_ptr((lib.dump)(f, DUMP_MLIR)) };
            println!("{}", text.to_string_lossy());
        }
        if dump_disasm.is_some() {
            unsafe { (lib.keep_dumps)(f) };
        }

        if cb.has_dropped_bytes() {
            return Err(CompileError::OutOfMemory);
        }
        let start_ptr = cb.get_write_ptr();
        let start_addr = start_ptr.raw_ptr(cb) as usize;
        let mut code = CgCode { entry: std::ptr::null(), bytes: std::ptr::null(), arena_used: 0, stackmaps: std::ptr::null(), stackmaps_size: 0 };
        let status = unsafe {
            (lib.compile)(f, scratch_slots as c_int, opt_level(), start_addr as *mut u8, cb.remaining_bytes(), &mut code)
        };
        match status {
            0 => {}
            1 => {
                cb.mark_full();
                return Err(CompileError::OutOfMemory);
            }
            _ => {
                let error = unsafe { CStr::from_ptr((lib.error)(f)) }.to_string_lossy().into_owned();
                if cfg!(debug_assertions) || get_option!(debug) {
                    let text = unsafe { CStr::from_ptr((lib.dump)(f, DUMP_MLIR)) };
                    eprintln!("{}", text.to_string_lossy());
                }
                eprintln!("ZJIT: LLVM could not compile a function: {error}");
                return Err(CompileError::CodegenFailure);
            }
        }

        if let Some(dump_disasm) = dump_disasm {
            let text = unsafe { CStr::from_ptr((lib.dump)(f, DUMP_ASM)) }.to_string_lossy();
            match dump_disasm {
                DumpDisasm::Stdout => println!("{text}"),
                DumpDisasm::File(fd) => {
                    use std::os::unix::io::{FromRawFd, IntoRawFd};
                    use std::io::Write;
                    let mut file = unsafe { std::fs::File::from_raw_fd(*fd) };
                    let _ = writeln!(file, "{text}");
                    let _ = file.into_raw_fd(); // keep the fd open
                }
            }
        }

        // A function with no exits has no stack maps
        let stack_maps: &[u8] = if code.stackmaps_size == 0 { &[] } else {
            unsafe { std::slice::from_raw_parts(code.stackmaps, code.stackmaps_size) }
        };
        let records = if stack_maps.is_empty() { Ok(vec![]) } else { exit::parse_stack_maps(stack_maps) };
        let records = match records {
            Ok(records) => records,
            Err(error) => {
                eprintln!("ZJIT: unusable stack maps from LLVM: {error}");
                return Err(CompileError::CodegenFailure);
            }
        };

        // Put the code in place
        let bytes = unsafe { std::slice::from_raw_parts(code.bytes, code.arena_used) };
        cb.write_bytes(bytes);
        // Patch points call the exit thunk through a trampoline, which goes after the function
        if self.sites.iter().any(|site| !site.invariants.is_empty()) {
            while cb.get_write_ptr().raw_ptr(cb) as usize % 8 != 0 {
                cb.write_bytes(&[0]);
            }
            let trampoline = cb.get_write_ptr().raw_ptr(cb) as usize;
            cb.write_bytes(&exit::trampoline_bytes());
            if !cb.has_dropped_bytes() {
                exit::register_trampoline(trampoline);
            }
        }
        let end_addr = cb.get_write_ptr().raw_ptr(cb) as usize;
        if cb.has_dropped_bytes() {
            return Err(CompileError::OutOfMemory);
        }
        unsafe { rb_jit_icache_invalidate(start_addr as *mut _, end_addr as *mut _) };
        incr_counter_by(Counter::compiled_side_exit_count, self.exit_blocks.len() as u64);

        let entry_addr = code.entry as usize;
        let entry = start_ptr.add_bytes(entry_addr - start_addr);

        // Tell the exit handler about the exits
        let resume = records.iter().find(|record| record.id == 0)
            .map(|record| entry_addr + record.offset as usize);
        let mut patch_points = vec![];
        let mut jit_frames: Vec<Option<*const JITFrame>> = vec![None; self.sites.len()];
        let mut calls = vec![vec![]; self.num_patchable_calls];
        let frame_slots = (scratch_base as usize + scratch_slots).next_multiple_of(2);
        let mut call_locations: Vec<Option<&[exit::Location]>> = vec![None; self.num_patchable_calls];
        for record in records.iter().filter(|record| record.id >= CALL_ID_BASE) {
            let index = (record.id - CALL_ID_BASE) as usize;
            // The record is for the return address
            let call_addr = entry_addr + record.offset as usize - CALL_BYTES;
            calls[index].push(start_ptr.add_bytes(call_addr - start_addr));
            // LLVM can make copies of a call, but the frame only has one map
            let locations = &record.locations[..];
            if call_locations[index].is_some_and(|other| other != locations) {
                eprintln!("ZJIT: LLVM gave copies of a call different stack maps");
                return Err(CompileError::CodegenFailure);
            }
            call_locations[index] = Some(locations);
        }
        for (frame_map, locations) in self.frame_maps.iter().zip(call_locations) {
            // LLVM can find that a call is never reached
            let Some(locations) = locations else { continue };
            if let Err(error) = frame_map.write(locations, frame_slots) {
                eprintln!("ZJIT: unusable frame map from LLVM: {error}");
                if dump_disasm.is_some() {
                    for what in [DUMP_LLVM, DUMP_ASM] {
                        eprintln!("{}", unsafe { CStr::from_ptr((lib.dump)(f, what)) }.to_string_lossy());
                    }
                }
                return Err(CompileError::CodegenFailure);
            }
        }
        for record in records.iter().filter(|record| record.id != 0 && record.id < CALL_ID_BASE) {
            let index = record.id as usize - 1;
            let site = &self.sites[index];
            let call_addr = entry_addr + record.offset as usize;
            let frame_depth = site.exit.stack_map.frame_depth;

            // Lay out the captures in the scratch slots and say so in the stack map
            let mut writer = site.exit.stack_map.jit_frame.stack_map_writer();
            let mut captures = vec![];
            let mut next_capture = site.captures.iter();
            for entry in site.exit.stack_map.stack.iter() {
                match *entry {
                    StackMapEntry::Opnd(Opnd::Value(value)) if value.special_const_p() => writer.imm(value),
                    StackMapEntry::Opnd(Opnd::UImm(value)) => writer.imm(VALUE(value as usize)),
                    StackMapEntry::Opnd(Opnd::Value(_) | Opnd::VReg { .. }) => {
                        let slot = scratch_base + 1 + captures.len() as i32;
                        captures.push(*next_capture.next().unwrap());
                        writer.vreg(slot as usize - frame_depth);
                    }
                    StackMapEntry::Opnd(opnd) => unreachable!("unexpected operand in a side exit stack map: {opnd:?}"),
                    StackMapEntry::Skip(size) => writer.skip(size),
                    StackMapEntry::BasePtr { .. } => unreachable!("no BasePtr in side exit stack maps"),
                    StackMapEntry::SkipVmEnvData => writer.skip_vm_env_data(),
                    StackMapEntry::PrevFrame { receiver } => writer.prev_frame(receiver),
                }
            }
            // LLVM may have made copies of the call; they share the JITFrame
            let jit_frame = *jit_frames[index].get_or_insert_with(|| site.exit.stack_map.jit_frame.alloc(writer));

            if record.locations.len() != exit::EXIT_FIXED_LIVES + site.lives.len() {
                eprintln!("ZJIT: LLVM recorded {} locations for an exit with {} values", record.locations.len(), exit::EXIT_FIXED_LIVES + site.lives.len());
                return Err(CompileError::CodegenFailure);
            }
            let recompile = site.exit.recompile.as_ref().map(|recompile| match recompile.compiled_iseq {
                Opnd::Value(iseq) => self.oopmap.slot(iseq),
                opnd => unreachable!("the ISEQ to recompile should be a constant: {opnd:?}"),
            });
            let (sources, wide) = exit::Source::pack(&captures, &record.locations);
            let call_bytes = if site.invariants.is_empty() { EXIT_CALL_BYTES } else { PATCH_POINT_BYTES };
            exit::register_exit_site(call_addr + call_bytes, ExitSite {
                reason: site.reason,
                count_reason: site.count_reason,
                vm_stack_size: site.exit.vm_stack_size,
                frame_depth,
                capture_base: scratch_base + 1,
                sources,
                wide,
                jit_frame,
                trace_reason: site.trace.then(|| {
                    CString::new(site.reason.to_string()).unwrap_or_else(|_| CString::new("unknown").unwrap())
                }),
                recompile,
                fixed: record.locations[..exit::EXIT_FIXED_LIVES].try_into().unwrap(),
                resume: resume.expect("a function with exits has a place to continue at"),
            });
            for &invariant in site.invariants.iter() {
                patch_points.push((invariant, start_ptr.add_bytes(call_addr - start_addr)));
            }
        }

        Ok(CompiledCode { entry, patch_points, oops: self.oopmap.take(), calls })
    }
}

/// Write the call to the exit thunk into the room that a patch point left for it
pub fn write_patch_point_call(cb: &mut CodeBlock, patch_point: CodePtr) {
    let address = patch_point.raw_ptr(cb) as usize;
    let bytes = exit::patch_point_call_bytes(address, exit::trampoline_for(address));
    cb.with_write_ptr(patch_point, |cb| cb.write_bytes(&bytes));
    unsafe { rb_jit_icache_invalidate(address as *mut _, (address + bytes.len()) as *mut _) };
}

/// Write a call to `target` into the room that [Assembler::jit_call_patchable] left at `call`
pub fn write_call(cb: &mut CodeBlock, call: CodePtr, target: CodePtr) {
    let address = call.raw_ptr(cb) as usize;
    let bytes = exit::patch_point_call_bytes(address, target.raw_ptr(cb) as usize);
    cb.with_write_ptr(call, |cb| cb.write_bytes(&bytes));
    unsafe { rb_jit_icache_invalidate(address as *mut _, (address + bytes.len()) as *mut _) };
}

/// The size of the call instruction that [write_call] writes
pub const CALL_BYTES: usize = PATCH_POINT_BYTES;

/// Notes in generated code. There is nowhere to put them at the moment.
macro_rules! asm_comment {
    ($asm:expr, $($fmt:tt)*) => {
        if false {
            let _ = &$asm;
            let _ = format!($($fmt)*);
        }
    };
}
pub(crate) use asm_comment;

/// Convenience macro over [`Assembler::ccall`] that also adds a comment with the function name.
macro_rules! asm_ccall {
    [$asm: ident, $fn_name:ident, $($args:expr),* ] => {{
        $crate::backend::asm_comment!($asm, concat!("call ", stringify!($fn_name)));
        $asm.count_call_to(stringify!($fn_name));
        $asm.ccall($fn_name as *const u8, vec![$($args),*])
    }};
}
pub(crate) use asm_ccall;

/// What an interpreter frame is made of during a call to generated code
struct FrameMap {
    stack: Vec<StackMapEntry>,
    jit_frame: *const zjit_jit_frame,
    /// The inlining depth of the frame that `jit_frame` is for
    frame_depth: usize,
}

impl FrameMap {
    /// Give the frame its stack map, now that LLVM has said in `locations` where the values
    /// are: after three constants, the frame area of `frame_slots` slots, and then the values.
    fn write(&self, locations: &[exit::Location], frame_slots: usize) -> Result<(), String> {
        use exit::Location;
        let &[_, _, _, Location::Direct(base_reg, area_offset), ref locations @ ..] = locations else {
            return Err(format!("no frame area in {locations:?}"));
        };
        // Stack map slot `n` is `n` slots below the end of the frame area
        let base_offset = area_offset as i64 + 8 * frame_slots as i64;
        let mut locations = locations.iter();
        let jit_frame = unsafe { &mut *(self.jit_frame as *mut JITFrame) };
        let mut writer = jit_frame.stack_map_writer();
        for entry in &self.stack {
            match *entry {
                StackMapEntry::Opnd(Opnd::Value(value)) if value.special_const_p() => writer.imm(value),
                StackMapEntry::Opnd(Opnd::UImm(value)) => writer.imm(VALUE(value as usize)),
                StackMapEntry::Opnd(Opnd::Value(_) | Opnd::VReg { .. }) => {
                    match locations.next() {
                        Some(&Location::Indirect(reg, offset)) if reg == base_reg && (base_offset - offset as i64) % 8 == 0 => {
                            let slot = (base_offset - offset as i64) / 8 - self.frame_depth as i64;
                            writer.vreg(slot as usize);
                        }
                        Some(&Location::Constant(value)) if VALUE(value as usize).special_const_p() => writer.imm(VALUE(value as usize)),
                        location => return Err(format!("a value is at {location:?}, with the frame at {base_reg}+{area_offset}")),
                    }
                }
                StackMapEntry::Opnd(opnd) => unreachable!("unexpected operand in a stack map: {opnd:?}"),
                StackMapEntry::Skip(size) => writer.skip(size),
                StackMapEntry::BasePtr { slot_index, stack_size } => writer.base_ptr(slot_index, stack_size),
                StackMapEntry::SkipVmEnvData => writer.skip_vm_env_data(),
                StackMapEntry::PrevFrame { receiver } => writer.prev_frame(receiver),
            }
        }
        jit_frame.set_stack_map(writer);
        Ok(())
    }
}
