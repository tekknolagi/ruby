//! This module is for native code generation.

#![allow(clippy::let_and_return)]

mod gc_fastpath;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::RwLock;
use std::rc::Rc;
use std::ffi::{c_int, c_long, c_void};
use std::slice;

use crate::invariants::{
    track_bop_assumption, track_cme_assumption, track_no_ep_escape_assumption, track_no_trace_point_assumption,
    track_single_ractor_assumption, track_stable_constant_names_assumption, track_no_singleton_class_assumption,
    track_root_box_assumption, track_no_newobj_hook_assumption
};
use crate::gc::append_oops;
use crate::jit_frame::PendingJITFrame;
use crate::payload::{IseqCodePtrs, IseqStatus, IseqVersion, IseqVersionRef, JITFrame, get_iseq_payload_ptr, get_or_create_iseq_payload};
use crate::profile::reset_profiles_remaining;
use crate::perf;
use crate::state::{can_start_compile, ZJITState};
use crate::stats::{CompileError, exit_counter_for_compile_error, exit_counter_for_unhandled_hir_insn, incr_counter, incr_counter_by, send_fallback_counter, send_fallback_counter_for_method_type, send_fallback_counter_for_super_method_type, send_fallback_counter_ptr_for_opcode, send_fallback_counter_for_optimized_method_type};
use crate::stats::{counter_ptr, with_compile_time_stat, trace_compile_phase, trace_compile_phase_with, Counter, Counter::{compile_time_ns, exit_compile_error}};
use crate::{cruby::*, options::debug, virtualmem::CodePtr};
use crate::backend::{self, Assembler, BranchEdge, CodeBlock, Cond, CFP, EC, NATIVE_BASE_PTR, Opnd, SP, SideExit, SideExitRecompile, SideExitStackMap, SideExitTarget, StackMapEntry, Target, asm_ccall, asm_comment};
use crate::hir::{self, iseq_to_hir, Invariant, RangeType, SideExitReason::{self, *}, SpecialBackrefSymbol, SpecialObjectType};
use crate::hir::{BlockHandler, CCallVariadicData, CCallWithFrameData, CondBranchHasTypeData, Const, FieldName, FrameState, Function, Insn, InsnId, Recompile, SendDirectData, SendFallbackReason, qualified_method_name};
use crate::hir_type::{types, Type};
use crate::options::{get_option, InlineDepth, DEFAULT_MAX_VERSIONS};
use crate::cast::IntoUsize;

/// Maximum number of compiled versions per ISEQ.
/// Configurable via --zjit-max-versions.
pub fn max_iseq_versions() -> usize {
    unsafe { crate::options::OPTIONS.as_ref() }
        .map_or(DEFAULT_MAX_VERSIONS, |opts| opts.max_versions)
}

/// Sentinel program counter stored in C frames when runtime checks are enabled.
const PC_POISON: Option<*const VALUE> = if cfg!(feature = "runtime_checks") {
    Some(usize::MAX as *const VALUE)
} else {
    None
};

/// Ephemeral code generation state
struct JITState {
    /// ISEQ version that is being compiled, which will be used by PatchPoint
    version: IseqVersionRef,

    /// Low-level IR Operands indexed by High-level IR's Instruction ID
    opnds: Vec<Option<Opnd>>,


    /// ISEQ calls that need to be compiled later
    iseq_calls: Vec<IseqCallRef>,

    /// The number of native stack slots reserved for JITFrame, one per
    /// simultaneously live frame (`inlining_depth() + 1`), plus one shared slot
    /// for the saved SP register at the bottom. gen_write_jit_frame() and the
    /// inlined frame push write a JITFrame into the slot selected by the current
    /// frame's depth; gen_prepare_non_leaf_call() writes the SP slot.
    jit_frame_size: usize,
}

impl JITState {
    /// Create a new JITState instance
    fn new(version: IseqVersionRef, num_insns: usize, jit_frame_size: usize) -> Self {
        JITState {
            version,
            opnds: vec![None; num_insns],
            iseq_calls: Vec::default(),
            jit_frame_size,
        }
    }

    /// Retrieve the output of a given instruction that has been compiled
    fn get_opnd(&self, insn_id: InsnId) -> Opnd {
        self.opnds[insn_id].unwrap_or_else(|| panic!("Failed to get_opnd({insn_id})"))
    }

    /// Get the ISEQ for the version currently being compiled.
    fn iseq(&self) -> IseqPtr {
        unsafe { self.version.as_ref().iseq }
    }

    /// Byte offset from [NATIVE_BASE_PTR] to the slot holding the SP VM stack base pointer.
    fn base_ptr_slot_native_base_ptr_offset(&self) -> i32 {
        -(i32::try_from(SIZEOF_VALUE * self.jit_frame_size).expect("base_ptr_slot_index overflow"))
    }

    /// The VALUE index a frame at `depth` uses to read the saved SP register as
    /// `((VALUE **)cfp->jit_return)[-index]`. Distance between this inline frame's
    /// `jit_return` and first slot past all `jit_frame` slots.
    /// Encoded into [`StackMapEntry::BasePtr`]. 
    fn base_ptr_slot_index(&self, depth: InlineDepth) -> u32 {
        (self.jit_frame_size - depth).try_into().expect("base_ptr slot index overflow")
    }
}

/// Record on the ISEQ payload whether `self` is guaranteed to be a heap object,
/// derived from the owning class of the method entry on `cfp`. Called from compile
/// triggers before the HIR is built so the `self`-producing instructions can be
/// typed precisely. Must be called while holding the VM lock (it writes the payload).
fn update_self_is_heap_object(iseq: IseqPtr, cfp: CfpPtr) {
    let cme = unsafe { rb_vm_frame_method_entry(cfp) };
    let self_is_heap_object = !cme.is_null()
        && iseq_self_is_heap_object(iseq, unsafe { (*cme).owner });
    get_or_create_iseq_payload(iseq).self_is_heap_object = self_is_heap_object;
}

/// Record the lexical scope (cref) of `iseq` if it's not known yet. Folded constant paths use it
/// in [`crate::invariants::rb_zjit_constant_state_changed`]. `cref` is null if ZJIT doesn't record
/// the scope: one that isn't shareable, one pushed by eval, a dynamic one, or one with a singleton
/// class.
/// Must be called while holding the VM lock.
pub fn update_cref(iseq: IseqPtr, cref: *const rb_cref_t) {
    // A top-level ISEQ gets a new cref every time it's evaluated, e.g. with a wrapper module under
    // load(path, true), so don't record one for it or for the blocks in it.
    if unsafe { rb_get_iseq_body_type(rb_get_iseq_body_local_iseq(iseq)) } == ISEQ_TYPE_TOP {
        return;
    }
    let Some(cref) = std::ptr::NonNull::new(cref.cast_mut()) else { return };
    ZJITState::get_invariants().record_iseq_cref(iseq, cref);
}

/// CRuby API to compile a given ISEQ.
/// If jit_exception is true, compile JIT code for handling exceptions.
/// See jit_compile_exception() for details.
#[unsafe(no_mangle)]
pub extern "C" fn rb_zjit_iseq_gen_entry_point(iseq: IseqPtr, ec: EcPtr, jit_exception: bool) -> *const u8 {
    // Don't compile when there is insufficient native stack space
    if unsafe { rb_ec_stack_check(ec as _) } != 0 {
        incr_counter!(skipped_native_stack_full);
        return std::ptr::null();
    }

    // Take a lock to avoid writing to ISEQ in parallel with Ractors.
    // with_vm_lock() does nothing if the program doesn't use Ractors.
    with_vm_lock(src_loc!(), || {
        if !can_start_compile() {
            return std::ptr::null();
        }

        // The current frame is this ISEQ's method frame, so its method entry tells
        // us the owning class and thus whether `self` is always a heap object.
        update_self_is_heap_object(iseq, unsafe { get_ec_cfp(ec) });
        update_cref(iseq, unsafe { rb_zjit_frame_cref(get_ec_cfp(ec)) });

        let cb = ZJITState::get_code_block();
        let mut code_ptr = with_compile_time_stat(compile_time_ns, || gen_iseq_entry_point(cb, iseq, jit_exception));

        if let Err(err) = &code_ptr {
            // Assert that the ISEQ compiles if RubyVM::ZJIT.assert_compiles is enabled.
            // We assert only `jit_exception: false` cases until we support exception handlers.
            if ZJITState::assert_compiles_enabled() && !jit_exception {
                let iseq_location = iseq_get_location(iseq, 0);
                panic!("Failed to compile: {iseq_location}: {err:?}");
            }

            // For --zjit-stats, generate an entry that just increments exit_compilation_failure and exits
            if get_option!(stats) {
                code_ptr = gen_compile_error_counter(cb, err);
            }
        }

        // Always mark the code region executable if asm.compile() has been used.
        // We need to do this even if code_ptr is None because gen_iseq() may have already used asm.compile().
        cb.mark_all_executable();

        code_ptr.map_or(std::ptr::null(), |ptr| ptr.raw_ptr(cb))
    })
}

/// Compile an entry point for a given ISEQ
fn gen_iseq_entry_point(cb: &mut CodeBlock, iseq: IseqPtr, jit_exception: bool) -> Result<CodePtr, CompileError> {
    // We don't support exception handlers yet
    if jit_exception {
        return gen_exception_handler_counter(cb);
    }

    trace_compile_phase_with(|| iseq_get_location(iseq, 0), || {
        // Compile ISEQ into High-level IR
        let function = crate::stats::with_time_stat(Counter::compile_hir_time_ns, || compile_iseq(iseq).inspect_err(|_| {
            incr_counter!(failed_iseq_count);
        }))?;

        // Compile the High-level IR
        let IseqCodePtrs { start_ptr, .. } = gen_iseq(cb, iseq, Some(&function)).inspect_err(|err| {
            debug!("{err:?}: gen_iseq failed: {}", iseq_get_location(iseq, 0));
        })?;

        Ok(start_ptr)
    })
}

/// Invalidate an ISEQ version and allow it to be recompiled on the next call.
/// Both PatchPoint invalidation and exit-profiling recompilation go through this
/// function, serving as the central point for all invalidation/recompile decisions.
///
/// TODO: evolve this into a general `handle_event(iseq, event)` state machine that
/// handles all compile lifecycle events (interpreter profiles, JIT profiles, invalidation,
/// GC) so that all compile/recompile tuning decisions live in one place.
/// Returns whether `version` was invalidated by this call.
pub fn invalidate_iseq_version(cb: &mut CodeBlock, iseq: IseqPtr, version: &mut IseqVersionRef) -> bool {
    let payload = get_or_create_iseq_payload(iseq);
    // Once the code region is full, a new version can't be compiled, so keep this one as at the
    // version limit: its patch points exit, but its other paths and callers keep running JIT code.
    if !unsafe { version.as_ref() }.is_invalidated()
        && payload.versions.len() < max_iseq_versions()
        && !cb.has_dropped_bytes()
    {
        unsafe { version.as_mut() }.status = IseqStatus::Invalidated;
        unsafe { rb_iseq_reset_jit_func(iseq) };

        // Have JIT-to-JIT calls into the invalidated ISEQ ask for the code again
        for incoming in unsafe { version.as_ref() }.incoming.iter() {
            incoming.unlink(cb);
        }
        true
    } else {
        false
    }
}

/// Compile an ISEQ into machine code if not compiled yet
fn gen_iseq(cb: &mut CodeBlock, iseq: IseqPtr, function: Option<&Function>) -> Result<IseqCodePtrs, CompileError> {
    // Return an existing pointer if it's already compiled
    let payload = get_or_create_iseq_payload(iseq);
    let last_status = payload.versions.last().map(|version| &unsafe { version.as_ref() }.status);
    match last_status {
        Some(IseqStatus::Compiled(code_ptrs)) => return Ok(code_ptrs.clone()),
        Some(IseqStatus::CantCompile(err)) => return Err(err.clone()),
        _ => {},
    }
    // If the ISEQ already has max versions, do not compile a new version.
    if payload.versions.len() >= max_iseq_versions() {
        return Err(CompileError::IseqVersionLimitReached);
    }

    // Compile the ISEQ. When function is None, this is a lazy compile
    // from a stub hit -- wrap in a trace event covering the full compile.
    let mut version = IseqVersion::new(iseq);
    let start_pos = cb.get_write_pos();
    let code_ptrs = if function.is_none() {
        trace_compile_phase_with(|| iseq_get_location(iseq, 0), || gen_iseq_body(cb, iseq, version, function))
    } else {
        gen_iseq_body(cb, iseq, version, function)
    };
    match &code_ptrs {
        Ok(code_ptrs) => {
            unsafe { version.as_mut() }.status = IseqStatus::Compiled(code_ptrs.clone());
            incr_counter!(compiled_iseq_count);
            // Give the new version a fresh budget of recompile exits. See exit_recompile().
            payload.num_exits_until_invalidate = get_option!(num_exits_until_invalidate);
            trace_compile_size_with(cb, || iseq_get_location(iseq, 0), start_pos);
        }
        Err(err) => {
            unsafe { version.as_mut() }.status = IseqStatus::CantCompile(err.clone());
            incr_counter!(failed_iseq_count);
        }
    }
    payload.versions.push(version);
    code_ptrs
}

/// Report how many bytes of machine code were generated since `start_pos`.
/// Writes the size to the Perfetto trace as a one-off event (labeled with
/// `name`) and as a point on the running "code size" graph. We call this for
/// method compiles and the startup trampolines, so the code-size graph is
/// attributable from the moment ZJIT starts up.
/// Dynamic names go through [`trace_compile_size_with`] so they're only built when tracing.
pub fn trace_compile_size(cb: &CodeBlock, name: &'static str, start_pos: usize) {
    trace_compile_size_with(cb, || name, start_pos);
}

/// Like [`trace_compile_size`], but only builds the name when tracing is enabled.
pub fn trace_compile_size_with<S: AsRef<str>>(cb: &CodeBlock, name: impl FnOnce() -> S, start_pos: usize) {
    if get_option!(trace_compiles, false) {
        if let Some(tracer) = ZJITState::get_tracer() {
            let end_pos = cb.get_write_pos();
            let size = end_pos.saturating_sub(start_pos) as u64;
            tracer.write_compile_size(name().as_ref(), size, end_pos as u64);
            tracer.write_code_size_counter(size, end_pos as u64);
        }
    }
}

/// Compile an ISEQ into machine code
fn gen_iseq_body(cb: &mut CodeBlock, iseq: IseqPtr, mut version: IseqVersionRef, function: Option<&Function>) -> Result<IseqCodePtrs, CompileError> {
    // If we ran out of code region, we shouldn't attempt to generate new code.
    if cb.has_dropped_bytes() {
        return Err(CompileError::OutOfMemory);
    }

    // Convert ISEQ into optimized High-level IR if not given
    let function = match function {
        Some(function) => function,
        None => &crate::stats::with_time_stat(Counter::compile_hir_time_ns, || compile_iseq(iseq))?,
    };

    // Compile the High-level IR
    let (iseq_code_ptrs, oops, patch_points, iseq_calls) =
        trace_compile_phase("codegen", || {
            crate::stats::with_time_stat(Counter::compile_lir_time_ns, || gen_function(cb, iseq, version, function))
        })?;

    // Prepare for GC
    unsafe { version.as_mut() }.outgoing.extend(iseq_calls);
    append_oops(iseq, version, oops);
    // Now that the code is in place, have the invariants know where to patch it
    for (invariant, patch_point) in patch_points {
        track_patch_point(invariant, patch_point, version);
    }
    Ok(iseq_code_ptrs)
}

/// What [gen_function] makes: the code, the heap objects it refers to, the patch points to
/// register, and the JIT-to-JIT calls in it.
type GenFunctionResult = (IseqCodePtrs, Vec<*mut VALUE>, Vec<(Invariant, CodePtr)>, Vec<IseqCallRef>);

/// Compile a function
fn gen_function(cb: &mut CodeBlock, iseq: IseqPtr, version: IseqVersionRef, function: &Function) -> Result<GenFunctionResult, CompileError> {
    let (jit, asm, num_jit_entries, interp_entry_args) = trace_compile_phase("codegen", || -> Result<_, CompileError> {
        // Reserve one JITFrame slot per simultaneously live frame. The top-level
        // frame is depth 0, and each level of inlining adds another frame that
        // can be on the CFP chain at the same time, so we need
        // `inlining_depth() + 1` slots. gen_write_jit_frame() and the inlined
        // frame push select among these slots by the frame's depth, keeping each
        // frame's `cfp->jit_return` pointed at its own slot rather than a shared
        // one.
        //
        // One more slot below those holds the saved SP register that stack maps
        // are anchored on (see base_ptr_slot_offset()).
        let jit_frame_size = function.inlining_depth() + 2;
        let mut jit = JITState::new(version, function.num_insns(), jit_frame_size);

        let reverse_post_order = function.reverse_post_order();

        // The function takes as many arguments as its JIT entries read
        let mut num_args = 0;
        for &block_id in reverse_post_order.iter() {
            if block_id == function.entries_block { continue; }
            for &insn_id in function.block(block_id).insns() {
                let insn_id = function.find_id(insn_id);
                if let &Insn::LoadArg { idx, .. } = crate::hir::ResolvedInsnId(insn_id).insn(function) {
                    num_args = num_args.max(idx as usize + 1);
                }
            }
        }
        // A function that compiled code enters in more than one place takes the entry to run
        // before its arguments. Otherwise the function is its JIT entry when it has one, and
        // the interpreter gets to it through code of its own: see gen_interp_entry().
        let takes_selector = iseq_takes_entry_selector(iseq);
        let arg_base = usize::from(takes_selector);
        let interp_entry_args = match function.jit_entry_blocks() {
            [jit_entry_block] if !takes_selector => {
                let Some(args) = interp_entry_args(function, *jit_entry_block) else {
                    debug!("ZJIT: gen_function: the interpreter entry can't go through the JIT entry: {}", iseq_get_location(iseq, 0));
                    return Err(CompileError::CodegenFailure);
                };
                Some(args)
            }
            _ => None,
        };
        let skipped_block = interp_entry_args.as_ref().map(|_| function.interp_entry_block());
        let mut asm = Assembler::new(arg_base + num_args, jit_frame_size);
        // The block that the function starts at, which picks the entry to run
        let dispatch_block = asm.current_block_id();

        // Mapping from HIR block IDs to backend block IDs.
        // This is is a one-to-one mapping used for finding jump targets
        // (we always jump to the head of an HIR block)
        let mut hir_to_lir: Vec<Option<backend::BlockId>> = vec![None; function.num_blocks()];

        // Create all basic blocks corresponding to HIR basic blocks
        for (rpo_idx, &block_id) in reverse_post_order.iter().enumerate() {
            // Skip the entries superblock -- it's an internal CFG artifact
            if block_id == function.entries_block || Some(block_id) == skipped_block { continue; }
            let lir_block_id = asm.new_block(block_id, function.is_entry_block(block_id), rpo_idx);
            hir_to_lir[block_id] = Some(lir_block_id);
        }

        // The interpreter entry, and the JIT entries by jit_entry_idx
        let mut interp_entry: Option<backend::BlockId> = None;
        let mut jit_entries: Vec<(usize, backend::BlockId)> = vec![];

        let edge = |jit: &JITState, target: &hir::BranchEdge| BranchEdge {
            target: hir_to_lir[target.target].unwrap(),
            args: target.args.iter().map(|insn_id| jit.get_opnd(*insn_id)).collect(),
        };

        // Compile each basic block
        for &block_id in reverse_post_order.iter() {
            // Skip the entries superblock -- it's an internal CFG artifact
            if block_id == function.entries_block || Some(block_id) == skipped_block { continue; }
            // Set the current block to the backend block that corresponds to this
            // HIR block.
            let lir_block_id = hir_to_lir[block_id].unwrap();
            asm.set_current_block(lir_block_id);

            let block = function.block(block_id);
            asm_comment!(
                asm, "{block_id}({}): {}",
                block.params().map(|param| format!("{param}")).collect::<Vec<_>>().join(", "),
                iseq_get_location(iseq, block.insn_idx),
            );

            // Compile all parameters
            for &insn_id in block.params() {
                let insn_id = function.find_id(insn_id);
                // Param does not have operands, so fake a ResolvedInsnId.
                match crate::hir::ResolvedInsnId(insn_id).insn(function) {
                    Insn::Param => {
                        jit.opnds[insn_id] = Some(asm.new_block_param(VALUE_BITS));
                    },
                    insn => unreachable!("Non-param insn found in block.params: {insn:?}"),
                }
            }

            // In JIT entry blocks, LoadArg instructions are the arguments of the function
            if function.is_entry_block(block_id) {
                for &insn_id in block.insns() {
                    let insn_id = function.find_id(insn_id);
                    // These don't have operands, so fake a ResolvedInsnId.
                    match *crate::hir::ResolvedInsnId(insn_id).insn(function) {
                        Insn::LoadArg { idx, .. } => {
                            jit.opnds[insn_id] = Some(asm.param(arg_base + idx as usize));
                        }
                        Insn::EntryPoint { jit_entry_idx: Some(jit_entry_idx) } => jit_entries.push((jit_entry_idx, lir_block_id)),
                        Insn::EntryPoint { jit_entry_idx: None } => interp_entry = Some(lir_block_id),
                        _ => {}
                    }
                }
            }

            // Compile all instructions
            for (insn_idx, &insn_id) in block.insns().enumerate() {
                let insn = function.find(insn_id);

                asm_comment!(asm, "Insn: {insn_id} {insn}");
                let result = match &insn {
                    Insn::CondBranch { val, if_true, if_false } => {
                        let val_opnd = jit.get_opnd(*val);
                        let true_branch = edge(&jit, if_true);
                        let false_branch = edge(&jit, if_false);

                        asm.test(val_opnd, val_opnd);
                        asm.branch(Cond::Nz, Target::Block(Box::new(true_branch)), Target::Block(Box::new(false_branch)));
                        Ok(())
                    }
                    Insn::CondBranchHasType(cond_branch) => {
                        let CondBranchHasTypeData { val, expected, if_true, if_false } = &**cond_branch;
                        let val_opnd = jit.get_opnd(*val);
                        let val_type = function.type_of(*val);
                        let true_branch = edge(&jit, if_true);
                        let false_branch = edge(&jit, if_false);

                        gen_cond_branch_has_type(&mut asm, val_opnd, val_type, *expected, true_branch, false_branch);
                        Ok(())
                    }
                    Insn::CondBranchTest { val, if_true, if_false } => {
                        let val_opnd = jit.get_opnd(*val);
                        let true_branch = edge(&jit, if_true);
                        let false_branch = edge(&jit, if_false);

                        gen_cond_branch_test(&mut asm, val_opnd, true_branch, false_branch);
                        Ok(())
                    }
                    Insn::Jump(target) => {
                        let branch_edge = edge(&jit, target);
                        asm.jmp(Target::Block(Box::new(branch_edge)));

                        // Jump should always be the last instruction in an HIR block
                        assert!(insn_idx == block.insns().len() - 1, "Jump must be the last instruction in HIR block");
                        Ok(())
                    },
                    _ => {
                        gen_insn(&mut jit, &mut asm, function, insn_id, &insn)
                    }
                };

                if let Err(last_snapshot) = result {
                    debug!("ZJIT: gen_function: Failed to compile insn: {insn_id} {insn}. Generating side-exit.");
                    gen_incr_counter(&mut asm, exit_counter_for_unhandled_hir_insn(&insn));
                    let reason = match insn {
                        Insn::InvokeBuiltin { .. } => SideExitReason::UnhandledHIRInvokeBuiltin,
                        _                          => SideExitReason::UnhandledHIRUnknown(insn_id),
                    };
                    gen_side_exit(&mut jit, &mut asm, function, &reason, None, &function.frame_state(last_snapshot));
                    // Don't bother generating code after a side-exit. We won't run it.
                    break;
                };
                // It's fine; we generated the instruction
            }
        }

        asm.set_current_block(dispatch_block);
        jit_entries.sort_by_key(|&(jit_entry_idx, _)| jit_entry_idx);
        for (expected_idx, &(jit_entry_idx, _)) in jit_entries.iter().enumerate() {
            assert_eq!(expected_idx, jit_entry_idx, "JIT entries should be numbered from 0 without gaps");
        }
        if takes_selector {
            // Have the function start by going to the entry that its caller asks for: 0 is the
            // interpreter entry, and `jit_entry_idx + 1` is a JIT entry.
            let mut entries = vec![interp_entry.expect("a function should have an interpreter entry")];
            entries.extend(jit_entries.iter().map(|&(_, block)| block));
            let selector = asm.param(0);
            asm.entry_switch(selector, &entries);
        } else if interp_entry_args.is_some() {
            asm.enter(jit_entries[0].1);
        } else {
            assert!(jit_entries.is_empty(), "compiled code should only enter the function in one place");
            asm.enter(interp_entry.expect("a function should have an interpreter entry"));
        }

        Ok((jit, asm, jit_entries.len(), interp_entry_args))
    })?;

    // Generate code if everything can be compiled
    let code = asm.compile(cb)?;
    let start_ptr = code.entry;
    perf::register_current_iseq_range(cb, iseq, start_ptr);
    if ZJITState::should_log_compiled_iseqs() {
        let iseq_name = iseq_get_location(iseq, 0);
        ZJITState::log_compile(iseq_name);
    }
    // Have the JIT-to-JIT calls ask for the code of their callees
    for iseq_call in jit.iseq_calls.iter() {
        let Some(call_index) = iseq_call.call_index.get() else { continue };
        let stub = gen_call_stub(cb, iseq_call.num_args.get())?;
        iseq_call.stub.set(Some(stub));
        *iseq_call.sites.borrow_mut() = code.calls[call_index].clone();
        iseq_call.unlink(cb);
        for site in iseq_call.sites.borrow().iter() {
            // The generated code refers to the IseqCall, so keep it for as long as the code, i.e. forever
            register_call_site(site.raw_ptr(cb) as usize + backend::CALL_BYTES, Rc::into_raw(iseq_call.clone()));
        }
    }
    if cb.has_dropped_bytes() {
        return Err(CompileError::OutOfMemory);
    }
    // A function that takes a selector has its entries start in the same place
    let jit_entry_ptrs = vec![start_ptr; num_jit_entries];
    let start_ptr = match interp_entry_args {
        Some(args) => gen_interp_entry(cb, version, function, start_ptr, &args)?,
        None => start_ptr,
    };
    Ok((IseqCodePtrs { start_ptr, jit_entry_ptrs }, code.oops, code.patch_points, jit.iseq_calls))
}

/// Whether the code of `iseq` takes the entry to run before its arguments: 0 for the interpreter
/// entry, and `jit_entry_idx + 1` for a JIT entry. That's so when compiled code can enter it in
/// more than one place, which is what optional parameters make for. Other ISEQs don't pay for
/// picking an entry.
fn iseq_takes_entry_selector(iseq: IseqPtr) -> bool {
    unsafe { iseq.opt_table_slice() }.len() > 1
}

/// For a function with one JIT entry, find what the interpreter entry would pass to the JIT entry
/// to run the same code: the instruction for each argument, or None for an argument that the
/// function makes no use of. This returns None when the interpreter entry does something else
/// than going where the JIT entry goes.
fn interp_entry_args(function: &Function, jit_entry_block: hir::BlockId) -> Option<Vec<Option<InsnId>>> {
    let jump = |block: hir::BlockId| match function.find(*function.block(block).insns().last()?) {
        Insn::Jump(edge) => Some(edge),
        _ => None,
    };
    let interp_edge = jump(function.interp_entry_block())?;
    let jit_edge = jump(jit_entry_block)?;
    if interp_edge.target != jit_edge.target || interp_edge.args.len() != jit_edge.args.len() {
        return None;
    }
    let mut args: Vec<Option<InsnId>> = vec![];
    for (&interp_arg, &jit_arg) in interp_edge.args.iter().zip(jit_edge.args.iter()) {
        let interp_arg = function.find_id(interp_arg);
        match function.find(jit_arg) {
            Insn::LoadArg { idx, .. } => {
                let idx = idx as usize;
                if args.len() <= idx {
                    args.resize(idx + 1, None);
                }
                if args[idx].is_some_and(|other| other != interp_arg) {
                    return None;
                }
                args[idx] = Some(interp_arg);
            }
            Insn::Const { val: jit_val } => match function.find(interp_arg) {
                Insn::Const { val: interp_val } if interp_val == jit_val => {}
                _ => return None,
            },
            _ => return None,
        }
    }
    Some(args)
}

/// Compile what the interpreter calls to run a function with one JIT entry at `jit_entry`: code
/// that reads from the frame what the JIT entry takes as arguments, which are `args`, and calls
/// it. Returns the address of the code.
fn gen_interp_entry(cb: &mut CodeBlock, version: IseqVersionRef, function: &Function, jit_entry: CodePtr, args: &[Option<InsnId>]) -> Result<CodePtr, CompileError> {
    let mut jit = JITState::new(version, function.num_insns(), 0);
    let mut asm = Assembler::new(0, 0);
    for &insn_id in function.block(function.interp_entry_block()).insns() {
        let insn = function.find(insn_id);
        match insn {
            // The JIT entry does these
            Insn::EntryPoint { .. } | Insn::IncrCounterPtr { .. } | Insn::Jump(_) => {}
            _ => {
                if gen_insn(&mut jit, &mut asm, function, insn_id, &insn).is_err() {
                    debug!("ZJIT: gen_interp_entry: Failed to compile insn: {insn_id} {insn}");
                    return Err(CompileError::CodegenFailure);
                }
            }
        }
    }
    let mut call_args = vec![EC, CFP, SP];
    call_args.extend(args.iter().map(|arg| arg.map_or(Opnd::Value(Qnil), |arg| jit.get_opnd(arg))));
    let ret = asm.jit_call_opnd(Opnd::const_ptr(jit_entry.raw_ptr(cb)), call_args);
    asm.cret(ret);
    Ok(asm.compile(cb)?.entry)
}

/// Compile an instruction
fn gen_insn(jit: &mut JITState, asm: &mut Assembler, function: &Function, insn_id: InsnId, insn: &Insn) -> Result<(), InsnId> {
    // Convert InsnId to Opnd
    macro_rules! opnd {
        ($insn_id:ident) => {
            jit.get_opnd($insn_id.clone())
        };
    }

    macro_rules! opnds {
        ($insn_ids:ident) => {
            {
                $insn_ids.iter().map(|insn_id| jit.get_opnd(*insn_id)).collect::<Vec<_>>()
            }
        };
    }

    macro_rules! no_output {
        ($call:expr) => {
            { let () = $call; return Ok(()); }
        };
    }

    if !matches!(*insn, Insn::Snapshot { .. }) {
        asm_comment!(asm, "Insn: {insn_id} {insn}");
    }

    let out_opnd = match insn {
        Insn::Comment { .. } => return Ok(()), // comment instruction, no code generation
        &Insn::Const { val: Const::Value(val) } => gen_const_value(val),
        &Insn::Const { val: Const::CPtr(val) } => gen_const_cptr(val),
        &Insn::Const { val: Const::CInt64(val) } => gen_const_long(val),
        &Insn::Const { val: Const::CUInt16(val) } => gen_const_uint16(val),
        &Insn::Const { val: Const::CUInt32(val) } => gen_const_uint32(val),
        &Insn::Const { val: Const::CUInt64(val) } => Opnd::UImm(val),
        &Insn::Const { val: Const::CAttrIndex(val) } => gen_const_attr_index_t(val),
        &Insn::Const { val: Const::CShape(val) } => {
            assert_eq!(SHAPE_ID_NUM_BITS, 32);
            gen_const_uint32(val.0)
        }
        &Insn::Const { val: Const::CBool(val) } => Opnd::UImm(val.into()),
        Insn::Const { .. } => panic!("Unexpected Const in gen_insn: {insn}"),
        Insn::NewArray { elements, state } => gen_new_array(jit, asm, function, opnds!(elements), &function.frame_state(*state)),
        Insn::NewHash { elements, state } => {
            // See hash.c rb_any_cmp / rb_any_hash
            // Both Symbol and exact String are hashed and compared without ever invoking
            // a Ruby method as long as they're compared to the same type.
            let simple_keys =
              elements.iter().step_by(2).all(|&key| function.type_of(key).is_subtype(types::Symbol) ) ||
              elements.iter().step_by(2).all(|&key| function.type_of(key).is_subtype(types::StringExact) );
            gen_new_hash(jit, asm, function, opnds!(elements), simple_keys, &function.frame_state(*state))
        }
        Insn::NewRange { low, high, flag, state } => gen_new_range(jit, asm, function, opnd!(low), opnd!(high), *flag, &function.frame_state(*state)),
        Insn::NewRangeFixnum { low, high, flag, state } => gen_new_range_fixnum(jit, asm, function, opnd!(low), opnd!(high), *flag, &function.frame_state(*state)),
        Insn::ArrayDup { val, state } => gen_array_dup(jit, asm, function, *val, opnd!(val), &function.frame_state(*state)),
        Insn::AdjustBounds { index, length } => gen_adjust_bounds(asm, opnd!(index), opnd!(length)),
        Insn::ArrayAref { array, index, .. } => gen_array_aref(asm, opnd!(array), opnd!(index)),
        Insn::ArrayArefChecked { array, index, length } => gen_array_aref_checked(jit, asm, opnd!(array), opnd!(index), opnd!(length)),
        Insn::ArrayStore { array, index, val, state } => {
            no_output!(gen_array_store(jit, asm, function, opnd!(array), opnd!(index), opnd!(val), function.type_of(*val), &function.frame_state(*state)))
        }
        Insn::ArrayPop { array, state } => gen_array_pop(asm, opnd!(array), &function.frame_state(*state)),
        Insn::ArrayLength { array } => gen_array_length(asm, opnd!(array)),
        Insn::ObjectAlloc { val, state } => gen_object_alloc(jit, asm, function, opnd!(val), &function.frame_state(*state)),
        &Insn::ObjectAllocClass { class, state } => gen_object_alloc_class(jit, asm, function, class, &function.frame_state(state)),
        Insn::StringCopy { val, chilled, state } => gen_string_copy(jit, asm, function, *val, opnd!(val), *chilled, &function.frame_state(*state)),
        Insn::StringConcat { strings, state } => gen_string_concat(jit, asm, function, opnds!(strings), &function.frame_state(*state)),
        Insn::StringCoderange { string, cached } => gen_string_coderange(jit, asm, opnd!(string), opnd!(cached)),
        &Insn::StringGetbyte { string, index } => gen_string_getbyte(asm, opnd!(string), opnd!(index)),
        Insn::StringByteslice { string, beg, len, state } => gen_string_byteslice(asm, opnd!(string), opnd!(beg), opnd!(len), &function.frame_state(*state)),
        Insn::StringSetbyteFixnum { string, index, value } => gen_string_setbyte_fixnum(asm, opnd!(string), opnd!(index), opnd!(value)),
        Insn::StringAppend { recv, other, state } => gen_string_append(jit, asm, function, opnd!(recv), opnd!(other), &function.frame_state(*state)),
        Insn::StringAppendCodepoint { recv, other, state } => gen_string_append_codepoint(jit, asm, function, opnd!(recv), opnd!(other), &function.frame_state(*state)),
        Insn::StringEqual { left, right } => gen_string_equal(asm, opnd!(left), opnd!(right)),
        &Insn::LoadFixnum { ptr, num_bytes, byteswap } => gen_load_fixnum(asm, opnd!(ptr), num_bytes, byteswap),
        Insn::StringIntern { val, state } => gen_intern(jit, asm, function, opnd!(val), &function.frame_state(*state)),
        Insn::ToRegexp { opt, values, state } => gen_toregexp(jit, asm, function, *opt, opnds!(values), &function.frame_state(*state)),
        Insn::Param => unreachable!("block.insns should not have Insn::Param"),
        Insn::LoadArg { .. } => return Ok(()), // an argument of the function; see gen_function()
        Insn::Snapshot { .. } => return Ok(()), // we don't need to do anything for this instruction at the moment
        &Insn::Send { cd, block: None, state, reason, .. } => gen_send_without_block(jit, asm, function, cd, &function.frame_state(state), reason),
        &Insn::Send { cd, block: Some(BlockHandler::BlockIseq(blockiseq)), state, reason, .. } => gen_send(jit, asm, function, cd, blockiseq, &function.frame_state(state), reason),
        &Insn::Send { cd, block: Some(BlockHandler::BlockArg), state, reason, .. } => gen_send(jit, asm, function, cd, std::ptr::null(), &function.frame_state(state), reason),
        &Insn::Send { block: Some(BlockHandler::BlockArgProc(_) | BlockHandler::SpecVal(_)), .. } => unreachable!("BlockArgProc and SpecVal only appear in SendDirect"),
        &Insn::SendForward { cd, blockiseq, state, reason, .. } => gen_send_forward(jit, asm, function, cd, blockiseq, &function.frame_state(state), reason),
        Insn::SendDirect(insn) => {
            let SendDirectData { cd, cme, iseq, recv, args, jit_entry_idx, block, state, exit_state, .. } = &**insn;
            gen_send_iseq_direct(
                jit, asm,
                function, *cd, *cme, *iseq, opnd!(recv), opnds!(args),
                *jit_entry_idx, &function.frame_state(*state), &function.frame_state(*exit_state), block.map(|bh| lower_block_handler(jit, bh)),
            )
        }
        Insn::PushInlineFrame { cme, iseq, recv, num_args, block, state, exit_state, captured } => {
            no_output!(gen_push_inline_frame(jit, asm, function, *cme, *iseq, opnd!(recv), *num_args, &function.frame_state(*state), &function.frame_state(*exit_state), block.map(|bh| lower_block_handler(jit, bh)), captured.map(|c| jit.get_opnd(c))))
        },
        Insn::PopInlineFrame { iseq, argc, state } => {
            no_output!(gen_pop_inline_frame(asm, *iseq, *argc, &function.frame_state(*state)))
        },
        &Insn::InvokeSuper { cd, blockiseq, state, reason, .. } => gen_invokesuper(jit, asm, function, cd, blockiseq, &function.frame_state(state), reason),
        &Insn::InvokeSuperForward { cd, blockiseq, state, reason, .. } => gen_invokesuperforward(jit, asm, function, cd, blockiseq, &function.frame_state(state), reason),
        &Insn::InvokeBlock { cd, state, reason, .. } => gen_invokeblock(jit, asm, function, cd, &function.frame_state(state), reason),
        Insn::InvokeBlockIfunc { cd, block_handler, args, state, .. } => gen_invokeblock_ifunc(jit, asm, function, *cd, opnd!(block_handler), opnds!(args), &function.frame_state(*state)),
        Insn::InvokeProc { recv, args, state } => gen_invokeproc(jit, asm, function, opnd!(recv), opnds!(args), &function.frame_state(*state)),
        Insn::InvokeBuiltin { bf, leaf, args, state, .. } => gen_invokebuiltin(jit, asm, function, &function.frame_state(*state), unsafe { &**bf }, *leaf, opnds!(args)),
        Insn::InvokeBlockIseqDirect { iseq, captured, args, state } => gen_invoke_block_iseq_direct(jit, asm, function, *iseq, opnd!(captured), opnds!(args), &function.frame_state(*state)),
        &Insn::EntryPoint { jit_entry_idx } => no_output!(gen_entry_point(jit, asm, jit_entry_idx)),
        Insn::Return { val } => no_output!(gen_return(asm, opnd!(val))),
        Insn::FixnumAdd { left, right, state } => gen_fixnum_add(jit, asm, function, opnd!(left), opnd!(right), &function.frame_state(*state)),
        Insn::FixnumSub { left, right, state } => gen_fixnum_sub(jit, asm, function, opnd!(left), opnd!(right), &function.frame_state(*state)),
        Insn::FixnumMult { left, right, state } => gen_fixnum_mult(jit, asm, function, opnd!(left), opnd!(right), &function.frame_state(*state)),
        Insn::FixnumDiv { left, right, state } => gen_fixnum_div(jit, asm, function, opnd!(left), opnd!(right), &function.frame_state(*state)),
        Insn::FloatAdd { recv, other, state } => gen_float_add(asm, opnd!(recv), opnd!(other), &function.frame_state(*state)),
        Insn::FloatSub { recv, other, state } => gen_float_sub(asm, opnd!(recv), opnd!(other), &function.frame_state(*state)),
        Insn::FloatMul { recv, other, state } => gen_float_mul(asm, opnd!(recv), opnd!(other), &function.frame_state(*state)),
        Insn::FloatDiv { recv, other, state } => gen_float_div(asm, opnd!(recv), opnd!(other), &function.frame_state(*state)),
        Insn::FloatToInt { recv, state } => gen_float_to_int(asm, opnd!(recv), &function.frame_state(*state)),
        Insn::FixnumEq { left, right } => gen_fixnum_eq(asm, opnd!(left), opnd!(right)),
        Insn::FixnumLt { left, right } => gen_fixnum_lt(asm, opnd!(left), opnd!(right)),
        Insn::FixnumLe { left, right } => gen_fixnum_le(asm, opnd!(left), opnd!(right)),
        Insn::FixnumGt { left, right } => gen_fixnum_gt(asm, opnd!(left), opnd!(right)),
        Insn::FixnumGe { left, right } => gen_fixnum_ge(asm, opnd!(left), opnd!(right)),
        Insn::FixnumAnd { left, right } => gen_fixnum_and(asm, opnd!(left), opnd!(right)),
        Insn::FixnumOr { left, right } => gen_fixnum_or(asm, opnd!(left), opnd!(right)),
        Insn::FixnumXor { left, right } => gen_fixnum_xor(asm, opnd!(left), opnd!(right)),
        Insn::IntAdd { left, right } => asm.add(opnd!(left), opnd!(right)),
        Insn::IntLt { left, right } => {
            asm.cmp(opnd!(left), opnd!(right));
            asm.csel_l(1.into(), 0.into())
        }
        Insn::IntAnd { left, right } => asm.and(opnd!(left), opnd!(right)),
        Insn::IntOr { left, right } => gen_int_or(asm, opnd!(left), opnd!(right)),
        &Insn::FixnumLShift { left, right, state } => {
            // We only create FixnumLShift when we know the shift amount statically and it's in [0,
            // 63].
            let shift_amount = function.type_of(right).fixnum_value().unwrap() as u64;
            gen_fixnum_lshift(jit, asm, function, opnd!(left), shift_amount, &function.frame_state(state))
        }
        &Insn::FixnumRShift { left, right } => {
            // We only create FixnumRShift when we know the shift amount statically and it's in [0,
            // 63].
            let shift_amount = function.type_of(right).fixnum_value().unwrap() as u64;
            gen_fixnum_rshift(asm, opnd!(left), shift_amount)
        }
        &Insn::FixnumMod { left, right, state } => gen_fixnum_mod(jit, asm, function, opnd!(left), opnd!(right), &function.frame_state(state)),
        &Insn::FixnumAref { recv, index } => gen_fixnum_aref(asm, opnd!(recv), opnd!(index)),
        &Insn::IsMethodCfunc { val, cd, cfunc, state } => gen_is_method_cfunc(asm, opnd!(val), cd, cfunc, &function.frame_state(state)),
        &Insn::IsBitEqual { left, right } => gen_is_bit_equal(asm, opnd!(left), opnd!(right)),
        &Insn::IsBitNotEqual { left, right } => gen_is_bit_not_equal(asm, opnd!(left), opnd!(right)),
        &Insn::BoxBool { val } => gen_box_bool(asm, opnd!(val)),
        &Insn::BoxFixnum { val, state } => gen_box_fixnum(jit, asm, function, opnd!(val), &function.frame_state(state)),
        &Insn::UnboxFixnum { val } => gen_unbox_fixnum(asm, opnd!(val)),
        Insn::Test { val } => gen_test(asm, opnd!(val)),
        Insn::BoolNegate { val } => gen_bool_negate(asm, opnd!(val), function.type_of(*val)),
        Insn::RefineType { val, .. } => opnd!(val),
        &Insn::GuardType { val, guard_type, state, recompile } => {
            let val_type = function.type_of(val);
            gen_guard_type(jit, asm, function, opnd!(val), val_type, guard_type, recompile, &function.frame_state(state))
        }
        &Insn::GuardBitEquals { val, expected, ref reason, state, recompile } => gen_guard_bit_equals(jit, asm, function, opnd!(val), expected, **reason, recompile, &function.frame_state(state)),
        &Insn::GuardAnyBitSet { val, mask, ref reason, state, recompile, .. } => gen_guard_any_bit_set(jit, asm, function, opnd!(val), mask, **reason, recompile, &function.frame_state(state)),
        &Insn::GuardNoBitsSet { val, mask, ref reason, state, .. } => gen_guard_no_bits_set(jit, asm, function, opnd!(val), mask, **reason, &function.frame_state(state)),
        &Insn::GuardNotNull { val, ref reason, state } => gen_guard_not_null(jit, asm, function, opnd!(val), **reason, &function.frame_state(state)),
        &Insn::GuardLess { left, right, ref reason, state } => gen_guard_less(jit, asm, function, opnd!(left), opnd!(right), **reason, &function.frame_state(state)),
        &Insn::GuardGreaterEq { left, right, state, .. } => gen_guard_greater_eq(jit, asm, function, opnd!(left), opnd!(right), &function.frame_state(state)),
        Insn::PatchPoint { invariant, state } => no_output!(gen_patch_point(jit, asm, function, invariant, &function.frame_state(*state))),
        Insn::CCall { cfunc, recv, args, name, owner, return_type: _, elidable: _ } => gen_ccall(asm, *cfunc, *name, *owner, opnd!(recv), opnds!(args)),
        Insn::CCallWithFrame(insn) => {
            let CCallWithFrameData { cfunc, recv, name, args, cme, state, block, .. } = &**insn;
            gen_ccall_with_frame(jit, asm, function, *cfunc, *name, opnd!(recv), opnds!(args), *cme, *block, &function.frame_state(*state))
        }
        Insn::CCallVariadic(insn) => {
            let CCallVariadicData { cfunc, recv, name, args, cme, state, block, .. } = &**insn;
            gen_ccall_variadic(jit, asm, function, *cfunc, *name, opnd!(recv), opnds!(args), *cme, *block, &function.frame_state(*state))
        }
        Insn::GetIvar { self_val, id, ic, state } => gen_getivar(jit, asm, function, *self_val, opnd!(self_val), *id, *ic, &function.frame_state(*state)),
        Insn::SetGlobal { id, val, state } => no_output!(gen_setglobal(jit, asm, function, *id, opnd!(val), &function.frame_state(*state))),
        Insn::GetGlobal { id, state } => gen_getglobal(jit, asm, function, *id, &function.frame_state(*state)),
        &Insn::IsBlockParamModified { flags } => gen_is_block_param_modified(asm, opnd!(flags)),
        &Insn::GetBlockParam { ep_offset, level, state } => gen_getblockparam(jit, asm, function, ep_offset, level, &function.frame_state(state), false),
        &Insn::SymToProc { ep_offset, level, state } => gen_getblockparam(jit, asm, function, ep_offset, level, &function.frame_state(state), true),
        &Insn::SetLocal { val, ep_offset, level, .. } => no_output!(gen_setlocal(asm, opnd!(val), function.type_of(val), ep_offset, level)),
        Insn::GetConstant { klass, id, allow_nil, state } => gen_getconstant(jit, asm, function, opnd!(klass), *id, opnd!(allow_nil), &function.frame_state(*state)),
        Insn::GetConstantPath { ic, state } => gen_get_constant_path(jit, asm, function, *ic, &function.frame_state(*state)),
        Insn::GetClassVar { id, ic, state } => gen_getclassvar(jit, asm, function, *id, *ic, &function.frame_state(*state)),
        Insn::SetClassVar { id, val, ic, state } => no_output!(gen_setclassvar(jit, asm, function, *id, opnd!(val), *ic, &function.frame_state(*state))),
        Insn::SetIvar { self_val, id, ic, val, state } => no_output!(gen_setivar(jit, asm, function, opnd!(self_val), *id, *ic, opnd!(val), &function.frame_state(*state))),
        Insn::FixnumBitCheck { val, index } => gen_fixnum_bit_check(asm, opnd!(val), *index),
        Insn::SideExit { state, reason, recompile } => no_output!(gen_side_exit(jit, asm, function, reason, *recompile, &function.frame_state(*state))),
        Insn::PutSpecialObject { value_type, state } => gen_putspecialobject(jit, asm, function, *value_type, &function.frame_state(*state)),
        Insn::AnyToString { val, state } => gen_anytostring(asm, opnd!(val), &function.frame_state(*state)),
        Insn::FixnumToString { val, state } => gen_fixnum_to_string(asm, opnd!(val), &function.frame_state(*state)),
        Insn::Defined { op_type, obj, pushval, v, lep_level, state } => gen_defined(jit, asm, function, *op_type, *obj, *pushval, opnd!(v), *lep_level, &function.frame_state(*state)),
        Insn::CheckMatch { target, pattern, flag, state } => gen_checkmatch(jit, asm, function, opnd!(target), opnd!(pattern), *flag, &function.frame_state(*state)),
        Insn::GetSpecialSymbol { symbol_type, state } => gen_getspecial_symbol(asm, *symbol_type, &function.frame_state(*state)),
        Insn::GetSpecialNumber { nth, state } => gen_getspecial_number(asm, *nth, &function.frame_state(*state)),
        &Insn::IncrCounter(counter) => no_output!(gen_incr_counter(asm, counter)),
        Insn::IncrCounterPtr { counter_ptr } => no_output!(gen_incr_counter_ptr(asm, *counter_ptr)),
        &Insn::CheckInterrupts { state } => no_output!(gen_check_interrupts(jit, asm, function, &function.frame_state(state))),
        Insn::BreakPoint => no_output!(asm.breakpoint()),
        Insn::Unreachable => no_output!(asm.abort()),
        &Insn::HashDup { val, state } => { gen_hash_dup(jit, asm, function, val, opnd!(val), &function.frame_state(state)) },
        &Insn::HashAref { hash, key, state } => { gen_hash_aref(jit, asm, function, opnd!(hash), opnd!(key), &function.frame_state(state)) },
        &Insn::HashAset { hash, key, val, state } => { no_output!(gen_hash_aset(jit, asm, function, opnd!(hash), opnd!(key), opnd!(val), &function.frame_state(state))) },
        &Insn::ArrayPush { array, val, state } => { no_output!(gen_array_push(asm, opnd!(array), opnd!(val), &function.frame_state(state))) },
        &Insn::ToNewArray { val, state } => { gen_to_new_array(jit, asm, function, opnd!(val), &function.frame_state(state)) },
        &Insn::ToArray { val, state } => { gen_to_array(jit, asm, function, opnd!(val), &function.frame_state(state)) },
        &Insn::DefinedIvar { self_val, id, pushval, .. } => { gen_defined_ivar(asm, opnd!(self_val), id, pushval) },
        &Insn::ArrayExtend { left, right, state } => { no_output!(gen_array_extend(jit, asm, function, opnd!(left), opnd!(right), &function.frame_state(state))) },
        Insn::LoadPC => gen_load_pc(asm),
        Insn::LoadEC => gen_load_ec(),
        Insn::LoadSP => gen_load_sp(),
        &Insn::GetEP { level } => gen_get_ep(asm, level),
        Insn::LoadSelf => gen_load_self(asm),
        &Insn::LoadField { recv, id, offset, return_type: _, num_bits } => gen_load_field(asm, opnd!(recv), id, offset, num_bits),
        &Insn::StoreField { recv, id, offset, val, num_bits } => no_output!(gen_store_field(asm, opnd!(recv), id, offset, opnd!(val), num_bits)),
        &Insn::WriteBarrier { recv, val } => no_output!(gen_write_barrier(jit, asm, opnd!(recv), opnd!(val), function.type_of(val))),
        &Insn::IsBlockGiven { block_handler } => gen_is_block_given(asm, opnd!(block_handler)),
        Insn::ArrayInclude { elements, target, state } => gen_array_include(jit, asm, function, opnds!(elements), opnd!(target), &function.frame_state(*state)),
        Insn::ArrayPackBuffer { elements, fmt, buffer, state } => gen_array_pack_buffer(jit, asm, function, opnds!(elements), opnd!(fmt), (*buffer).map(|buffer| opnd!(buffer)), &function.frame_state(*state)),
        &Insn::DupArrayInclude { ary, target, state } => gen_dup_array_include(jit, asm, function, ary, opnd!(target), &function.frame_state(state)),
        Insn::ArrayHash { elements, state } => gen_opt_newarray_hash(jit, asm, function, opnds!(elements), &function.frame_state(*state)),
        &Insn::IsA { val, class } => gen_is_a(jit, asm, opnd!(val), opnd!(class)),
        &Insn::ArrayMax { ref elements, state } => gen_array_max(jit, asm, function, opnds!(elements), &function.frame_state(state)),
        &Insn::ArrayMin { ref elements, state } => gen_array_min(jit, asm, function, opnds!(elements), &function.frame_state(state)),
        &Insn::Throw { throw_state, val, state } => no_output!(gen_throw(jit, asm, function, throw_state, opnd!(val), &function.frame_state(state))),
        &Insn::CondBranch { .. } | &Insn::CondBranchHasType { .. } | &Insn::CondBranchTest { .. }
        | &Insn::Jump { .. } | Insn::Entries { .. } => unreachable!(),
    };

    assert!(insn.has_output(), "Cannot write LIR output of HIR instruction with no output: {insn}");

    // If the instruction has an output, remember it in jit.opnds
    jit.opnds[insn_id] = Some(out_opnd);

    Ok(())
}

// Get EP at `level` from CFP
fn gen_get_ep(asm: &mut Assembler, level: u32) -> Opnd {
    // Load environment pointer EP from CFP into a register
    let ep_opnd = Opnd::mem(64, CFP, RUBY_OFFSET_CFP_EP);
    let mut ep_opnd = asm.load(ep_opnd);

    for _ in 0..level {
        // Get the previous EP from the current EP
        // See GET_PREV_EP(ep) macro
        // VALUE *prev_ep = ((VALUE *)((ep)[VM_ENV_DATA_INDEX_SPECVAL] & ~0x03))
        const UNTAGGING_MASK: Opnd = Opnd::Imm(!0x03);
        let offset = SIZEOF_VALUE_I32 * VM_ENV_DATA_INDEX_SPECVAL;
        ep_opnd = asm.load(Opnd::mem(64, ep_opnd, offset));
        ep_opnd = asm.and(ep_opnd, UNTAGGING_MASK);
    }

    ep_opnd
}

fn gen_defined(jit: &JITState, asm: &mut Assembler, function: &Function, op_type: defined_type, obj: VALUE, pushval: VALUE, tested_value: Opnd, lep_level: u32, state: &FrameState) -> Opnd {
    match op_type as defined_type {
        DEFINED_YIELD => {
            // `lep_level` was precomputed at HIR construction so we can materialize the local EP
            // inline without walking the parent iseq chain here.
            let lep = gen_get_ep(asm, lep_level);
            let block_handler = asm.load(Opnd::mem(64, lep, SIZEOF_VALUE_I32 * VM_ENV_DATA_INDEX_SPECVAL));
            let pushval = asm.load(pushval.into());
            asm.cmp(block_handler, VM_BLOCK_HANDLER_NONE.into());
            asm.csel_e(Qnil.into(), pushval)
        }
        _ => {
            // Save the PC and SP because the callee may allocate or call #respond_to?
            gen_prepare_non_leaf_call(jit, asm, function, state);

            // TODO: Inline the cases for each op_type
            // Call vm_defined(ec, reg_cfp, op_type, obj, v)
            let def_result = asm_ccall!(asm, rb_vm_defined, EC, CFP, op_type.into(), obj.into(), tested_value);

            asm.cmp(def_result.with_num_bits(8), 0.into());
            asm.csel_ne(pushval.into(), Qnil.into())
        }
    }
}

/// Similar to gen_defined for DEFINED_YIELD
fn gen_is_block_given(asm: &mut Assembler, block_handler: Opnd) -> Opnd {
    asm.cmp(block_handler, VM_BLOCK_HANDLER_NONE.into());
    asm.csel_e(Qfalse.into(), Qtrue.into())
}

fn gen_unbox_fixnum(asm: &mut Assembler, val: Opnd) -> Opnd {
    asm.rshift(val, Opnd::UImm(1))
}

/// Set a local variable from a higher scope or the heap. `local_ep_offset` is in number of VALUEs.
/// We generate this instruction with level=0 only when the local variable is on the heap, so we
/// can't optimize the level=0 case using the SP register.
fn gen_setlocal(asm: &mut Assembler, val: Opnd, val_type: Type, local_ep_offset: u32, level: u32) {
    let local_ep_offset = c_int::try_from(local_ep_offset).unwrap_or_else(|_| panic!("Could not convert local_ep_offset {local_ep_offset} to i32"));
    if level > 0 {
        gen_incr_counter(asm, Counter::vm_write_to_parent_iseq_local_count);
    }
    let ep = gen_get_ep(asm, level);

    // When we've proved that we're writing an immediate,
    // we can skip the write barrier.
    if val_type.is_immediate() {
        let offset = -(SIZEOF_VALUE_I32 * local_ep_offset);
        asm.mov(Opnd::mem(64, ep, offset), val);
    } else {
        // We're potentially writing a reference to an IMEMO/env object,
        // so take care of the write barrier with a function.
        let local_index = -local_ep_offset;
        asm_ccall!(asm, rb_vm_env_write, ep, local_index.into(), val);
    }
}

/// Returns 1 (as CBool) when VM_FRAME_FLAG_MODIFIED_BLOCK_PARAM is set; returns 0 otherwise.
fn gen_is_block_param_modified(asm: &mut Assembler, flags: Opnd) -> Opnd {
    asm.test(flags, VM_FRAME_FLAG_MODIFIED_BLOCK_PARAM.into());
    asm.csel_nz(Opnd::Imm(1), Opnd::Imm(0))
}

/// Get the block parameter as a Proc, write it to the environment,
/// and mark the flag as modified.
fn gen_getblockparam(jit: &mut JITState, asm: &mut Assembler, function: &Function, ep_offset: u32, level: u32, state: &FrameState, known_symbol: bool) -> Opnd {
    unsafe extern "C" {
        fn rb_sym_to_proc(sym: VALUE) -> VALUE;
    }

    // This is leaf, but we must put a description
    // of locals here to handle environment escape.
    gen_prepare_non_leaf_call(jit, asm, function, state);
    // Bail out if write barrier is required.
    let ep = gen_get_ep(asm, level);
    let flags = Opnd::mem(VALUE_BITS, ep, SIZEOF_VALUE_I32 * (VM_ENV_DATA_INDEX_FLAGS as i32));
    asm.test(flags, VM_ENV_FLAG_WB_REQUIRED.into());
    asm.jnz(side_exit(jit, function, state, SideExitReason::BlockParamWbRequired));

    // Convert block handler to Proc. When the caller proved the block handler is a symbol,
    // VM_BH_TO_SYMBOL() is an identity cast, so call rb_sym_to_proc() on it directly.
    let block_handler = asm.load(Opnd::mem(VALUE_BITS, ep, SIZEOF_VALUE_I32 * VM_ENV_DATA_INDEX_SPECVAL));
    let proc = if known_symbol {
        asm_ccall!(asm, rb_sym_to_proc, block_handler)
    } else {
        asm_ccall!(asm, rb_vm_bh_to_procval, EC, block_handler)
    };

    let local_ep_offset = c_int::try_from(ep_offset).unwrap_or_else(|_| {
        panic!("Could not convert local_ep_offset {ep_offset} to i32")
    });
    let offset = -(SIZEOF_VALUE_I32 * local_ep_offset);
    asm.mov(Opnd::mem(VALUE_BITS, ep, offset), proc);

    let flags = Opnd::mem(VALUE_BITS, ep, SIZEOF_VALUE_I32 * (VM_ENV_DATA_INDEX_FLAGS as i32));
    let flags_val = asm.load(flags);
    let modified = asm.or(flags_val, VM_FRAME_FLAG_MODIFIED_BLOCK_PARAM.into());
    asm.store(flags, modified);

    asm.load(Opnd::mem(VALUE_BITS, ep, offset))
}

fn gen_guard_less(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, right: Opnd, reason: SideExitReason, state: &FrameState) -> Opnd {
    asm.cmp(left, right);
    asm.jge(side_exit(jit, function, state, reason));
    left
}

fn gen_guard_greater_eq(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, right: Opnd, state: &FrameState) -> Opnd {
    asm.cmp(left, right);
    asm.jl(side_exit(jit, function, state, SideExitReason::GuardGreaterEq));
    left
}

fn gen_get_constant_path(jit: &JITState, asm: &mut Assembler, function: &Function, ic: *const iseq_inline_constant_cache, state: &FrameState) -> Opnd {
    unsafe extern "C" {
        fn rb_vm_opt_getconstant_path(ec: EcPtr, cfp: CfpPtr, ic: *const iseq_inline_constant_cache) -> VALUE;
    }

    // Anything could be called on const_missing
    gen_prepare_non_leaf_call(jit, asm, function, state);

    asm_ccall!(asm, rb_vm_opt_getconstant_path, EC, CFP, Opnd::const_ptr(ic))
}

fn gen_getconstant(jit: &mut JITState, asm: &mut Assembler, function: &Function, klass: Opnd, id: ID, allow_nil: Opnd, state: &FrameState) -> Opnd {
    unsafe extern "C" {
        fn rb_vm_get_ev_const(ec: EcPtr, klass: VALUE, id: ID, allow_nil: VALUE) -> VALUE;
    }

    // Constant lookup can raise and run arbitrary Ruby code via const_missing.
    gen_prepare_non_leaf_call(jit, asm, function, state);

    asm_ccall!(asm, rb_vm_get_ev_const, EC, klass, id.0.into(), allow_nil)
}

fn gen_fixnum_bit_check(asm: &mut Assembler, val: Opnd, index: u8) -> Opnd {
    let bit_test: u64 = 0x01 << (index + 1);
    asm.test(val, bit_test.into());
    asm.csel_z(Qtrue.into(), Qfalse.into())
}

fn gen_invokebuiltin(jit: &JITState, asm: &mut Assembler, function: &Function, state: &FrameState, bf: &rb_builtin_function, leaf: bool, args: Vec<Opnd>) -> Opnd {
    if leaf {
        gen_prepare_leaf_call_with_gc(asm, state);
    } else {
        // Anything can happen inside builtin functions
        gen_prepare_non_leaf_call(jit, asm, function, state);
    }

    let mut cargs = vec![EC];
    cargs.extend(args);

    asm.count_call_to_with(|| unsafe { std::ffi::CStr::from_ptr(bf.name) }.to_str().unwrap().to_owned());
    asm.ccall(bf.func_ptr as *const u8, cargs)
}

/// Record a patch point that should be invalidated on a given invariant
fn gen_patch_point(jit: &mut JITState, asm: &mut Assembler, function: &Function, invariant: &Invariant, state: &FrameState) {
    let invariant = *invariant;
    let exit = build_side_exit(jit, function, state);

    asm.patch_point(Target::SideExit(Box::new(SideExitTarget { exit, reason: PatchPoint(invariant) })), invariant);
}

/// Have the invariant know about a patch point in `version`, to patch it when the invariant stops holding
fn track_patch_point(invariant: Invariant, patch_point: CodePtr, version: IseqVersionRef) {
    match invariant {
        Invariant::BOPRedefined { klass, bop } => {
            track_bop_assumption(klass, bop, patch_point, version);
        }
        Invariant::MethodRedefined { klass: _, method: _, cme } => {
            track_cme_assumption(cme, patch_point, version);
        }
        Invariant::StableConstantNames { const_path, cref } => {
            track_stable_constant_names_assumption(const_path, cref, patch_point, version);
        }
        Invariant::NoTracePoint => {
            track_no_trace_point_assumption(patch_point, version);
        }
        Invariant::NoNewObjHook => {
            track_no_newobj_hook_assumption(patch_point, version);
        }
        Invariant::NoEPEscape(iseq) => {
            track_no_ep_escape_assumption(iseq, patch_point, version);
        }
        Invariant::SingleRactorMode => {
            track_single_ractor_assumption(patch_point, version);
        }
        Invariant::NoSingletonClass { klass } => {
            track_no_singleton_class_assumption(klass, patch_point, version);
        }
        Invariant::RootBoxOnly => {
            track_root_box_assumption(patch_point, version);
        }
    }
}

/// Generate code for a C function call that pushes a frame
fn gen_ccall_with_frame(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cfunc: *const u8,
    name: ID,
    recv: Opnd,
    args: Vec<Opnd>,
    cme: *const rb_callable_method_entry_t,
    block: Option<BlockHandler>,
    state: &FrameState,
) -> Opnd {
    gen_incr_counter(asm, Counter::non_variadic_cfunc_optimized_send_count);
    gen_stack_overflow_check(jit, asm, function, state, state.stack_size());

    let args_with_recv_len = args.len() + 1;
    let caller_stack_size = state.stack().len() - args_with_recv_len;

    // Can't use gen_prepare_non_leaf_call() because we need to adjust the SP
    // to account for the receiver and arguments (and block arguments if any)
    let mut stack_map = vec![StackMapEntry::BasePtr {
        slot_index: jit.base_ptr_slot_index(state.depth),
        stack_size: caller_stack_size.try_into().expect("stack size overflow"),
    }];
    stack_map.extend(build_stack_map(jit, function, &state.with_stack_size(caller_stack_size)));
    let jit_frame = gen_write_jit_frame(asm, state);
    gen_save_sp(asm, caller_stack_size);
    asm_comment!(asm, "save SP as the stack map anchor");
    asm.mov(Opnd::mem(64, NATIVE_BASE_PTR, jit.base_ptr_slot_native_base_ptr_offset()), SP);
    asm.stack_map(stack_map, jit_frame, state.depth);

    let block_handler_specval = if let Some(BlockHandler::BlockIseq(block_iseq)) = block {
        // Change cfp->block_code in the current frame. See vm_caller_setup_arg_block().
        // VM_CFP_TO_CAPTURED_BLOCK then turns &cfp->self into a block handler.
        // rb_captured_block->code.iseq aliases with cfp->block_code.
        asm.store(Opnd::mem(64, CFP, RUBY_OFFSET_CFP_BLOCK_CODE), VALUE::from(block_iseq).into());
        let cfp_self_addr = asm.lea(Opnd::mem(64, CFP, RUBY_OFFSET_CFP_SELF));
        asm.or(cfp_self_addr, Opnd::Imm(1))
    } else {
        VM_BLOCK_HANDLER_NONE.into()
    };

    gen_push_frame(asm, args_with_recv_len, state, ControlFrame {
        recv,
        iseq: None,
        cme,
        frame_type: VM_FRAME_MAGIC_CFUNC | VM_FRAME_FLAG_CFRAME | VM_ENV_FLAG_LOCAL,
        specval: block_handler_specval,
        write_block_code: false,
        forwarded_argc: None, // cfunc doesn't support forwarded arguments
    });

    asm_comment!(asm, "switch to new SP register");
    let sp_offset = (caller_stack_size + VM_ENV_DATA_SIZE.to_usize()) * SIZEOF_VALUE;
    let new_sp = asm.add(SP, sp_offset.into());
    asm.mov(SP, new_sp);

    asm_comment!(asm, "switch to new CFP");
    let new_cfp = asm.sub(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, new_cfp);
    asm.store(Opnd::mem(64, EC, RUBY_OFFSET_EC_CFP), CFP);

    let mut cfunc_args = vec![recv];
    cfunc_args.extend(args);
    asm.count_call_to_with(|| qualified_method_name(unsafe { (*cme).owner }, name));
    let result = asm.ccall(cfunc, cfunc_args);

    asm_comment!(asm, "pop C frame");
    let new_cfp = asm.add(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, new_cfp);
    asm.store(Opnd::mem(64, EC, RUBY_OFFSET_EC_CFP), CFP);

    asm_comment!(asm, "restore SP register for the caller");
    let new_sp = asm.sub(SP, sp_offset.into());
    asm.mov(SP, new_sp);

    result
}

/// Lowering for [`Insn::CCall`]. This is a low-level raw call that doesn't know
/// anything about the callee, so handling for e.g. GC safety is dealt with elsewhere.
fn gen_ccall(asm: &mut Assembler, cfunc: *const u8, name: ID, owner: VALUE, recv: Opnd, args: Vec<Opnd>) -> Opnd {
    let mut cfunc_args = vec![recv];
    cfunc_args.extend(args);
    asm.count_call_to_with(|| if owner == Qnil { name.contents_lossy().to_string() } else { qualified_method_name(owner, name) });
    asm.ccall(cfunc, cfunc_args)
}

// Change cfp->block_code in the current frame. See vm_caller_setup_arg_block().
// VM_CFP_TO_CAPTURED_BLOCK then turns &cfp->self into a block handler.
// rb_captured_block->code.iseq aliases with cfp->block_code.
fn gen_block_handler_specval(asm: &mut Assembler, blockiseq: IseqPtr) -> Opnd {
    asm.store(Opnd::mem(VALUE_BITS, CFP, RUBY_OFFSET_CFP_BLOCK_CODE), VALUE::from(blockiseq).into());
    let cfp_self_addr = asm.lea(Opnd::mem(VALUE_BITS, CFP, RUBY_OFFSET_CFP_SELF));
    asm.or(cfp_self_addr, Opnd::Imm(1))
}

fn lower_block_handler(jit: &JITState, bh: BlockHandler) -> backend::BlockHandler {
    match bh {
        BlockHandler::BlockIseq(blockiseq) => backend::BlockHandler::Iseq(blockiseq),
        BlockHandler::BlockArgProc(proc_id) => backend::BlockHandler::Proc(jit.get_opnd(proc_id)),
        // A raw block handler is a valid specval as is, like a Proc
        BlockHandler::SpecVal(specval) => backend::BlockHandler::Proc(jit.get_opnd(specval)),
        BlockHandler::BlockArg => unreachable!("BlockArg in a direct iseq call"),
    }
}

fn gen_block_handler_opnd(asm: &mut Assembler, bh: backend::BlockHandler) -> Opnd {
    match bh {
        backend::BlockHandler::Iseq(blockiseq) => gen_block_handler_specval(asm, blockiseq),
        backend::BlockHandler::Proc(proc) => proc,
    }
}

/// Generate code for a variadic C function call
/// func(int argc, VALUE *argv, VALUE recv)
fn gen_ccall_variadic(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cfunc: *const u8,
    name: ID,
    recv: Opnd,
    args: Vec<Opnd>,
    cme: *const rb_callable_method_entry_t,
    block: Option<BlockHandler>,
    state: &FrameState,
) -> Opnd {
    gen_incr_counter(asm, Counter::variadic_cfunc_optimized_send_count);
    gen_stack_overflow_check(jit, asm, function, state, state.stack_size());

    let args_with_recv_len = args.len() + 1;

    // Compute the caller's stack size after consuming recv and args.
    // state.stack() includes recv + args, so subtract both.
    let caller_stack_size = state.stack_size() - args_with_recv_len;

    // Can't use gen_prepare_non_leaf_call() because we need to adjust the SP
    // to account for the receiver and arguments.
    // TODO(alan): adjust HIR FrameState to be during-send so we *could* use gen_prepare_non_leaf_call()
    let mut stack_map = vec![StackMapEntry::BasePtr {
        slot_index: jit.base_ptr_slot_index(state.depth),
        stack_size: caller_stack_size.try_into().expect("stack size overflow"),
    }];
    stack_map.extend(build_stack_map(jit, function, &state.with_stack_size(caller_stack_size)));
    let jit_frame = gen_write_jit_frame(asm, state);
    gen_save_sp(asm, caller_stack_size);
    asm_comment!(asm, "save SP as the stack map anchor");
    asm.mov(Opnd::mem(64, NATIVE_BASE_PTR, jit.base_ptr_slot_native_base_ptr_offset()), SP);
    asm.stack_map(stack_map, jit_frame, state.depth);

    let block_handler_specval = if let Some(BlockHandler::BlockIseq(blockiseq)) = block {
        gen_block_handler_specval(asm, blockiseq)
    } else {
        VM_BLOCK_HANDLER_NONE.into()
    };

    gen_push_frame(asm, args_with_recv_len, state, ControlFrame {
        recv,
        iseq: None,
        cme,
        frame_type: VM_FRAME_MAGIC_CFUNC | VM_FRAME_FLAG_CFRAME | VM_ENV_FLAG_LOCAL,
        specval: block_handler_specval,
        write_block_code: false,
        forwarded_argc: None, // cfunc doesn't support forwarded arguments
    });

    asm_comment!(asm, "switch to new SP register");
    let sp_offset = (caller_stack_size + VM_ENV_DATA_SIZE.to_usize()) * SIZEOF_VALUE;
    let new_sp = asm.add(SP, sp_offset.into());
    asm.mov(SP, new_sp);

    asm_comment!(asm, "switch to new CFP");
    let new_cfp = asm.sub(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, new_cfp);
    asm.store(Opnd::mem(64, EC, RUBY_OFFSET_EC_CFP), CFP);

    let argv_ptr = gen_push_opnds(asm, &args);
    asm.count_call_to_with(|| qualified_method_name(unsafe { (*cme).owner }, name));
    let result = asm.ccall(cfunc, vec![args.len().into(), argv_ptr, recv]);

    asm_comment!(asm, "pop C frame");
    let new_cfp = asm.add(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, new_cfp);
    asm.store(Opnd::mem(64, EC, RUBY_OFFSET_EC_CFP), CFP);

    asm_comment!(asm, "restore SP register for the caller");
    let new_sp = asm.sub(SP, sp_offset.into());
    asm.mov(SP, new_sp);

    result
}

/// Allocate an ivar inline cache for JIT code. It's leaked since JIT code is never freed.
/// TODO: Track these in the ISEQ payload and free them once we start freeing JIT code.
fn new_ivar_cache() -> *const iseq_inline_iv_cache_entry {
    Box::leak(Box::new(iseq_inline_iv_cache_entry { value: IVAR_CACHE_INIT }))
}

/// Emit a generic instance variable lookup
fn gen_getivar(jit: &mut JITState, asm: &mut Assembler, function: &Function, recv_id: InsnId, recv: Opnd, id: ID, ic: *const iseq_inline_iv_cache_entry, state: &FrameState) -> Opnd {
    gen_trace_fallback(asm, "getivar");
    if function.type_of(recv_id).could_be(types::Module) {
        // Reading a class or module ivar from a non-owner Ractor raises Ractor::IsolationError.
        gen_prepare_non_leaf_call(jit, asm, function, state);
    }
    // A call to an attr_reader has no inline cache in the ISEQ. rb_ivar_get() would look up the
    // ivar's index in the shape on every call, so give the call an inline cache of its own.
    let ic = if ic.is_null() { new_ivar_cache() } else { ic };
    let iseq = Opnd::Value(state.iseq.into());
    asm_ccall!(asm, rb_vm_getinstancevariable, iseq, recv, id.0.into(), Opnd::const_ptr(ic))
}

/// Emit an uncached instance variable store
fn gen_setivar(jit: &mut JITState, asm: &mut Assembler, function: &Function, recv: Opnd, id: ID, ic: *const iseq_inline_iv_cache_entry, val: Opnd, state: &FrameState) {
    gen_trace_fallback(asm, "setivar");
    // Setting an ivar can raise FrozenError, so we need proper frame state for exception handling.
    gen_prepare_non_leaf_call(jit, asm, function, state);
    if ic.is_null() {
        asm_ccall!(asm, rb_ivar_set, recv, id.0.into(), val);
    } else {
        let iseq = Opnd::Value(state.iseq.into());
        asm_ccall!(asm, rb_vm_setinstancevariable, iseq, recv, id.0.into(), val, Opnd::const_ptr(ic));
    }
}

fn gen_getclassvar(jit: &mut JITState, asm: &mut Assembler, function: &Function, id: ID, ic: *const iseq_inline_cvar_cache_entry, state: &FrameState) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_vm_getclassvariable, VALUE::from(state.iseq).into(), CFP, id.0.into(), Opnd::const_ptr(ic))
}

fn gen_setclassvar(jit: &mut JITState, asm: &mut Assembler, function: &Function, id: ID, val: Opnd, ic: *const iseq_inline_cvar_cache_entry, state: &FrameState) {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_vm_setclassvariable, VALUE::from(state.iseq).into(), CFP, id.0.into(), val, Opnd::const_ptr(ic));
}

/// Look up global variables
fn gen_getglobal(jit: &mut JITState, asm: &mut Assembler, function: &Function, id: ID, state: &FrameState) -> Opnd {
    // `Warning` module's method `warn` can be called when reading certain global variables
    gen_prepare_non_leaf_call(jit, asm, function, state);

    asm_ccall!(asm, rb_gvar_get, id.0.into())
}

/// Intern a string
fn gen_intern(jit: &JITState, asm: &mut Assembler, function: &Function, val: Opnd, state: &FrameState) -> Opnd {
    // rb_str_intern can allocate and raise EncodingError.
    gen_prepare_non_leaf_call(jit, asm, function, state);

    asm_ccall!(asm, rb_str_intern, val)
}

/// Set global variables
fn gen_setglobal(jit: &mut JITState, asm: &mut Assembler, function: &Function, id: ID, val: Opnd, state: &FrameState) {
    // When trace_var is used, setting a global variable can cause exceptions
    gen_prepare_non_leaf_call(jit, asm, function, state);

    asm_ccall!(asm, rb_gvar_set, id.0.into(), val);
}

/// Side-exit into the interpreter
fn gen_side_exit(jit: &mut JITState, asm: &mut Assembler, function: &Function, reason: &SideExitReason, recompile: Option<Recompile>, state: &FrameState) {
    asm.jmp(side_exit_with_recompile(jit, function, state, *reason, recompile));
}

/// Emit a special object lookup
fn gen_putspecialobject(jit: &JITState, asm: &mut Assembler, function: &Function, value_type: SpecialObjectType, state: &FrameState) -> Opnd {
    // rb_vm_get_special_object for CBASE/CONST_BASE can call rb_singleton_class,
    // which allocates (may trigger GC) and can raise TypeError on non-class
    // receivers (e.g. `123.instance_eval { Const = 1 }`). Treat as non-leaf so
    // the PC is saved for GC and stack/locals are spilled for rescue.
    gen_prepare_non_leaf_call(jit, asm, function, state);

    // Get the EP of the current CFP and load it into a register
    let ep_opnd = Opnd::mem(64, CFP, RUBY_OFFSET_CFP_EP);
    let ep_reg = asm.load(ep_opnd);

    asm_ccall!(asm, rb_vm_get_special_object, ep_reg, Opnd::UImm(u64::from(value_type)))
}

fn gen_getspecial_symbol(asm: &mut Assembler, symbol_type: SpecialBackrefSymbol, state: &FrameState) -> Opnd {
    // rb_backref_get reaches rb_vm_svar_lep, which calls CFP_PC/CFP_ISEQ on the
    // current frame, so the PC must be saved before the call.
    gen_prepare_leaf_call_with_gc(asm, state);

    // Fetch a "special" backref based on the symbol type
    let backref = asm_ccall!(asm, rb_backref_get,);

    match symbol_type {
        SpecialBackrefSymbol::LastMatch => {
            asm_ccall!(asm, rb_reg_last_match, backref)
        }
        SpecialBackrefSymbol::PreMatch => {
            asm_ccall!(asm, rb_reg_match_pre, backref)
        }
        SpecialBackrefSymbol::PostMatch => {
            asm_ccall!(asm, rb_reg_match_post, backref)
        }
        SpecialBackrefSymbol::LastGroup => {
            asm_ccall!(asm, rb_reg_match_last, backref)
        }
    }
}

fn gen_getspecial_number(asm: &mut Assembler, nth: u64, state: &FrameState) -> Opnd {
    // rb_backref_get reaches rb_vm_svar_lep, which calls CFP_PC/CFP_ISEQ on the
    // current frame, so the PC must be saved before the call.
    gen_prepare_leaf_call_with_gc(asm, state);

    // Fetch the N-th match from the last backref based on type shifted by 1
    let backref = asm_ccall!(asm, rb_backref_get,);

    asm_ccall!(asm, rb_reg_nth_match, Opnd::Imm((nth >> 1).try_into().unwrap()), backref)
}

fn gen_check_interrupts(jit: &mut JITState, asm: &mut Assembler, function: &Function, state: &FrameState) {
    // Check for interrupts
    // see RUBY_VM_CHECK_INTS(ec) macro
    asm_comment!(asm, "RUBY_VM_CHECK_INTS(ec)");
    // Not checking interrupt_mask since it's zero outside finalize_deferred_heap_pages,
    // signal_exec, or rb_postponed_job_flush.
    let interrupt_flag = asm.load(Opnd::mem(32, EC, RUBY_OFFSET_EC_INTERRUPT_FLAG));
    asm.test(interrupt_flag, interrupt_flag);
    asm.jnz(side_exit(jit, function, state, SideExitReason::Interrupt));
}

fn gen_hash_dup(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    val_id: InsnId,
    val: Opnd,
    state: &FrameState,
) -> Opnd {
    if let Some(src) = function.type_of(val_id).ruby_object() {
        let mut alloc_size: usize = 0;
        let mut flags = VALUE(0);
        let mut ifnone = VALUE(0);
        let mut bound: c_long = 0;
        if unsafe { rb_zjit_hash_dup_can_fastpath(src, &mut alloc_size, &mut flags, &mut ifnone, &mut bound) } {
            let klass = unsafe { rb_cHash };

            let src_ptr = src.as_usize() as *const u8;
            let hint_word = unsafe { (src_ptr.add(RUBY_OFFSET_RHASH_AR_HINT as usize) as *const u64).read() };
            let pairs_base = unsafe { src_ptr.add(RUBY_OFFSET_RHASH_AR_PAIRS as usize) as *const VALUE };

            return gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, flags.into(), klass,
                |asm, obj| {
                    asm.store(Opnd::mem(VALUE_BITS, obj, RUBY_OFFSET_RHASH_IFNONE), Opnd::Value(ifnone));
                    asm.store(Opnd::mem(VALUE_BITS, obj, RUBY_OFFSET_RHASH_AR_HINT), Opnd::UImm(hint_word));
                    for i in 0..bound {
                        let pair = unsafe { pairs_base.add(2 * (i as usize)) };
                        let (key, value) = unsafe { (pair.read(), pair.add(1).read()) };
                        let offset = RUBY_OFFSET_RHASH_AR_PAIRS + (i as i32) * 2 * SIZEOF_VALUE_I32;
                        asm.store(Opnd::mem(VALUE_BITS, obj, offset), Opnd::Value(key));
                        asm.store(Opnd::mem(VALUE_BITS, obj, offset + SIZEOF_VALUE_I32), Opnd::Value(value));
                    }
                },
                |asm| {
                    gen_prepare_leaf_call_with_gc(asm, state);
                    asm_ccall!(asm, rb_hash_resurrect, val)
                });
        }
    }

    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_hash_resurrect, val)
}

fn gen_hash_aref(jit: &mut JITState, asm: &mut Assembler, function: &Function, hash: Opnd, key: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_hash_aref, hash, key)
}

fn gen_hash_aset(jit: &mut JITState, asm: &mut Assembler, function: &Function, hash: Opnd, key: Opnd, val: Opnd, state: &FrameState) {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_hash_aset, hash, key, val);
}

fn gen_array_push(asm: &mut Assembler, array: Opnd, val: Opnd, state: &FrameState) {
    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_ary_push, array, val);
}

fn gen_to_new_array(jit: &mut JITState, asm: &mut Assembler, function: &Function, val: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_vm_splat_array, Opnd::Value(Qtrue), val)
}

fn gen_to_array(jit: &mut JITState, asm: &mut Assembler, function: &Function, val: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_vm_splat_array, Opnd::Value(Qfalse), val)
}

fn gen_defined_ivar(asm: &mut Assembler, self_val: Opnd, id: ID, pushval: VALUE) -> Opnd {
    asm_ccall!(asm, rb_zjit_defined_ivar, self_val, id.0.into(), Opnd::Value(pushval))
}

fn gen_checkmatch(jit: &JITState, asm: &mut Assembler, function: &Function, target: Opnd, pattern: Opnd, flag: u32, state: &FrameState) -> Opnd {
    // rb_vm_check_match is not leaf unless flag is VM_CHECKMATCH_TYPE_WHEN.
    // See also: leafness_of_checkmatch() and check_match()
    if flag != VM_CHECKMATCH_TYPE_WHEN {
        gen_prepare_non_leaf_call(jit, asm, function, state);
    }

    unsafe extern "C" {
        fn rb_vm_check_match(ec: EcPtr, target: VALUE, pattern: VALUE, flag: u32) -> VALUE;
    }

    asm_ccall!(asm, rb_vm_check_match, EC, target, pattern, flag.into())
}

fn gen_array_extend(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, right: Opnd, state: &FrameState) {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_ary_concat, left, right);
}

fn gen_load_pc(asm: &mut Assembler) -> Opnd {
    asm.load(Opnd::mem(64, CFP, RUBY_OFFSET_CFP_PC))
}

fn gen_load_ec() -> Opnd {
    EC
}

fn gen_load_sp() -> Opnd {
    SP
}

fn gen_load_self(asm: &mut Assembler) -> Opnd {
    asm.load(Opnd::mem(64, CFP, RUBY_OFFSET_CFP_SELF))
}

fn gen_load_field(asm: &mut Assembler, recv: Opnd, id: FieldName, offset: i32, num_bits: u8) -> Opnd {
    gen_incr_counter(asm, Counter::load_field_count);
    asm_comment!(asm, "Load field id={id} offset={offset}");
    let recv = asm.load_mem(recv);
    asm.load(Opnd::mem(num_bits, recv, offset))
}

fn gen_store_field(asm: &mut Assembler, recv: Opnd, id: FieldName, offset: i32, val: Opnd, num_bits: u8) {
    gen_incr_counter(asm, Counter::store_field_count);
    asm_comment!(asm, "Store field id={id} offset={offset}");
    let recv = asm.load_mem(recv);
    asm.store(Opnd::mem(num_bits, recv, offset), val);
}

fn gen_write_barrier(jit: &mut JITState, asm: &mut Assembler, recv: Opnd, val: Opnd, val_type: Type) {
    // See RB_OBJ_WRITE/rb_obj_write: it's just assignment and rb_obj_written().
    // rb_obj_written() does: if (!RB_SPECIAL_CONST_P(val)) { rb_gc_writebarrier(recv, val); }
    if !val_type.is_immediate() {
        asm_comment!(asm, "Write barrier");
        let recv = asm.load_mem(recv);

        // Create a result block that all paths converge to
        let hir_block_id = asm.current_block().hir_block_id;
        let rpo_idx = asm.current_block().rpo_index;
        let result_block = asm.new_block(hir_block_id, false, rpo_idx);
        let result_edge = Target::Block(Box::new(BranchEdge { target: result_block, args: vec![] }));

        // If non-false immediate, don't fire write barrier
        asm.test(val, Opnd::UImm(RUBY_IMMEDIATE_MASK as u64));
        asm.jnz(result_edge.clone());

        // If false, don't fire write barrier
        asm.cmp(val, Qfalse.into());
        asm.je(result_edge.clone());

        unsafe extern "C" {
            fn rb_gc_zjit_writebarrier_required_offset() -> i32;
        }
        // The barrier is a no-op when the receiver is young (not RUBY_FL_PROMOTED),
        // not RUBY_FL_SHAREABLE, and the current Ractor's objspace is not
        // incremental-marking; see rb_gc_impl_writebarrier. A negative offset
        // means the GC has no such fast path. The word is per-objspace: compiled
        // code is shared across Ractors, so find the objspace through EC.
        let wb_offset = unsafe { rb_gc_zjit_writebarrier_required_offset() };
        if wb_offset >= 0 {
            let flags = asm.load(Opnd::mem(64, recv, RUBY_OFFSET_RBASIC_FLAGS));
            let old_or_shareable = asm.and(flags, Opnd::UImm((RUBY_FL_PROMOTED | RUBY_FL_SHAREABLE) as u64));
            let thread = asm.load(Opnd::mem(64, EC, RUBY_OFFSET_EC_THREAD_PTR));
            let ractor = asm.load(Opnd::mem(64, thread, RUBY_OFFSET_THREAD_RACTOR as i32));
            let objspace = asm.load(Opnd::mem(64, ractor, unsafe { rb_zjit_runtime_offsets.ractor_objspace }));
            let marking = asm.load(Opnd::mem(8, objspace, wb_offset));
            let marking = marking.with_num_bits(64);
            let marking = asm.and(marking, 0xFF.into());
            let needs_wb = asm.or(old_or_shareable, marking);
            asm.test(needs_wb, needs_wb);
            asm.jz(result_edge.clone());
        }

        // Heap object; fire the write barrier
        asm_ccall!(asm, rb_gc_writebarrier, recv, val);
        asm.jmp(result_edge);

        // Join block
        asm.set_current_block(result_block);
    }
}

/// Compile a constant
fn gen_const_value(val: VALUE) -> Opnd {
    // Just propagate the constant value and generate nothing
    Opnd::Value(val)
}

/// Compile Const::CPtr
fn gen_const_cptr(val: *const u8) -> Opnd {
    Opnd::const_ptr(val)
}

fn gen_const_long(val: i64) -> Opnd {
    Opnd::Imm(val)
}

fn gen_const_uint16(val: u16) -> Opnd {
    Opnd::UImm(val as u64)
}

fn gen_const_uint32(val: u32) -> Opnd {
    Opnd::UImm(val as u64)
}

fn gen_const_attr_index_t(val: attr_index_t) -> Opnd {
    Opnd::UImm(val as u64)
}

fn gen_trace_fallback(asm: &mut Assembler, reason: &str) {
    if !get_option!(trace_fallbacks) {
        return;
    }
    let reason_cstr = std::ffi::CString::new(reason.to_string())
        .unwrap_or_else(|_| std::ffi::CString::new("unknown").unwrap());
    let reason_ptr = reason_cstr.into_raw() as *const u8;
    use crate::state::rb_zjit_record_fallback_stack;
    asm_ccall!(asm, rb_zjit_record_fallback_stack, Opnd::const_ptr(reason_ptr));
}

fn gen_trace_send_fallback(asm: &mut Assembler, reason: &SendFallbackReason) {
    if !get_option!(trace_fallbacks) {
        return;
    }
    gen_trace_fallback(asm, &format!("{reason}"));
}

/// Compile a dynamic dispatch with block
fn gen_send(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cd: *const rb_call_data,
    blockiseq: IseqPtr,
    state: &FrameState,
    reason: SendFallbackReason,
) -> Opnd {
    gen_incr_send_fallback_counter(asm, reason);
    gen_trace_send_fallback(asm, &reason);

    gen_prepare_fallback_call(jit, asm, function, state);
    asm_comment!(asm, "call #{} with dynamic dispatch", ruby_call_method_name(cd));
    unsafe extern "C" {
        fn rb_vm_send(ec: EcPtr, cfp: CfpPtr, cd: VALUE, blockiseq: IseqPtr) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_send,
        EC, CFP, Opnd::const_ptr(cd), VALUE::from(blockiseq).into()
    )
}

/// Compile a dynamic dispatch with `...`
fn gen_send_forward(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cd: *const rb_call_data,
    blockiseq: IseqPtr,
    state: &FrameState,
    reason: SendFallbackReason,
) -> Opnd {
    gen_incr_send_fallback_counter(asm, reason);
    gen_trace_send_fallback(asm, &reason);

    gen_prepare_fallback_call(jit, asm, function, state);

    asm_comment!(asm, "call #{} with dynamic dispatch", ruby_call_method_name(cd));
    unsafe extern "C" {
        fn rb_vm_sendforward(ec: EcPtr, cfp: CfpPtr, cd: VALUE, blockiseq: IseqPtr) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_sendforward,
        EC, CFP, Opnd::const_ptr(cd), VALUE::from(blockiseq).into()
    )
}

/// Compile a dynamic dispatch without block
fn gen_send_without_block(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cd: *const rb_call_data,
    state: &FrameState,
    reason: SendFallbackReason,
) -> Opnd {
    gen_incr_send_fallback_counter(asm, reason);
    gen_trace_send_fallback(asm, &reason);

    gen_prepare_fallback_call(jit, asm, function, state);
    asm_comment!(asm, "call #{} with dynamic dispatch", ruby_call_method_name(cd));
    unsafe extern "C" {
        fn rb_vm_opt_send_without_block(ec: EcPtr, cfp: CfpPtr, cd: VALUE) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_opt_send_without_block,
        EC, CFP, Opnd::const_ptr(cd)
    )
}

/// Push an interpreter frame for an inlined callee. This is the same as the frame push
/// portion of gen_send_iseq_direct, but without the native call to the callee. Control
/// falls through to the next instruction (the inlined callee body).
fn gen_push_inline_frame(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cme: *const rb_callable_method_entry_t,
    iseq: IseqPtr,
    recv: Opnd,
    num_args: u16,
    state: &FrameState,
    exit_state: &FrameState,
    block: Option<backend::BlockHandler>,
    captured: Option<Opnd>,
) {
    let local_size = unsafe { get_iseq_body_local_table_size(iseq) }.to_usize();
    let stack_growth = state.stack_size() + local_size + unsafe { get_iseq_body_stack_max(iseq) }.to_usize();
    gen_stack_overflow_check(jit, asm, function, exit_state, stack_growth);

    // Save cfp->pc and cfp->sp for the caller frame.
    // Cannot use gen_prepare_non_leaf_call because we need special SP math.
    // An inlined block has no receiver on the stack.
    let stack_size = state.stack().len() - num_args.to_usize() - usize::from(captured.is_none());
    gen_write_jit_frame(asm, state);
    gen_save_sp(asm, stack_size);

    let block_handler = block.map(|bh| gen_block_handler_opnd(asm, bh));

    let callee_is_bmethod = !cme.is_null() && VM_METHOD_TYPE_BMETHOD == unsafe { get_cme_def_type(cme) };

    let (frame_type, specval) = if let Some(captured) = captured {
        // An inlined block, like vm_invoke_iseq_block_with_cref(): specval = VM_GUARDED_PREV_EP(captured->ep)
        let captured_ep = asm.load(Opnd::mem(64, captured, SIZEOF_VALUE_I32)); // captured->ep
        (VM_FRAME_MAGIC_BLOCK, asm.or(captured_ep, Opnd::Imm(0x1)))
    } else if callee_is_bmethod {
        // Extract EP from the Proc instance
        let procv = unsafe { rb_get_def_bmethod_proc((*cme).def) };
        let proc = unsafe { rb_jit_get_proc_ptr(procv) };
        let proc_block = unsafe { (*proc).block.as_ref() };
        let capture = unsafe { proc_block.as_.captured.as_ref() };
        let bmethod_frame_type = VM_FRAME_MAGIC_BLOCK | VM_FRAME_FLAG_BMETHOD | VM_FRAME_FLAG_LAMBDA;
        // Tag the captured EP like VM_GUARDED_PREV_EP() in vm_call_iseq_bmethod()
        let bmethod_specval = (capture.ep.addr() | 1).into();
        (bmethod_frame_type, bmethod_specval)
    } else {
        let specval = block_handler.unwrap_or_else(|| VM_BLOCK_HANDLER_NONE.into());
        (VM_FRAME_MAGIC_METHOD | VM_ENV_FLAG_LOCAL, specval)
    };

    gen_push_frame(asm, num_args.to_usize(), state, ControlFrame {
        recv,
        iseq: Some(iseq),
        cme,
        frame_type,
        specval,
        write_block_code: iseq_may_write_block_code(iseq),
        forwarded_argc: None, // `can_inline` rejects forwardable callees
    });

    // Publish the inlined callee's entry JITFrame before the inlined body runs.
    // Frame walking functions such as rb_profile_frames can inspect the new
    // CFP between this frame push and the first inlined gen_write_jit_frame, so
    // cfp->jit_return must already reference a valid JITFrame slot. Leaving it
    // stale or uninitialized is unsafe because CFP_ZJIT_FRAME has no independent
    // way to tell whether it points at a valid JITFrame slot.
    //
    // We install a pre-baked JITFrame for the callee's entry by writing its address into
    // the callee's own JITFrame slot and pointing the callee's cfp->jit_return at that
    // slot, matching the protocol established by gen_entry_point + gen_write_jit_frame.
    // The callee runs one level deeper than the caller, so it uses the slot for
    // `state.depth + 1` (state is the caller's FrameState). Giving each inlining depth a
    // distinct slot keeps the caller's and callee's cfp->jit_return from aliasing the same
    // native stack location, which would otherwise make rb_zjit_materialize_frames copy
    // one frame's PC/ISEQ into every aliased CFP on the chain. CFP_ZJIT_FRAME in zjit.h
    // reads the JITFrame via ((VALUE *)cfp->jit_return)[-1], so the field must be the
    // slot's address, not the JITFrame pointer itself. Once the inlined body runs its
    // first gen_write_jit_frame, that call overwrites the same slot with a JITFrame
    // carrying the current PC, just as the non-inlined path does.
    //
    // cfp->sp is left stale at frame push, matching the non-inlined gen_push_frame, which
    // also skips the cfp->sp write for ISEQ frames. The first gen_save_sp call inside the
    // inlined body (reached via gen_prepare_call_with_gc or gen_prepare_leaf_call_with_gc
    // before any GC-triggering operation) installs the correct value. Side-exits write
    // cfp->sp themselves via compile_exit_save_state in lir.rs before returning Qundef.
    fn cfp_opnd(offset: i32) -> Opnd {
        Opnd::mem(64, CFP, offset - (RUBY_SIZEOF_CONTROL_FRAME as i32))
    }
    let callee_depth = state.depth + 1;
    let callee_entry_pc = unsafe { rb_iseq_pc_at_idx(iseq, 0) };
    let callee_entry_frame = JITFrame::new_iseq(callee_entry_pc, iseq);
    asm_comment!(asm, "install entry JITFrame for inlined callee");
    asm.mov(Opnd::mem(64, NATIVE_BASE_PTR, jit_frame_slot_offset(callee_depth)), Opnd::const_ptr(callee_entry_frame));
    let callee_jit_return = cfp_jit_return_for_depth(asm, callee_depth);
    asm.mov(cfp_opnd(RUBY_OFFSET_CFP_JIT_RETURN), callee_jit_return);

    // The callee's hidden `kw_bits` local does not need a runtime store here:
    // SendDirect passes it as a constant argument. On a side exit out of
    // the inlined body, FrameState materialization writes the local back to
    // the callee frame.

    let sp_offset = (state.stack().len() + local_size - num_args.to_usize() + VM_ENV_DATA_SIZE.to_usize()) * SIZEOF_VALUE;
    asm_comment!(asm, "switch to inlined callee SP");
    let new_sp = asm.add(SP, sp_offset.into());
    asm.mov(SP, new_sp);

    asm_comment!(asm, "switch to inlined callee CFP");
    let new_cfp = asm.sub(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, new_cfp);
    asm.store(Opnd::mem(64, EC, RUBY_OFFSET_EC_CFP), CFP);
}

/// Pop the interpreter frame for an inlined callee, restoring the caller's SP and CFP.
fn gen_pop_inline_frame(
    asm: &mut Assembler,
    iseq: IseqPtr,
    argc: usize,
    state: &FrameState,
) {
    let local_size = unsafe { get_iseq_body_local_table_size(iseq) }.to_usize();
    let sp_offset = (state.stack().len() + local_size - argc + VM_ENV_DATA_SIZE.to_usize()) * SIZEOF_VALUE;

    asm_comment!(asm, "restore caller SP after inline");
    let caller_sp = asm.sub(SP, sp_offset.into());
    asm.mov(SP, caller_sp);

    asm_comment!(asm, "restore caller CFP after inline");
    let caller_cfp = asm.add(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, caller_cfp);
    asm.store(Opnd::mem(64, EC, RUBY_OFFSET_EC_CFP), CFP);
}

/// Compile a direct call to an ISEQ method.
/// If `block_handler` is provided, it's used as the specval for the new frame (for forwarding blocks).
/// Otherwise, `VM_BLOCK_HANDLER_NONE` is used.
fn gen_send_iseq_direct(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cd: *const rb_call_data,
    cme: *const rb_callable_method_entry_t,
    iseq: IseqPtr,
    recv: Opnd,
    args: Vec<Opnd>,
    jit_entry_idx: u16,
    state: &FrameState,
    exit_state: &FrameState,
    block: Option<backend::BlockHandler>,
) -> Opnd {
    gen_incr_counter(asm, Counter::iseq_optimized_send_count);

    // The ISEQ of `def foo(...)` takes only 1 parameter for the forwarded callinfo, but the callee
    // frame's local_size is increased by the callinfo's argc (see vm_call_iseq_forwardable()) to
    // keep the caller's arguments as part of the callee's extra locals.
    let forwarding = unsafe { rb_get_iseq_flags_forwardable(iseq) };
    let forwarded_argc = if forwarding { args.len() } else { 0 };
    // Bake the callinfo as a GC offset since a non-packed (`vm_ci_packed_p`) callinfo is a movable imemo_callinfo.
    let forwarded_ci = Opnd::Value(unsafe { (*cd).ci }.into());
    let local_size = unsafe { get_iseq_body_local_table_size(iseq) }.to_usize() + forwarded_argc;
    let stack_growth = state.stack_size() + local_size + unsafe { get_iseq_body_stack_max(iseq) }.to_usize();
    gen_stack_overflow_check(jit, asm, function, exit_state, stack_growth);

    // Save cfp->pc and cfp->sp for the caller frame
    // Can't use gen_prepare_non_leaf_call because we need special SP math.
    let stack_size = state.stack().len() - args.len() - 1; // -1 for receiver
    let stack_map = build_stack_map(jit, function, &state.with_stack_size(stack_size));
    let jit_frame = gen_write_jit_frame(asm, state);
    gen_save_sp(asm, stack_size);

    asm.stack_map_at_jit_call(stack_map, jit_frame, state.depth);

    let block_handler = block.map(|bh| gen_block_handler_opnd(asm, bh));

    let callee_is_bmethod = VM_METHOD_TYPE_BMETHOD == unsafe { get_cme_def_type(cme) };

    let (frame_type, specval) = if callee_is_bmethod {
        // Extract EP from the Proc instance
        let procv = unsafe { rb_get_def_bmethod_proc((*cme).def) };
        let proc = unsafe { rb_jit_get_proc_ptr(procv) };
        let proc_block = unsafe { (*proc).block.as_ref() };
        let capture = unsafe { proc_block.as_.captured.as_ref() };
        let bmethod_frame_type = VM_FRAME_MAGIC_BLOCK | VM_FRAME_FLAG_BMETHOD | VM_FRAME_FLAG_LAMBDA;
        // Tag the captured EP like VM_GUARDED_PREV_EP() in vm_call_iseq_bmethod()
        let bmethod_specval = (capture.ep.addr() | 1).into();
        (bmethod_frame_type, bmethod_specval)
    } else {
        let specval = block_handler.unwrap_or_else(|| VM_BLOCK_HANDLER_NONE.into());
        (VM_FRAME_MAGIC_METHOD | VM_ENV_FLAG_LOCAL, specval)
    };

    // Set up the new frame
    // TODO: Lazily materialize caller frames on side exits or when needed
    gen_push_frame(asm, args.len(), state, ControlFrame {
        recv,
        iseq: Some(iseq),
        cme,
        frame_type,
        specval,
        write_block_code: iseq_may_write_block_code(iseq),
        forwarded_argc: Some(forwarded_argc),
    });

    // A forwardable callee reads its arguments out of the VM stack using memcpy on rb_vm_sendforward
    // (see vm_adjust_stack_forwarding()), so we write these stack slots before the call. The callinfo
    // goes into the `...` local, which sits directly above them.
    if forwarding {
        asm_comment!(asm, "copy forwarded arguments to callee frame");
        let locals_base = state.stack().len() - args.len();
        for (idx, &arg) in args.iter().enumerate() {
            asm.store(Opnd::mem(64, SP, ((locals_base + idx) * SIZEOF_VALUE) as i32), arg);
        }
        // The `...` local on top of the above argument is a method parameter of the callee, so
        // the callee will spill the callinfo passed as part of `c_args` into the `...` local.
    }

    asm_comment!(asm, "switch to new SP register");
    let sp_offset = (state.stack().len() + local_size - args.len() + VM_ENV_DATA_SIZE.to_usize()) * SIZEOF_VALUE;
    let new_sp = asm.add(SP, sp_offset.into());
    asm.mov(SP, new_sp);

    asm_comment!(asm, "switch to new CFP");
    let new_cfp = asm.sub(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, new_cfp); // will be published at `ec->cfp` after callee's entrypoint

    let params = unsafe { iseq.params() };

    // For &block, the JIT entrypoint expects the block_handler as an argument
    // This HIR param is not actually used, things read from specval from the VM frame today.
    // TODO: Remove unused param from HIR, or pass specval through c_args.
    // See https://github.com/ruby/ruby/pull/15911#discussion_r2710544982
    let needs_block = params.flags.has_block();

    // Set up arguments
    let mut c_args = Vec::with_capacity({
        // This is a heuristic to avoid re-allocation, not necessary for correctness
        1 /* recv */ + args.len() + if needs_block { 1 } else { 0 }
    });
    c_args.push(recv);
    if forwarding {
        // The JIT entry of a forwardable ISEQ takes exactly one parameter, the `...` local.
        // The forwarded arguments were written to the VM stack slots above.
        c_args.push(forwarded_ci);
    } else {
        c_args.extend(&args);
    }
    if needs_block {
        if callee_is_bmethod {
            // For bmethods, specval is the captured EP, not the block handler.
            // The block param needs nil (no block) or a Proc value.
            assert!(block_handler.is_none(), "at the moment, HIR builder never emits a direct send for a to-bmethod send-with-literal-block");
            c_args.push(Qnil.into());
        } else {
            c_args.push(specval);
        }
    }

    // Make a method call. The target address will be rewritten once compiled.
    let call_argc = if forwarding { 1 } else { args.len() };
    let iseq_call = IseqCall::new(iseq, jit_entry_idx, call_argc.try_into().expect("checked in HIR"));
    jit.iseq_calls.push(iseq_call.clone());
    let ret = gen_iseq_call(asm, &iseq_call, c_args);

    // If a callee side-exits, i.e. returns Qundef, propagate the return value to the caller.
    // The caller will side-exit the callee into the interpreter.
    // TODO: Let side exit code pop all JIT frames to optimize away this cmp + je.
    asm_comment!(asm, "side-exit if callee side-exits");
    asm.cmp(ret, Qundef.into());
    // Restore the C stack pointer on exit
    asm.je(Target::ExitRet);

    asm_comment!(asm, "restore SP and CFP for the caller");
    let new_sp = asm.sub(SP, sp_offset.into());
    asm.mov(SP, new_sp);
    // The callee popped its frame
    let caller_cfp = asm.add(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, caller_cfp);

    ret
}

/// Compile for invokeblock
fn gen_invokeblock(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cd: *const rb_call_data,
    state: &FrameState,
    reason: SendFallbackReason,
) -> Opnd {
    gen_incr_send_fallback_counter(asm, reason);
    gen_trace_send_fallback(asm, &reason);

    gen_prepare_fallback_call(jit, asm, function, state);

    asm_comment!(asm, "call invokeblock");
    unsafe extern "C" {
        fn rb_vm_invokeblock(ec: EcPtr, cfp: CfpPtr, cd: VALUE) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_invokeblock,
        EC, CFP, Opnd::const_ptr(cd)
    )
}

/// Compile invokeblock for IFUNC block handlers.
/// Calls rb_vm_yield_with_cfunc directly.
fn gen_invokeblock_ifunc(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cd: *const rb_call_data,
    block_handler: Opnd,
    args: Vec<Opnd>,
    state: &FrameState,
) -> Opnd {
    let _ = cd; // cd is not needed for the direct call

    gen_prepare_fallback_call(jit, asm, function, state);

    // Push args to memory so we can pass argv pointer
    let argv_ptr = gen_push_opnds(asm, &args);

    // Untag the block handler to get the captured block pointer
    // captured = block_handler & ~0x3
    asm_comment!(asm, "untag block handler to get captured block");
    let captured = asm.and(block_handler, Opnd::Imm(!0x3i64));

    asm_comment!(asm, "call rb_vm_yield_with_cfunc");
    unsafe extern "C" {
        fn rb_vm_yield_with_cfunc(
            ec: EcPtr,
            captured: VALUE,
            argc: i32,
            argv: *const VALUE,
        ) -> VALUE;
    }
    asm_ccall!(asm, rb_vm_yield_with_cfunc, EC, captured, (args.len() as i64).into(), argv_ptr)
}

fn gen_invokeproc(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    recv: Opnd,
    args: Vec<Opnd>,
    state: &FrameState,
) -> Opnd {
    gen_prepare_fallback_call(jit, asm, function, state);

    asm_comment!(asm, "call invokeproc");

    let argv_ptr = gen_push_opnds(asm, &args);
    asm_ccall!(
        asm,
        rb_optimized_call,
        recv,
        EC,
        args.len().into(),
        argv_ptr,
        Opnd::Imm(0), // kw_splat
        VM_BLOCK_HANDLER_NONE.into()
    )
}

/// Compile `yield`. Inlines the block ISEQ frame like `invokeblock` instead of calling vm_yield.
/// The block handler is read from the enclosing frame's LEP (`level` hops up), guarded to be the
/// comptime-known ISEQ block, and its frame is pushed here before jumping to the block's JIT entry.
/// On a guard miss, side-exit and recompile. The HIR gate ensures the block is simple + lead-only
/// + non-throwing.
fn gen_invoke_block_iseq_direct(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    block_iseq: IseqPtr,
    captured: Opnd,
    args: Vec<Opnd>,
    state: &FrameState,
) -> Opnd {
    gen_incr_counter(asm, Counter::block_iseq_direct_optimized_send_count);

    let local_size = unsafe { get_iseq_body_local_table_size(block_iseq) }.to_usize();
    let stack_growth = state.stack_size() + local_size + unsafe { get_iseq_body_stack_max(block_iseq) }.to_usize();
    gen_stack_overflow_check(jit, asm, function, state, stack_growth);

    // `captured` is the guarded `struct rb_captured_block *` (block handler with the ISEQ tag
    // masked off). The HIR builder loaded it from the LEP and guarded the tag + iseq identity.
    // TODO: During inlining, captured->self can be known. It should be put into HIR.
    let captured_self = asm.load(Opnd::mem(64, captured, 0)); // captured->self
    // TODO: During inlining, captured->ep can sometimes also be known.
    let captured_ep = asm.load(Opnd::mem(64, captured, SIZEOF_VALUE_I32)); // captured->ep
    // specval = VM_GUARDED_PREV_EP(captured->ep) = captured->ep | 0x01
    let specval = asm.or(captured_ep, Opnd::Imm(0x1));

    let stack_size = state.stack().len() - args.len();
    let stack_map = build_stack_map(jit, function, &state.with_stack_size(stack_size));
    let jit_frame = gen_write_jit_frame(asm, state);
    gen_save_sp(asm, stack_size);

    asm.stack_map_at_jit_call(stack_map, jit_frame, state.depth);

    gen_push_frame(asm, args.len(), state, ControlFrame {
        recv: captured_self,
        iseq: Some(block_iseq),
        cme: std::ptr::null(),
        frame_type: VM_FRAME_MAGIC_BLOCK,
        specval,
        write_block_code: iseq_may_write_block_code(block_iseq),
        forwarded_argc: None, // `...` is not allowed in block arguments
    });

    asm_comment!(asm, "switch to new SP register");
    let sp_offset = (stack_size + local_size + VM_ENV_DATA_SIZE.to_usize()) * SIZEOF_VALUE;
    let new_sp = asm.add(SP, sp_offset.into());
    asm.mov(SP, new_sp);

    asm_comment!(asm, "switch to new CFP");
    let new_cfp = asm.sub(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, new_cfp); // will be published at `ec->cfp` after callee's entrypoint

    // JIT-to-JIT convention: self as c_args[0], then positional args. The block is
    // gated to simple + lead-only + exact arity, so there are no optionals/kw/block.
    let mut c_args = Vec::with_capacity(1 + args.len());
    c_args.push(captured_self);
    c_args.extend(&args);

    let iseq_call = IseqCall::new(block_iseq, 0, args.len().try_into().expect("checked in HIR"));
    jit.iseq_calls.push(iseq_call.clone());
    let ret = gen_iseq_call(asm, &iseq_call, c_args);

    // If the callee side-exits (returns Qundef), propagate to the caller.
    asm_comment!(asm, "side-exit if callee side-exits");
    asm.cmp(ret, Qundef.into());
    asm.je(Target::ExitRet);

    asm_comment!(asm, "restore SP and CFP for the caller");
    let new_sp = asm.sub(SP, sp_offset.into());
    asm.mov(SP, new_sp);
    // The callee popped its frame
    let caller_cfp = asm.add(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, caller_cfp);

    ret
}

/// Compile a dynamic dispatch for `super`
fn gen_invokesuper(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cd: *const rb_call_data,
    blockiseq: IseqPtr,
    state: &FrameState,
    reason: SendFallbackReason,
) -> Opnd {
    gen_incr_send_fallback_counter(asm, reason);
    gen_trace_send_fallback(asm, &reason);

    gen_prepare_fallback_call(jit, asm, function, state);
    asm_comment!(asm, "call super with dynamic dispatch");
    unsafe extern "C" {
        fn rb_vm_invokesuper(ec: EcPtr, cfp: CfpPtr, cd: VALUE, blockiseq: IseqPtr) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_invokesuper,
        EC, CFP, Opnd::const_ptr(cd), VALUE::from(blockiseq).into()
    )
}

/// Compile a dynamic dispatch for `super` with `...`
fn gen_invokesuperforward(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    cd: *const rb_call_data,
    blockiseq: IseqPtr,
    state: &FrameState,
    reason: SendFallbackReason,
) -> Opnd {
    gen_incr_send_fallback_counter(asm, reason);
    gen_trace_send_fallback(asm, &reason);

    gen_prepare_fallback_call(jit, asm, function, state);
    asm_comment!(asm, "call super with dynamic dispatch (forwarding)");
    unsafe extern "C" {
        fn rb_vm_invokesuperforward(ec: EcPtr, cfp: CfpPtr, cd: VALUE, blockiseq: IseqPtr) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_invokesuperforward,
        EC, CFP, Opnd::const_ptr(cd), VALUE::from(blockiseq).into()
    )
}

const STR_INLINE_STORE_MAX_BYTES: usize = 128;

/// Compile a string resurrection
fn gen_string_copy(jit: &mut JITState, asm: &mut Assembler, function: &Function, val_id: InsnId, recv: Opnd, chilled: bool, state: &FrameState) -> Opnd {
    // TODO: split rb_ec_str_resurrect into separate functions
    gen_prepare_leaf_call_with_gc(asm, state);

    let Some(src) = function.type_of(val_id).ruby_object() else {
        return asm_ccall!(asm, rb_ec_str_resurrect, EC, recv, (chilled as i64).into());
    };

    let slow_path = |asm: &mut Assembler| asm_ccall!(asm, rb_ec_str_resurrect, EC, Opnd::Value(src), (chilled as i64).into());

    let mut alloc_size: usize = 0;
    let mut flags: VALUE = VALUE(0);
    let mut len: c_long = 0;
    let mut byte_size: usize = 0;
    let has_fastpath = unsafe {
        rb_zjit_str_resurrect_fastpath(src, chilled, &mut alloc_size, &mut flags, &mut len, &mut byte_size)
    };
    if !has_fastpath {
        return slow_path(asm);
    }

    let full_flags = flags.as_u64();
    let klass = unsafe { rb_cString };

    // Because inline stores are 8 bytes, storing large embedded strings would
    // generate a large number of stores (!125 for a string in the 1024b size
    // pool). Here we choose an arbitrary threshold (128 bytes, or 16 stores),
    // above which we'll emit a C call to memcpy instead of multiple stores.
    if byte_size > STR_INLINE_STORE_MAX_BYTES {
        return gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, full_flags, klass,
            |asm, obj| {
                asm.store(Opnd::mem(VALUE_BITS, obj, RUBY_OFFSET_RSTRING_LEN), Opnd::Imm(len));
                let src_obj = asm.load(Opnd::Value(src));
                let src_ptr = asm.lea(Opnd::mem(64, src_obj, RUBY_OFFSET_RSTRING_AS_ARY));
                let dst_ptr = asm.lea(Opnd::mem(64, obj, RUBY_OFFSET_RSTRING_AS_ARY));
                asm.ccall(memcpy as *const u8, vec![dst_ptr, src_ptr, Opnd::UImm(byte_size as u64)]);
            },
            slow_path);
    }

    // Pre-process string data into 8 byte chunks and take care of padding
    // outside the loop, so we can keep the complexity out of the fast path
    // loop.
    let padded_size = byte_size.next_multiple_of(8);
    let Some(src_bytes) = (unsafe { src.as_rstring_byte_slice() }) else {
        return slow_path(asm);
    };
    debug_assert_eq!(src_bytes.len(), len as usize);
    let mut string_bytes = vec![0u8; padded_size];
    string_bytes[..src_bytes.len()].copy_from_slice(src_bytes);

    gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, full_flags, klass,
        |asm, obj| {
            asm.store(Opnd::mem(VALUE_BITS, obj, RUBY_OFFSET_RSTRING_LEN), Opnd::Imm(len));
            for (i, chunk) in string_bytes.chunks_exact(8).enumerate() {
                let word = u64::from_le_bytes(chunk.try_into().unwrap());
                let offset = RUBY_OFFSET_RSTRING_AS_ARY + (i as i32) * 8;
                asm.store(Opnd::mem(64, obj, offset), Opnd::UImm(word));
            }
        },
        slow_path)
}

unsafe extern "C" {
    fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void;
}

fn gen_string_equal(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm_ccall!(asm, rb_yarv_str_eql_internal, left, right)
}

/// Compile an array duplication instruction
fn gen_array_dup(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    val_id: InsnId,
    val: Opnd,
    state: &FrameState,
) -> Opnd {
    // duparray resurrects a frozen literal array baked into the ISEQ, so its elements are known
    // here. When the resurrected copy would be embedded, bump-allocate it inline and store the
    // elements directly; the fresh object is young and white, so those writes need no write
    // barrier (elements may be heap objects).
    if let Some(src) = function.type_of(val_id).ruby_object() {
        let mut alloc_size: usize = 0;
        let mut flags = VALUE(0);
        let mut len: std::os::raw::c_long = 0;
        if unsafe { rb_zjit_array_dup_can_fastpath(src, &mut alloc_size, &mut flags, &mut len) } {
            let klass = unsafe { rb_cArray };
            return gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, flags.into(), klass, |asm, obj| {
                for i in 0..len {
                    let elem = unsafe { rb_ary_entry(src, i) };
                    let offset = RUBY_OFFSET_RARRAY_AS_ARY + (i as i32) * SIZEOF_VALUE_I32;
                    asm.store(Opnd::mem(VALUE_BITS, obj, offset), Opnd::Value(elem));
                }
            },
            |asm| {
                gen_prepare_leaf_call_with_gc(asm, state);
                asm_ccall!(asm, rb_ary_resurrect, val)
            });
        }
    }

    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_ary_resurrect, val)
}

/// Compile a new array instruction
fn gen_new_array(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    elements: Vec<Opnd>,
    state: &FrameState,
) -> Opnd {
    let num: c_long = elements.len().try_into().expect("Unable to fit length of elements into c_long");

    let mut alloc_size: usize = 0;
    let mut flags = VALUE(0);
    let mut argv = Opnd::UImm(0);
    // NOTE: we can't use gen_push_opnds in slow path because jit var can't be borrowed properly
    if elements.len() > 0 {
        argv = asm.alloc_stack(elements.len());
    }
    // When the new array would be embedded, bump-allocate it inline and initialize the elements
    // directly. The fresh object is young and white, so those writes need no write barriers.
    if unsafe { rb_zjit_array_new_can_fastpath(num, &mut alloc_size, &mut flags) } {
        let klass = unsafe { rb_cArray };
        return gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, flags.into(), klass,
            |asm, ary| {
                for (i, &elem) in elements.iter().enumerate() {
                    let offset = RUBY_OFFSET_RARRAY_AS_ARY + (i as i32) * SIZEOF_VALUE_I32;
                    asm.store(Opnd::mem(VALUE_BITS, ary, offset), elem);
                }
            },
            |asm| {
                gen_prepare_leaf_call_with_gc(asm, state);
                if elements.len() > 0 {
                    gen_write_operands(asm, &elements, argv);
                }
                asm_ccall!(asm, rb_ec_ary_new_from_values, EC, num.into(), argv)
            });
    }

    gen_prepare_leaf_call_with_gc(asm, state);
    if elements.len() > 0 {
        gen_write_operands(asm, &elements, argv);
    }
    asm_ccall!(asm, rb_ec_ary_new_from_values, EC, num.into(), argv)
}

/// Adjust potentially-negative index by the given length, returning the adjusted index. If still negative,
/// return a negative number, which indicates the index is still out-of-bounds.
fn gen_adjust_bounds(asm: &mut Assembler, index: Opnd, length: Opnd) -> Opnd {
    let adjusted = asm.add(index, length);
    asm.test(index, index);
    asm.csel_l(adjusted, index)
}

/// Compile array access (`array[index]`)
fn gen_array_aref(
    asm: &mut Assembler,
    array: Opnd,
    index: Opnd,
) -> Opnd {
    let unboxed_idx = asm.load_mem(index);
    let array = asm.load_mem(array);
    let array_ptr = gen_array_ptr(asm, array);
    let elem_offset = asm.lshift(unboxed_idx, Opnd::UImm(SIZEOF_VALUE.trailing_zeros() as u64));
    let elem_ptr = asm.add(array_ptr, elem_offset);
    asm.load(Opnd::mem(VALUE_BITS, elem_ptr, 0))
}

/// Compile checked array access (`array[index]`). If index is out-of-bounds, return `nil`.
fn gen_array_aref_checked(
    jit: &mut JITState,
    asm: &mut Assembler,
    array: Opnd,
    index: Opnd,
    length: Opnd,
) -> Opnd {
    let hir_block_id = asm.current_block().hir_block_id;
    let rpo_idx = asm.current_block().rpo_index;
    let in_bounds_block = asm.new_block(hir_block_id, false, rpo_idx);
    let result_block = asm.new_block(hir_block_id, false, rpo_idx);
    let in_bounds_edge = Target::Block(Box::new(BranchEdge {
        target: in_bounds_block,
        args: vec![],
    }));
    let result_edge = |value| Target::Block(Box::new(BranchEdge {
        target: result_block,
        args: vec![value],
    }));

    let unboxed_idx = asm.load_mem(index);
    let length = asm.load_mem(length);
    // An unsigned comparison also treats negative indices as out of bounds.
    asm.cmp(unboxed_idx, length);
    asm.jb(in_bounds_edge);
    asm.jmp(result_edge(Qnil.into()));

    asm.set_current_block(in_bounds_block);
    let array = asm.load_mem(array);
    let array_ptr = gen_array_ptr(asm, array);
    // Multiply the index by the size of a VALUE.
    let elem_offset = asm.lshift(unboxed_idx, Opnd::UImm(SIZEOF_VALUE.trailing_zeros() as u64));
    let elem_ptr = asm.add(array_ptr, elem_offset);
    let value = asm.load(Opnd::mem(VALUE_BITS, elem_ptr, 0));
    asm.jmp(result_edge(value));

    asm.set_current_block(result_block);
    let result = asm.new_block_param(VALUE_BITS);
    result
}

fn gen_array_aset(
    asm: &mut Assembler,
    array: Opnd,
    index: Opnd,
    val: Opnd,
) {
    let unboxed_idx = asm.load_mem(index);
    let array = asm.load_mem(array);
    let array_ptr = gen_array_ptr(asm, array);
    let elem_offset = asm.lshift(unboxed_idx, Opnd::UImm(SIZEOF_VALUE.trailing_zeros() as u64));
    let elem_ptr = asm.add(array_ptr, elem_offset);
    asm.store(Opnd::mem(VALUE_BITS, elem_ptr, 0), val);
}

fn gen_array_store(jit: &mut JITState, asm: &mut Assembler, function: &Function, array: Opnd, index: Opnd, val: Opnd, val_type: Type, state: &FrameState) {
    let hir_block_id = asm.current_block().hir_block_id;
    let rpo_idx = asm.current_block().rpo_index;
    let slow_block = asm.new_block(hir_block_id, false, rpo_idx);
    let result_block = asm.new_block(hir_block_id, false, rpo_idx);
    let slow_edge = || Target::Block(Box::new(BranchEdge { target: slow_block, args: vec![] }));
    let result_edge = || Target::Block(Box::new(BranchEdge { target: result_block, args: vec![] }));

    // Store in place if the array is neither frozen nor shared and 0 <= index < length.
    let array = asm.load_mem(array);
    let index = asm.load_mem(index);
    let flags = Opnd::mem(VALUE_BITS, array, RUBY_OFFSET_RBASIC_FLAGS);
    asm.test(flags, Opnd::UImm((RUBY_FL_FREEZE | RUBY_ELTS_SHARED) as u64));
    asm.jnz(slow_edge());
    let length = gen_array_length(asm, array);
    // An unsigned comparison also sends negative indices to the slow path.
    asm.cmp(length, index);
    asm.jbe(slow_edge());
    gen_array_aset(asm, array, index, val);
    gen_write_barrier(jit, asm, array, val, val_type);
    asm.jmp(result_edge());

    asm.set_current_block(slow_block);
    // rb_ary_store can raise (IndexError, FrozenError) and allocate when growing the array.
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_ary_store, array, index, val);
    asm.jmp(result_edge());

    asm.set_current_block(result_block);
}

fn gen_array_pop(asm: &mut Assembler, array: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_ary_pop, array)
}

fn gen_array_length(asm: &mut Assembler, array: Opnd) -> Opnd {
    let array = asm.load_mem(array);
    let flags = Opnd::mem(VALUE_BITS, array, RUBY_OFFSET_RBASIC_FLAGS);
    let embedded_len = asm.and(flags, (RARRAY_EMBED_LEN_MASK as u64).into());
    let embedded_len = asm.rshift(embedded_len, (RARRAY_EMBED_LEN_SHIFT as u64).into());
    // cmov between the embedded length and heap length depending on the embed flag
    asm.test(flags, (RARRAY_EMBED_FLAG as u64).into());
    let heap_len = Opnd::mem(c_long::BITS as u8, array, RUBY_OFFSET_RARRAY_AS_HEAP_LEN);
    asm.csel_nz(embedded_len, heap_len)
}

fn gen_array_ptr(asm: &mut Assembler, array: Opnd) -> Opnd {
    let flags = Opnd::mem(VALUE_BITS, array, RUBY_OFFSET_RBASIC_FLAGS);
    asm.test(flags, (RARRAY_EMBED_FLAG as u64).into());
    let heap_ptr = Opnd::mem(usize::BITS as u8, array, RUBY_OFFSET_RARRAY_AS_HEAP_PTR);
    let embedded_ptr = asm.lea(Opnd::mem(VALUE_BITS, array, RUBY_OFFSET_RARRAY_AS_ARY));
    asm.csel_nz(embedded_ptr, heap_ptr)
}

/// Compile opt_newarray_hash - create a hash from array elements
fn gen_opt_newarray_hash(
    jit: &JITState,
    asm: &mut Assembler,
    function: &Function,
    elements: Vec<Opnd>,
    state: &FrameState,
) -> Opnd {
    // `Array#hash` will hash the elements of the array.
    gen_prepare_fallback_call(jit, asm, function, state);

    let array_len: c_long = elements.len().try_into().expect("Unable to fit length of elements into c_long");

    // After gen_prepare_non_leaf_call, the elements are spilled to the Ruby stack.
    // Get a pointer to the first element on the Ruby stack.
    let stack_bottom = state.stack().len() - elements.len();
    let elements_ptr = asm.lea(Opnd::mem(64, SP, stack_bottom as i32 * SIZEOF_VALUE_I32));

    unsafe extern "C" {
        fn rb_vm_opt_newarray_hash(ec: EcPtr, array_len: u32, elts: *const VALUE) -> VALUE;
    }

    asm.ccall(
        rb_vm_opt_newarray_hash as *const u8,
        vec![EC, (array_len as u32).into(), elements_ptr],
    )
}

/// Compile ArrayMax - find the maximum element among array elements
fn gen_array_max(
    jit: &JITState,
    asm: &mut Assembler,
    function: &Function,
    elements: Vec<Opnd>,
    state: &FrameState,
) -> Opnd {
    gen_prepare_fallback_call(jit, asm, function, state);

    let array_len: u32 = elements.len().try_into().expect("Unable to fit length of elements into u32");

    // After gen_prepare_non_leaf_call, the elements are spilled to the Ruby stack.
    // Get a pointer to the first element on the Ruby stack.
    let stack_bottom = state.stack().len() - elements.len();
    let elements_ptr = asm.lea(Opnd::mem(VALUE_BITS, SP, stack_bottom as i32 * SIZEOF_VALUE_I32));

    unsafe extern "C" {
        fn rb_vm_opt_newarray_max(ec: EcPtr, num: u32, elts: *const VALUE) -> VALUE;
    }

    asm.ccall(
        rb_vm_opt_newarray_max as *const u8,
        vec![EC, array_len.into(), elements_ptr],
    )
}

/// Find the minimum element among array elements
fn gen_array_min(
    jit: &JITState,
    asm: &mut Assembler,
    function: &Function,
    elements: Vec<Opnd>,
    state: &FrameState,
) -> Opnd {
    gen_prepare_fallback_call(jit, asm, function, state);

    let array_len: u32 = elements.len().try_into().expect("Unable to fit length of elements into u32");

    // After gen_prepare_non_leaf_call, the elements are spilled to the Ruby stack.
    // Get a pointer to the first element on the Ruby stack.
    let stack_bottom = state.stack().len() - elements.len();
    let elements_ptr = asm.lea(Opnd::mem(VALUE_BITS, SP, stack_bottom as i32 * SIZEOF_VALUE_I32));

    unsafe extern "C" {
        fn rb_vm_opt_newarray_min(ec: EcPtr, num: u32, elts: *const VALUE) -> VALUE;
    }

    asm.ccall(
        rb_vm_opt_newarray_min as *const u8,
        vec![EC, array_len.into(), elements_ptr],
    )
}

fn gen_array_include(
    jit: &JITState,
    asm: &mut Assembler,
    function: &Function,
    elements: Vec<Opnd>,
    target: Opnd,
    state: &FrameState,
) -> Opnd {
    gen_prepare_fallback_call(jit, asm, function, state);

    let array_len: c_long = elements.len().try_into().expect("Unable to fit length of elements into c_long");

    // After gen_prepare_non_leaf_call, the elements are spilled to the Ruby stack.
    // The elements are at the bottom of the virtual stack, followed by the target.
    // Get a pointer to the first element on the Ruby stack.
    let stack_bottom = state.stack().len() - elements.len() - 1;
    let elements_ptr = asm.lea(Opnd::mem(64, SP, stack_bottom as i32 * SIZEOF_VALUE_I32));

    unsafe extern "C" {
        fn rb_vm_opt_newarray_include_p(ec: EcPtr, num: c_long, elts: *const VALUE, target: VALUE) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_opt_newarray_include_p,
        EC, array_len.into(), elements_ptr, target
    )
}

fn gen_array_pack_buffer(
    jit: &JITState,
    asm: &mut Assembler,
    function: &Function,
    elements: Vec<Opnd>,
    fmt: Opnd,
    buffer: Option<Opnd>,
    state: &FrameState,
) -> Opnd {
    gen_prepare_fallback_call(jit, asm, function, state);

    let array_len: c_long = elements.len().try_into().expect("Unable to fit length of elements into c_long");

    // After gen_prepare_non_leaf_call, the elements are spilled to the Ruby stack.
    // The elements are at the bottom of the virtual stack, followed by the fmt, and optionally the buffer.
    // Get a pointer to the first element on the Ruby stack.
    let stack_bottom = if buffer.is_some() {
        state.stack().len() - elements.len() - 2
    } else {
        state.stack().len() - elements.len() - 1
    };
    let elements_ptr = asm.lea(Opnd::mem(64, SP, stack_bottom as i32 * SIZEOF_VALUE_I32));

    unsafe extern "C" {
        fn rb_vm_opt_newarray_pack_buffer(ec: EcPtr, num: c_long, elts: *const VALUE, fmt: VALUE, buffer: VALUE) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_opt_newarray_pack_buffer,
        EC, array_len.into(), elements_ptr, fmt, buffer.unwrap_or_else(|| Qundef.into())
    )
}

fn gen_dup_array_include(
    jit: &JITState,
    asm: &mut Assembler,
    function: &Function,
    ary: VALUE,
    target: Opnd,
    state: &FrameState,
) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);

    unsafe extern "C" {
        fn rb_vm_opt_duparray_include_p(ec: EcPtr, ary: VALUE, target: VALUE) -> VALUE;
    }
    asm_ccall!(
        asm,
        rb_vm_opt_duparray_include_p,
        EC, ary.into(), target
    )
}

fn gen_is_a(jit: &mut JITState, asm: &mut Assembler, obj: Opnd, class: Opnd) -> Opnd {
    // nil, true, and false are the only instances of their classes.
    let special_const = match class {
        Opnd::Value(value) if value == unsafe { rb_cNilClass } => Some((Qnil, "nil")),
        Opnd::Value(value) if value == unsafe { rb_cTrueClass } => Some((Qtrue, "true")),
        Opnd::Value(value) if value == unsafe { rb_cFalseClass } => Some((Qfalse, "false")),
        _ => None
    };
    if let Some((special_const, name)) = special_const {
        asm_comment!(asm, "IsA by matching {name}");
        let val = asm.load_mem(obj);
        asm.cmp(val, special_const.into());
        return asm.csel_e(Qtrue.into(), Qfalse.into());
    }

    // Instances of these classes are the immediates of the type, if any, and heap objects of the builtin type.
    let (immediate, builtin_type) = match class {
        Opnd::Value(value) if value == unsafe { rb_cString } => (None, Some(RUBY_T_STRING)),
        Opnd::Value(value) if value == unsafe { rb_cArray } => (None, Some(RUBY_T_ARRAY)),
        Opnd::Value(value) if value == unsafe { rb_cHash } => (None, Some(RUBY_T_HASH)),
        Opnd::Value(value) if value == unsafe { rb_cInteger } => (Some(types::Fixnum), Some(RUBY_T_BIGNUM)),
        Opnd::Value(value) if value == unsafe { rb_cFloat } => (Some(types::Flonum), Some(RUBY_T_FLOAT)),
        Opnd::Value(value) if value == unsafe { rb_cSymbol } => (Some(types::StaticSymbol), Some(RUBY_T_SYMBOL)),
        _ => (None, None)
    };

    if let Some(builtin_type) = builtin_type {
        asm_comment!(asm, "IsA by matching builtin type");
        let hir_block_id = asm.current_block().hir_block_id;
        let rpo_idx = asm.current_block().rpo_index;

        // Create a result block that all paths converge to
        let result_block = asm.new_block(hir_block_id, false, rpo_idx);
        let result_edge = |v| Target::Block(Box::new(BranchEdge {
            target: result_block,
            args: vec![v],
        }));

        let val = asm.load_mem(obj);

        // Same checks as gen_guard_type
        if let Some(immediate) = immediate {
            if immediate.is_subtype(types::Fixnum) {
                asm.test(val, Opnd::UImm(RUBY_FIXNUM_FLAG as u64));
                asm.jnz(result_edge(Qtrue.into()));
            } else if immediate.is_subtype(types::Flonum) {
                let masked = asm.and(val, Opnd::UImm(RUBY_FLONUM_MASK as u64));
                asm.cmp(masked, Opnd::UImm(RUBY_FLONUM_FLAG as u64));
                asm.je(result_edge(Qtrue.into()));
            } else {
                asm.cmp(val.with_num_bits(8), Opnd::UImm(RUBY_SYMBOL_FLAG as u64));
                asm.je(result_edge(Qtrue.into()));
            }
        }

        // Other immediates -> definitely not the class
        asm.test(val, Opnd::UImm(RUBY_IMMEDIATE_MASK as u64));
        asm.jnz(result_edge(Qfalse.into()));

        // Qfalse -> definitely not the class
        asm.cmp(val, Qfalse.into());
        asm.je(result_edge(Qfalse.into()));

        // Heap object -> check builtin type
        let flags = asm.load(Opnd::mem(VALUE_BITS, val, RUBY_OFFSET_RBASIC_FLAGS));
        let obj_builtin_type = asm.and(flags, Opnd::UImm(RUBY_T_MASK as u64));
        asm.cmp(obj_builtin_type, Opnd::UImm(builtin_type as u64));
        let result = asm.csel_e(Qtrue.into(), Qfalse.into());
        asm.jmp(result_edge(result));

        // Result block -- receives the value via block parameter (phi node)
        asm.set_current_block(result_block);
        let param = asm.new_block_param(VALUE_BITS);
        param
    } else {
        asm_ccall!(asm, rb_obj_is_kind_of, obj, class)
    }
}

/// Compile a new hash instruction
fn gen_new_hash(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    elements: Vec<Opnd>,
    simple_keys: bool,
    state: &FrameState,
) -> Opnd {
    if elements.is_empty() {
        gen_prepare_leaf_call_with_gc(asm, state);

        let mut flags = VALUE(0);
        let alloc_size = unsafe { rb_zjit_hash_new_size(&mut flags, 0) };
        let klass = unsafe { rb_cHash };

        gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, flags.into(), klass,
            |asm, hash| {
                asm.store(Opnd::mem(VALUE_BITS, hash, RUBY_OFFSET_RHASH_IFNONE), Qnil.into());
                asm.store(Opnd::mem(VALUE_BITS, hash, RUBY_OFFSET_RHASH_AR_HINT), Opnd::UImm(0));
            },
            |asm| {
                asm_ccall!(asm, rb_hash_new,)
            })
    // TODO: we should use effects_of for this (we would need to add it).
    } else if simple_keys {
        // All keys hash and compare without running Ruby and those operations never raise so
        // the bulk insert is leaf.
        gen_prepare_leaf_call_with_gc(asm, state);

        let num_pairs = elements.len() / 2;
        let hash = if num_pairs <= RUBY_RHASH_AR_TABLE_MAX_SIZE as usize {
            let mut flags = VALUE(0);
            let alloc_size = unsafe { rb_zjit_hash_new_size(&mut flags, num_pairs) };
            let klass = unsafe { rb_cHash };

            gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, flags.into(), klass,
                |asm, hash| {
                    asm.store(Opnd::mem(VALUE_BITS, hash, RUBY_OFFSET_RHASH_IFNONE), Qnil.into());
                    asm.store(Opnd::mem(VALUE_BITS, hash, RUBY_OFFSET_RHASH_AR_HINT), Opnd::UImm(0));
                },
                |asm| {
                    asm_ccall!(asm, rb_hash_new_capa, num_pairs.into())
                })
        } else {
            asm_ccall!(asm, rb_hash_new_capa, num_pairs.into())
        };

        let argv = gen_push_opnds(asm, &elements);
        asm_ccall!(asm, rb_hash_bulk_insert, elements.len().into(), argv, hash);
        hash
    } else {
        gen_prepare_non_leaf_call(jit, asm, function, state);

        let argv = gen_push_opnds(asm, &elements);
        asm_ccall!(asm, rb_hash_new_with_bulk_insert, elements.len().into(), argv)
    }
}

/// Compile a new range instruction
fn gen_new_range(
    jit: &mut JITState,
    asm: &mut Assembler,
    function: &Function,
    low: Opnd,
    high: Opnd,
    flag: RangeType,
    state: &FrameState,
) -> Opnd {
    let hir_block_id = asm.current_block().hir_block_id;
    let rpo_idx = asm.current_block().rpo_index;
    let fast_block = asm.new_block(hir_block_id, false, rpo_idx);
    let slow_block = asm.new_block(hir_block_id, false, rpo_idx);
    let result_block = asm.new_block(hir_block_id, false, rpo_idx);
    let fast_edge = Target::Block(Box::new(BranchEdge { target: fast_block, args: vec![] }));
    let slow_edge = Target::Block(Box::new(BranchEdge { target: slow_block, args: vec![] }));
    let result_edge = |range| Target::Block(Box::new(BranchEdge {
        target: result_block,
        args: vec![range],
    }));

    // rb_range_new skips the call to <=> when either endpoint is nil or both are fixnums.
    asm.cmp(low, Qnil.into());
    asm.je(fast_edge.clone());
    asm.cmp(high, Qnil.into());
    asm.je(fast_edge.clone());
    asm.test(low, Opnd::UImm(RUBY_FIXNUM_FLAG as u64));
    asm.jz(slow_edge.clone());
    asm.test(high, Opnd::UImm(RUBY_FIXNUM_FLAG as u64));
    asm.jz(slow_edge.clone());
    asm.jmp(fast_edge);

    asm.set_current_block(fast_block);
    let range = gen_new_range_fixnum(jit, asm, function, low, high, flag, state);
    asm.jmp(result_edge(range));

    asm.set_current_block(slow_block);
    // May call `low.<=>(high)`.
    gen_prepare_non_leaf_call(jit, asm, function, state);
    let range = asm_ccall!(asm, rb_range_new, low, high, (flag as i32).into());
    asm.jmp(result_edge(range));

    asm.set_current_block(result_block);
    let param = asm.new_block_param(VALUE_BITS);
    param
}

fn gen_new_range_fixnum(
    jit: &mut JITState,
    asm: &mut Assembler,
    function:  &Function,
    low: Opnd,
    high: Opnd,
    flag: RangeType,
    state: &FrameState,
) -> Opnd {
    let mut alloc_size = 0;
    let mut flags = VALUE(0);
    let exclude_end = matches!(flag, RangeType::Exclusive);
    unsafe {
        rb_zjit_range_new_fastpath(exclude_end, &mut alloc_size, &mut flags)
    };

    let klass = unsafe { rb_cRange };
    gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, flags.into(), klass,
        |asm, range| {
            asm.store(Opnd::mem(VALUE_BITS, range, RUBY_OFFSET_RSTRUCT_FIELDS_OBJ), Opnd::UImm(0));
            asm.store(Opnd::mem(VALUE_BITS, range, RUBY_OFFSET_RSTRUCT_AS_ARY), low);
            asm.store(Opnd::mem(VALUE_BITS, range, RUBY_OFFSET_RSTRUCT_AS_ARY + SIZEOF_VALUE_I32), high);
        },
        |asm| {
            gen_prepare_leaf_call_with_gc(asm, state);

            asm_ccall!(asm, rb_range_new, low, high, (flag as i64).into())
        })
}

fn gen_object_alloc(jit: &JITState, asm: &mut Assembler, function: &Function, val: Opnd, state: &FrameState) -> Opnd {
    // Allocating an object from an unknown class is non-leaf; see doc for `ObjectAlloc`.
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_obj_alloc, val)
}

fn gen_object_alloc_class(jit: &mut JITState, asm: &mut Assembler, function: &Function, class: VALUE, state: &FrameState) -> Opnd {
    // Allocating an object for a known class with default allocator is leaf; see doc for
    // `ObjectAllocClass`.
    gen_prepare_leaf_call_with_gc(asm, state);
    if unsafe { rb_zjit_class_has_default_allocator(class) } {
        let mut alloc_size: usize = 0;
        let mut flags = VALUE(0);
        let has_fastpath = unsafe {
            rb_zjit_class_allocate_instance_fastpath(class, &mut alloc_size, &mut flags)
        };
        if has_fastpath {
            gc_fastpath::gc_fastpath_new_obj(jit, asm, function, state, alloc_size, flags.as_u64(), class, |_asm, _obj| {}, |asm| {
                asm_ccall!(asm, rb_class_allocate_instance, class.into())
            })
        } else {
            asm_ccall!(asm, rb_class_allocate_instance, class.into())
        }
    } else {
        assert!(class_has_leaf_allocator(class), "class passed to ObjectAllocClass must have a leaf allocator");
        let alloc_func = unsafe { rb_zjit_class_get_alloc_func(class) };
        assert!(alloc_func.is_some(), "class {} passed to ObjectAllocClass must have an allocator", get_class_name(class));
        asm_comment!(asm, "call allocator for class {}", get_class_name(class));
        asm.count_call_to_with(|| format!("{}::allocator", get_class_name(class)));
        asm.ccall(alloc_func.unwrap() as *const u8, vec![class.into()])
    }
}

/// Map an entry point to the bytecode PC used by its initial JITFrame.
/// JIT call entries use `opt_table[jit_entry_idx]`; the interpreter entry uses
/// `opt_table.last()` for the fall-through path where all optionals are filled.
fn entry_pc(iseq: IseqPtr, jit_entry_idx: Option<usize>) -> *const VALUE {
    let opt_table = unsafe { iseq.opt_table_slice() };
    let entry_idx = jit_entry_idx.unwrap_or_else(|| opt_table.len() - 1);
    let entry_insn_idx = opt_table.get(entry_idx)
        .unwrap_or_else(|| panic!("entry_pc: opt_table out of bounds. {opt_table:?}, entry_idx={entry_idx}"))
        .as_u32();
    unsafe { rb_iseq_pc_at_idx(iseq, entry_insn_idx) }
}

/// Compile the start of an entry: have the frame be one that the VM can walk
fn gen_entry_point(jit: &mut JITState, asm: &mut Assembler, jit_entry_idx: Option<usize>) {
    // Publish a valid entry JITFrame before setting cfp->jit_return. The entry point is
    // always the top-level frame (depth 0). Inlined frames get their own deeper
    // slots in gen_push_inline_frame().
    let jit_frame = JITFrame::new_iseq(entry_pc(jit.iseq(), jit_entry_idx), jit.iseq());
    asm.mov(Opnd::mem(64, NATIVE_BASE_PTR, -SIZEOF_VALUE_I32), Opnd::const_ptr(jit_frame));
    asm.mov(Opnd::mem(64, CFP, RUBY_OFFSET_CFP_JIT_RETURN), NATIVE_BASE_PTR);

    // Direct JIT-to-JIT callers switch the CFP register before calling this entry
    // point, but they leave ec->cfp pointing at the caller until cfp->jit_return
    // is valid so signal-based frame walkers never observe a half-published callee.
    asm.mov(Opnd::mem(64, EC, RUBY_OFFSET_EC_CFP), CFP);
}

/// Compile code that exits from JIT code with a return value
fn gen_return(asm: &mut Assembler, val: Opnd) {
    // Pop the current frame (ec->cfp++)
    // Note: the return PC is already in the previous CFP
    asm_comment!(asm, "pop stack frame");
    let incr_cfp = asm.add(CFP, RUBY_SIZEOF_CONTROL_FRAME.into());
    asm.mov(CFP, incr_cfp);
    asm.mov(Opnd::mem(64, EC, RUBY_OFFSET_EC_CFP), CFP);

    // Return from the function
    asm.cret(val);
}

fn gen_throw(jit: &mut JITState, asm: &mut Assembler, function: &Function, throw_state: u32, val: Opnd, state: &FrameState) {
    gen_incr_counter(asm, Counter::throw_count);

    // The interpreter pops the thrown value before calling vm_throw(), so keep it out of the cfp->sp we publish.
    let state = state.with_stack_size(state.stack_size() - 1); // -1 for popped throw value
    // rb_vm_throw() allocates with THROW_DATA_NEW() and may raise LocalJumpError, and the interpreter reads this
    // frame's locals and stack while unwinding, so publish them in the same way as any other non-leaf fallback call.
    gen_prepare_fallback_call(jit, asm, function, &state);

    asm_comment!(asm, "throw");
    unsafe extern "C" {
        fn rb_zjit_throw(ec: EcPtr, cfp: CfpPtr, throw_state: usize, throwobj: VALUE) -> VALUE;
    }
    asm_ccall!(asm, rb_zjit_throw, EC, CFP, Opnd::UImm(throw_state.into()), val);

    // rb_zjit_throw() never returns. Trap in case it somehow does.
    asm.abort();
}

/// Compile Fixnum + Fixnum
fn gen_fixnum_add(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, right: Opnd, state: &FrameState) -> Opnd {
    // Add left + right and test for overflow
    let left_untag = asm.sub(left, Opnd::Imm(1));
    asm.add_jo(left_untag, right, side_exit(jit, function, state, FixnumAddOverflow))
}

/// Compile Fixnum - Fixnum
fn gen_fixnum_sub(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, right: Opnd, state: &FrameState) -> Opnd {
    // Subtract left - right and test for overflow
    let val_untag = asm.sub_jo(left, right, side_exit(jit, function, state, FixnumSubOverflow));
    asm.add(val_untag, Opnd::Imm(1))
}

/// Compile Fixnum * Fixnum
fn gen_fixnum_mult(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, right: Opnd, state: &FrameState) -> Opnd {
    // Do some bitwise gymnastics to handle tag bits
    // x * y is translated to (x >> 1) * (y - 1) + 1
    let left_untag = asm.rshift(left, Opnd::UImm(1));
    let right_untag = asm.sub(right, Opnd::UImm(1));
    // Multiply and test for overflow
    let out_val = asm.mul_jo(left_untag, right_untag, side_exit(jit, function, state, FixnumMultOverflow));
    asm.add(out_val, Opnd::UImm(1))
}

/// Compile Fixnum / Fixnum
fn gen_fixnum_div(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, right: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);

    // Side exit if rhs is 0
    asm.cmp(right, Opnd::from(VALUE::fixnum_from_usize(0)));
    asm.je(side_exit(jit, function, state, FixnumDivByZero));
    asm_ccall!(asm, rb_jit_fix_div_fix, left, right)
}

/// Compile Float + Float
fn gen_float_add(asm: &mut Assembler, recv: Opnd, other: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_float_plus, recv, other)
}

/// Compile Float - Float
fn gen_float_sub(asm: &mut Assembler, recv: Opnd, other: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_float_minus, recv, other)
}

/// Compile Float * Float
fn gen_float_mul(asm: &mut Assembler, recv: Opnd, other: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_float_mul, recv, other)
}

/// Compile Float / Float
fn gen_float_div(asm: &mut Assembler, recv: Opnd, other: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_float_div, recv, other)
}

/// Compile Float#to_i (truncate to integer)
fn gen_float_to_int(asm: &mut Assembler, recv: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_flo_to_i, recv)
}

/// Compile Fixnum == Fixnum
fn gen_fixnum_eq(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.cmp(left, right);
    asm.csel_e(Qtrue.into(), Qfalse.into())
}

/// Compile Fixnum < Fixnum
fn gen_fixnum_lt(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.cmp(left, right);
    asm.csel_l(Qtrue.into(), Qfalse.into())
}

/// Compile Fixnum <= Fixnum
fn gen_fixnum_le(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.cmp(left, right);
    asm.csel_le(Qtrue.into(), Qfalse.into())
}

/// Compile Fixnum > Fixnum
fn gen_fixnum_gt(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.cmp(left, right);
    asm.csel_g(Qtrue.into(), Qfalse.into())
}

/// Compile Fixnum >= Fixnum
fn gen_fixnum_ge(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.cmp(left, right);
    asm.csel_ge(Qtrue.into(), Qfalse.into())
}

/// Compile Fixnum & Fixnum
fn gen_fixnum_and(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.and(left, right)
}

/// Compile Fixnum | Fixnum
fn gen_fixnum_or(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.or(left, right)
}

/// Compile C integer | C integer.
fn gen_int_or(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.or(left, right)
}

/// Compile Fixnum ^ Fixnum
fn gen_fixnum_xor(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    // XOR and then re-tag the resulting fixnum
    let out_val = asm.xor(left, right);
    asm.add(out_val, Opnd::UImm(1))
}

/// Compile Fixnum << Fixnum
fn gen_fixnum_lshift(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, shift_amount: u64, state: &FrameState) -> Opnd {
    // Shift amount is known statically to be in the range [0, 63]
    assert!(shift_amount < 64);
    let in_val = asm.sub(left, Opnd::UImm(1));  // Drop tag bit
    let out_val = asm.lshift(in_val, shift_amount.into());
    let unshifted = asm.rshift(out_val, shift_amount.into());
    asm.cmp(in_val, unshifted);
    asm.jne(side_exit(jit, function, state, FixnumLShiftOverflow));
    // Re-tag the output value
    let out_val = asm.add(out_val, 1.into());
    out_val
}

/// Compile Fixnum >> Fixnum
fn gen_fixnum_rshift(asm: &mut Assembler, left: Opnd, shift_amount: u64) -> Opnd {
    // Shift amount is known statically to be in the range [0, 63]
    assert!(shift_amount < 64);
    let result = asm.rshift(left, shift_amount.into());
    // Re-tag the output value
    asm.or(result, 1.into())
}

fn gen_fixnum_mod(jit: &mut JITState, asm: &mut Assembler, function: &Function, left: Opnd, right: Opnd, state: &FrameState) -> Opnd {
    // Check for left % 0, which raises ZeroDivisionError
    asm.cmp(right, Opnd::from(VALUE::fixnum_from_usize(0)));
    asm.je(side_exit(jit, function, state, FixnumModByZero));
    asm_ccall!(asm, rb_fix_mod_fix, left, right)
}

fn gen_fixnum_aref(asm: &mut Assembler, recv: Opnd, index: Opnd) -> Opnd {
    asm_ccall!(asm, rb_fix_aref, recv, index)
}

fn gen_is_method_cfunc(asm: &mut Assembler, val: Opnd, cd: *const rb_call_data, cfunc: *const u8, state: &FrameState) -> Opnd {
    unsafe extern "C" {
        fn rb_vm_method_cfunc_is(iseq: IseqPtr, cd: *const rb_call_data, recv: VALUE, cfunc: *const u8) -> VALUE;
    }
    asm_ccall!(asm, rb_vm_method_cfunc_is, VALUE::from(state.iseq).into(), Opnd::const_ptr(cd), val, Opnd::const_ptr(cfunc))
}

fn gen_is_bit_equal(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.cmp(left, right);
    asm.csel_e(Opnd::Imm(1), Opnd::Imm(0))
}

fn gen_is_bit_not_equal(asm: &mut Assembler, left: Opnd, right: Opnd) -> Opnd {
    asm.cmp(left, right);
    asm.csel_ne(Opnd::Imm(1), Opnd::Imm(0))
}

fn gen_box_bool(asm: &mut Assembler, val: Opnd) -> Opnd {
    asm.test(val, val);
    asm.csel_nz(Opnd::Value(Qtrue), Opnd::Value(Qfalse))
}

fn gen_box_fixnum(jit: &mut JITState, asm: &mut Assembler, function: &Function, val: Opnd, state: &FrameState) -> Opnd {
    // Load the value, then test for overflow and tag it
    let val = asm.load_mem(val);
    // val << 1, as an addition for its overflow check
    let shifted = asm.add_jo(val, val, side_exit(jit, function, state, BoxFixnumOverflow));
    asm.or(shifted, Opnd::UImm(RUBY_FIXNUM_FLAG as u64))
}

fn gen_anytostring(asm: &mut Assembler, val: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);

    asm_ccall!(asm, rb_any_to_s, val)
}

fn gen_fixnum_to_string(asm: &mut Assembler, val: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);

    asm_ccall!(asm, rb_fix_to_s, val)
}

/// Evaluate if a value is truthy
/// Produces a CBool type (0 or 1)
/// In Ruby, only nil and false are falsy
/// Everything else evaluates to true
fn gen_test(asm: &mut Assembler, val: Opnd) -> Opnd {
    // Test if any bit (outside of the Qnil bit) is on
    // See RB_TEST(), include/ruby/internal/special_consts.h
    asm.test(val, Opnd::Imm(!Qnil.as_i64()));
    asm.csel_e(0.into(), 1.into())
}

fn gen_bool_negate(asm: &mut Assembler, val: Opnd, val_type: Type) -> Opnd {
    if val_type.is_subtype(types::BoolExact) {
        asm.xor(val, Qtrue.into())
    } else {
        asm.test(val, Opnd::Imm(!Qnil.as_i64()));
        asm.csel_e(Qtrue.into(), Qfalse.into())
    }
}

/// Branch to `if_true` if `val` is truthy (neither nil nor false) and to `if_false` otherwise,
/// using only the condition flags like gen_test does, without materializing 0/1 and testing it again.
fn gen_cond_branch_test(asm: &mut Assembler, val: Opnd, if_true: BranchEdge, if_false: BranchEdge) {
    // Test if any bit (outside of the Qnil bit) is on. See RB_TEST().
    asm.test(val, Opnd::Imm(!Qnil.as_i64()));
    asm.branch(Cond::Nz, Target::Block(Box::new(if_true)), Target::Block(Box::new(if_false)));
}

/// Branch to `if_true` if `val` has type `ty` and to `if_false` otherwise, using only the
/// condition flags -- the test result is never materialized as a boolean. Terminates the
/// current block.
fn gen_cond_branch_has_type(asm: &mut Assembler, val: Opnd, val_type: Type, ty: Type, if_true: BranchEdge, if_false: BranchEdge) {
    let true_target = Target::Block(Box::new(if_true));
    let false_target = Target::Block(Box::new(if_false));

    // Each arm sets the flags and picks the conditional jump taken when `val` has type `ty`;
    // the not-taken path falls to the unconditional jmp to `false_target` below.
    let cond = if ty.is_subtype(types::Fixnum) {
        asm.test(val, Opnd::UImm(RUBY_FIXNUM_FLAG as u64));
        Cond::Nz
    } else if ty.is_subtype(types::Flonum) {
        // Flonum: (val & RUBY_FLONUM_MASK) == RUBY_FLONUM_FLAG
        let masked = asm.and(val, Opnd::UImm(RUBY_FLONUM_MASK as u64));
        asm.cmp(masked, Opnd::UImm(RUBY_FLONUM_FLAG as u64));
        Cond::E
    } else if ty.is_subtype(types::StaticSymbol) {
        // Static symbols have (val & 0xff) == RUBY_SYMBOL_FLAG
        // Use 8-bit comparison like YJIT does.
        // If `val` is a constant (rare but possible), put it in a register to allow masking.
        let val = asm.load_imm(val);
        asm.cmp(val.with_num_bits(8), Opnd::UImm(RUBY_SYMBOL_FLAG as u64));
        Cond::E
    } else if ty.is_subtype(types::NilClass) {
        asm.cmp(val, Qnil.into());
        Cond::E
    } else if ty.is_subtype(types::TrueClass) {
        asm.cmp(val, Qtrue.into());
        Cond::E
    } else if ty.is_subtype(types::FalseClass) {
        asm.cmp(val, Qfalse.into());
        Cond::E
    } else if ty.is_immediate() {
        // All immediate types' guard should have been handled above
        panic!("unexpected immediate guard type: {ty}");
    } else if let Some(expected_class) = ty.runtime_exact_ruby_class() {
        // If val isn't in a register, load it to use it as the base of Opnd::mem later.
        // TODO: Max thinks codegen should not care about the shapes of the operands except to create them. (Shopify/ruby#685)
        let val = asm.load_mem(val);

        let is_known_heap_basic_object = val_type.is_subtype(types::HeapBasicObject);
        if !is_known_heap_basic_object {
            // Immediate -> definitely not the class
            asm.test(val, (RUBY_IMMEDIATE_MASK as u64).into());
            asm.jnz(false_target.clone());

            // Qfalse -> definitely not the class
            asm.cmp(val, Qfalse.into());
            asm.je(false_target.clone());
        }

        // Heap object -> check klass field
        let klass = asm.load(Opnd::mem(64, val, RUBY_OFFSET_RBASIC_KLASS));
        asm.cmp(klass, Opnd::Value(expected_class));
        Cond::E
    } else if let Some(builtin_type) = ty.builtin_type_equivalent() {
        // If val isn't in a register, load it to use it as the base of Opnd::mem later.
        let val = asm.load_mem(val);

        let is_known_heap_basic_object = val_type.is_subtype(types::HeapBasicObject);
        if !is_known_heap_basic_object {
            // Immediate -> definitely not the type
            asm.test(val, (RUBY_IMMEDIATE_MASK as u64).into());
            asm.jnz(false_target.clone());

            // Qfalse -> definitely not the type
            asm.cmp(val, Qfalse.into());
            asm.je(false_target.clone());
        }

        // Heap object
        // Mask and check the builtin type
        let flags = asm.load(Opnd::mem(VALUE_BITS, val, RUBY_OFFSET_RBASIC_FLAGS));
        let tag   = asm.and(flags, Opnd::UImm(RUBY_T_MASK as u64));
        asm.cmp(tag, Opnd::UImm(builtin_type as u64));
        Cond::E
    } else {
        unimplemented!("unsupported type: {ty}");
    };

    asm.branch(cond, true_target, false_target);
}

/// Compile a type check with a side exit
fn gen_guard_type(jit: &mut JITState, asm: &mut Assembler, function: &Function, val: Opnd, val_type: Type, guard_type: Type, recompile: Option<Recompile>, state: &FrameState) -> Opnd {
    let is_known_heap_basic_object = val_type.is_subtype(types::HeapBasicObject);
    gen_incr_counter(asm, Counter::guard_type_count);
    if guard_type.is_subtype(types::Fixnum) {
        asm.test(val, Opnd::UImm(RUBY_FIXNUM_FLAG as u64));
        asm.jz(side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile));
    } else if guard_type.is_subtype(types::Flonum) {
        // Flonum: (val & RUBY_FLONUM_MASK) == RUBY_FLONUM_FLAG
        let masked = asm.and(val, Opnd::UImm(RUBY_FLONUM_MASK as u64));
        asm.cmp(masked, Opnd::UImm(RUBY_FLONUM_FLAG as u64));
        asm.jne(side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile));
    } else if guard_type.is_subtype(types::StaticSymbol) {
        // Static symbols have (val & 0xff) == RUBY_SYMBOL_FLAG
        // Use 8-bit comparison like YJIT does.
        // If `val` is a constant (rare but possible), put it in a register to allow masking.
        let val = asm.load_imm(val);
        asm.cmp(val.with_num_bits(8), Opnd::UImm(RUBY_SYMBOL_FLAG as u64));
        asm.jne(side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile));
    } else if guard_type.is_subtype(types::NilClass) {
        asm.cmp(val, Qnil.into());
        asm.jne(side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile));
    } else if guard_type.is_subtype(types::TrueClass) {
        asm.cmp(val, Qtrue.into());
        asm.jne(side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile));
    } else if guard_type.is_subtype(types::FalseClass) {
        asm.cmp(val, Qfalse.into());
        asm.jne(side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile));
    } else if guard_type.is_immediate() {
        // All immediate types' guard should have been handled above
        panic!("unexpected immediate guard type: {guard_type}");
    } else if let Some(expected_class) = guard_type.runtime_exact_ruby_class() {
        asm_comment!(asm, "guard exact class for non-immediate types");

        // If val isn't in a register, load it to use it as the base of Opnd::mem later.
        // TODO: Max thinks codegen should not care about the shapes of the operands except to create them. (Shopify/ruby#685)
        let val = asm.load_mem(val);

        let side_exit = side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile);
        if !is_known_heap_basic_object {
            // Check if it's a special constant
            asm.test(val, (RUBY_IMMEDIATE_MASK as u64).into());
            asm.jnz(side_exit.clone());

            // Check if it's false
            asm.cmp(val, Qfalse.into());
            asm.je(side_exit.clone());
        }

        // Load the class from the object's klass field
        let klass = asm.load(Opnd::mem(64, val, RUBY_OFFSET_RBASIC_KLASS));

        asm.cmp(klass, Opnd::Value(expected_class));
        asm.jne(side_exit);
    } else if let Some(builtin_type) = guard_type.builtin_type_equivalent() {
        let side = side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile);

        if !is_known_heap_basic_object {
            // Check special constant
            asm.test(val, Opnd::UImm(RUBY_IMMEDIATE_MASK as u64));
            asm.jnz(side.clone());

            // Check false
            asm.cmp(val, Qfalse.into());
            asm.je(side.clone());
        }

        // Mask and check the builtin type
        let val = asm.load_mem(val);
        let flags = asm.load(Opnd::mem(VALUE_BITS, val, RUBY_OFFSET_RBASIC_FLAGS));
        let tag   = asm.and(flags, Opnd::UImm(RUBY_T_MASK as u64));
        asm.cmp(tag, Opnd::UImm(builtin_type as u64));
        asm.jne(side);
    } else if guard_type.bit_equal(types::HeapBasicObject) {
        let side_exit = side_exit_with_recompile(jit, function, state, GuardType(guard_type), recompile);
        asm.cmp(val, Opnd::Value(Qfalse));
        asm.je(side_exit.clone());
        asm.test(val, (RUBY_IMMEDIATE_MASK as u64).into());
        asm.jnz(side_exit);
    } else {
        unimplemented!("unsupported type: {guard_type}");
    }
    val
}

/// Compile an identity check with a side exit
fn gen_guard_bit_equals(jit: &mut JITState, asm: &mut Assembler, function: &Function, val: Opnd, expected: hir::Const, reason: SideExitReason, recompile: Option<Recompile>, state: &FrameState) -> Opnd {
    if matches!(reason, SideExitReason::GuardShape(_) ) {
        gen_incr_counter(asm, Counter::guard_shape_count);
    }
    let expected_opnd: Opnd = match expected {
        hir::Const::Value(v) => { Opnd::Value(v) }
        hir::Const::CInt64(v) => { v.into() }
        hir::Const::CPtr(v) => { Opnd::const_ptr(v) }
        hir::Const::CShape(v) => { Opnd::UImm(v.0 as u64) }
        _ => panic!("gen_guard_bit_equals: unexpected hir::Const {expected:?}"),
    };
    asm.cmp(val, expected_opnd);
    asm.jnz(side_exit_with_recompile(jit, function, state, reason, recompile));
    val
}

fn mask_to_opnd(mask: hir::Const) -> Option<Opnd> {
    match mask {
        hir::Const::CUInt8(v) => Some(Opnd::UImm(v as u64)),
        hir::Const::CUInt16(v) => Some(Opnd::UImm(v as u64)),
        hir::Const::CUInt32(v) => Some(Opnd::UImm(v as u64)),
        hir::Const::CUInt64(v) => Some(Opnd::UImm(v)),
        _ => None
    }
}

/// Compile a bitmask check with a side exit if none of the masked bits are not set
fn gen_guard_any_bit_set(jit: &mut JITState, asm: &mut Assembler, function: &Function, val: Opnd, mask: hir::Const, reason: SideExitReason, recompile: Option<Recompile>, state: &FrameState) -> Opnd {
    let mask_opnd = mask_to_opnd(mask).unwrap_or_else(|| panic!("gen_guard_any_bit_set: unexpected hir::Const {mask:?}"));
    asm.test(val, mask_opnd);
    asm.jz(side_exit_with_recompile(jit, function, state, reason, recompile));
    val
}

/// Compile a bitmask check with a side exit if any of the masked bits are set
fn gen_guard_no_bits_set(jit: &mut JITState, asm: &mut Assembler, function: &Function, val: Opnd, mask: hir::Const, reason: SideExitReason, state: &FrameState) -> Opnd {
    let mask_opnd = mask_to_opnd(mask).unwrap_or_else(|| panic!("gen_guard_no_bits_set: unexpected hir::Const {mask:?}"));
    asm.test(val, mask_opnd);
    asm.jnz(side_exit(jit, function, state, reason));
    val
}

fn gen_guard_not_null(jit: &mut JITState, asm: &mut Assembler, function: &Function, ptr: Opnd, reason: SideExitReason, state: &FrameState) -> Opnd {
    asm.cmp(ptr, 0.into());
    asm.jz(side_exit(jit, function, state, reason));
    ptr
}

/// Generate code that records unoptimized C functions if --zjit-stats is enabled
fn gen_incr_counter_ptr(asm: &mut Assembler, counter_ptr: *mut u64) {
    if get_option!(stats) {
        asm.incr_counter(Opnd::const_ptr(counter_ptr as *const u8), Opnd::UImm(1));
    }
}

/// Generate code that increments a counter if --zjit-stats
fn gen_incr_counter(asm: &mut Assembler, counter: Counter) {
    if get_option!(stats) {
        let ptr = counter_ptr(counter);
        gen_incr_counter_ptr(asm, ptr);
    }
}

/// Generate code to increment an exit counter when `--zjit-stats` or testing for a breakdown of
/// exit reasons.
fn gen_incr_exit_counter(asm: &mut Assembler, counter: Counter) {
    if get_option!(stats) || cfg!(test) {
        asm.incr_counter(Opnd::const_ptr(counter_ptr(counter)), 1.into());
    }
}

/// Increment an exit counter when `--zjit-stats` or testing for a breakdown of exit reasons.
fn incr_exit_counter(counter: Counter) {
    if get_option!(stats) || cfg!(test) {
        unsafe { *(counter_ptr(counter)) += 1 }
    }
}

/// Generate code to increment [`Counter::side_exit_count`].
fn gen_count_side_exit(asm: &mut Assembler) {
    if get_option!(stats) || !get_option!(no_exit_counting) {
        asm.incr_counter(Opnd::const_ptr(counter_ptr(Counter::side_exit_count)), 1.into());
    }
}

/// Increment a counter for each DynamicSendReason. If the variant has
/// a counter prefix to break down the details, increment that as well.
fn gen_incr_send_fallback_counter(asm: &mut Assembler, reason: SendFallbackReason) {
    gen_incr_counter(asm, send_fallback_counter(reason));

    use SendFallbackReason::*;
    match reason {
        Uncategorized(opcode) => {
            gen_incr_counter_ptr(asm, send_fallback_counter_ptr_for_opcode(opcode));
        }
        SendNotOptimizedMethodTypeOptimized(method_type) => {
            gen_incr_counter(asm, send_fallback_counter_for_optimized_method_type(method_type));
        }
        SendNotOptimizedMethodType(method_type) => {
            gen_incr_counter(asm, send_fallback_counter_for_method_type(method_type));
        }
        SuperNotOptimizedMethodType(method_type) => {
            gen_incr_counter(asm, send_fallback_counter_for_super_method_type(method_type));
        }
        _ => {}
    }
}

/// Check if an ISEQ contains instructions that may write to block_code
/// (send, sendforward, invokesuper, invokesuperforward, invokeblock).
/// These instructions call vm_caller_setup_arg_block which writes to cfp->block_code.
pub(crate) fn iseq_may_write_block_code(iseq: IseqPtr) -> bool {
    let payload = get_iseq_payload_ptr(iseq);
    if payload.is_null() {
        return scan_may_write_block_code(iseq);
    }
    // Borrow only this field: gen_iseq() holds a &mut to the payload while it compiles.
    let cached = unsafe { &mut *std::ptr::addr_of_mut!((*payload).may_write_block_code) };
    *cached.get_or_insert_with(|| scan_may_write_block_code(iseq))
}

#[allow(non_upper_case_globals)]
fn scan_may_write_block_code(iseq: IseqPtr) -> bool {
    let encoded_size = unsafe { rb_iseq_encoded_size(iseq) };
    let mut insn_idx: u32 = 0;

    while insn_idx < encoded_size {
        let pc = unsafe { rb_iseq_pc_at_idx(iseq, insn_idx) };
        let opcode = unsafe { rb_iseq_bare_opcode_at_pc(iseq, pc) } as u32;

        match opcode {
            YARVINSN_send | YARVINSN_sendforward |
            YARVINSN_invokesuper | YARVINSN_invokesuperforward |
            YARVINSN_invokeblock => {
                return true;
            }
            _ => {}
        }

        insn_idx = insn_idx.saturating_add(unsafe { rb_insn_len(VALUE(opcode as usize)) }.try_into().unwrap());
    }

    false
}

/// True if the block ISEQ contains a `throw` opcode (break, non-local return). Only a literal block
/// of an inlined method is directly invoked when it may throw, so that its `break` can become a jump
/// and its non-local `return` a Return. Other such blocks fall back to `vm_yield`, which handles the
/// non-local exit in C. (`next`/`redo` lower to `leave`/`jump`, not `throw`, so they stay inlinable.)
pub(crate) fn block_iseq_may_throw(iseq: IseqPtr) -> bool {
    iseq_any_insn(iseq, |_pc, opcode| opcode == YARVINSN_throw)
}

/// True if `f(pc, opcode)` is true for any instruction in the ISEQ
pub(crate) fn iseq_any_insn(iseq: IseqPtr, f: impl Fn(*const VALUE, u32) -> bool) -> bool {
    let encoded_size = unsafe { rb_iseq_encoded_size(iseq) };
    let mut insn_idx: u32 = 0;

    while insn_idx < encoded_size {
        let pc = unsafe { rb_iseq_pc_at_idx(iseq, insn_idx) };
        let opcode = unsafe { rb_iseq_bare_opcode_at_pc(iseq, pc) } as u32;

        if f(pc, opcode) {
            return true;
        }

        insn_idx = insn_idx.saturating_add(unsafe { rb_insn_len(VALUE(opcode as usize)) }.try_into().unwrap());
    }

    false
}

/// Byte offset from NATIVE_BASE_PTR of the JITFrame storage slot for a frame at
/// the given inlining depth. Depth 0 (the top-level frame) lives at
/// `[NATIVE_BASE_PTR - 8]`; each deeper inlined frame gets the next slot below.
/// gen_function() reserves `inlining_depth() + 1` slots, so every live frame's
/// depth maps to a distinct slot inside that reserved region.
fn jit_frame_slot_offset(depth: InlineDepth) -> i32 {
    -(SIZEOF_VALUE_I32 * (depth as i32 + 1))
}

/// Compute the value to store in a frame's `cfp->jit_return` for the given
/// inlining depth. CFP_ZJIT_FRAME(cfp) reads the JITFrame pointer from
/// `((VALUE *)cfp->jit_return)[-1]`, so jit_return must point one VALUE above
/// the frame's storage slot (see jit_frame_slot_offset()). Depth 0 lands exactly
/// on NATIVE_BASE_PTR, matching the non-inlined protocol; deeper frames need an
/// address computed relative to it.
fn cfp_jit_return_for_depth(asm: &mut Assembler, depth: InlineDepth) -> Opnd {
    if depth == 0 {
        NATIVE_BASE_PTR
    } else {
        asm.lea(Opnd::mem(64, NATIVE_BASE_PTR, -(SIZEOF_VALUE_I32 * depth as i32)))
    }
}

/// Change to a different [zjit_jit_frame].
fn gen_write_jit_frame(asm: &mut Assembler, state: &FrameState) -> *const zjit_jit_frame {
    // The JIT frame describes the frame in the middle of a VM instruction, and VM opcode handler
    // bumps PC first thing on entry. So we put an advanced PC in the JIT frame.
    fn jit_frame_next_pc(state: &FrameState) -> *const VALUE {
        let opcode: usize = state.get_opcode().try_into().unwrap();
        unsafe { state.pc.add(insn_len(opcode).to_usize()) }
    }

    gen_incr_counter(asm, Counter::vm_write_jit_frame_count);
    asm_comment!(asm, "change JITFrame");
    let jit_frame = JITFrame::new_iseq(jit_frame_next_pc(state), state.iseq);
    asm.mov(Opnd::mem(64, NATIVE_BASE_PTR, jit_frame_slot_offset(state.depth)), Opnd::const_ptr(jit_frame));

    jit_frame
}

/// Save the current PC on the CFP as a preparation for calling a C function
/// that may allocate objects and trigger GC. Use gen_prepare_non_leaf_call()
/// if it may raise exceptions or call arbitrary methods.
///
/// Unlike YJIT, we don't need to save the stack slots to protect them from GC
/// because the backend spills all live registers onto the C stack on CCall.
/// However, to avoid marking uninitialized stack slots, this also updates SP,
/// which may have cfp->sp for a past frame or a past non-leaf call.
fn gen_prepare_call_with_gc(asm: &mut Assembler, state: &FrameState, leaf: bool) -> *const zjit_jit_frame {
    let jit_frame = gen_write_jit_frame(asm, state);
    gen_save_sp(asm, state.stack_size());
    if leaf {
        asm.expect_leaf_ccall(state.stack_size());
    }
    jit_frame
}

fn gen_prepare_leaf_call_with_gc(asm: &mut Assembler, state: &FrameState) {
    // In gen_prepare_call_with_gc(), we update cfp->sp for leaf calls too.
    //
    // Here, cfp->sp may be pointing to either of the following:
    //   1. cfp->sp for a past frame, which gen_push_frame() skips to initialize
    //   2. cfp->sp set by gen_prepare_non_leaf_call() for the current frame
    //
    // When (1), to avoid marking dead objects, we need to set cfp->sp for the current frame.
    // When (2), setting cfp->sp at gen_push_frame() and not updating cfp->sp here could lead to
    // keeping objects longer than it should, so we set cfp->sp at every call of this function.
    //
    // We use state.without_stack() to pass stack_size=0 to gen_save_sp() because we don't write
    // VM stack slots on leaf calls, which leaves those stack slots uninitialized. ZJIT keeps
    // live objects on the C stack, so they are protected from GC properly.
    gen_prepare_call_with_gc(asm, &state.without_stack(), true);
}

/// Save the current SP on the CFP
fn gen_save_sp(asm: &mut Assembler, stack_size: usize) {
    // Update cfp->sp which will be read by the interpreter. We also have the SP register in JIT
    // code, and ZJIT's codegen currently assumes the SP register doesn't move, e.g. gen_param().
    // So we don't update the SP register here. We could update the SP register to avoid using
    // an extra register for asm.lea(), but you'll need to manage the SP offset like YJIT does.
    gen_incr_counter(asm, Counter::vm_write_sp_count);
    asm_comment!(asm, "save SP to CFP: {}", stack_size);
    let sp_addr = asm.lea(Opnd::mem(64, SP, stack_size as i32 * SIZEOF_VALUE_I32));
    let cfp_sp = Opnd::mem(64, CFP, RUBY_OFFSET_CFP_SP);
    asm.mov(cfp_sp, sp_addr);
}

/// Spill the operand stack to `cfp->sp` memory.
fn gen_spill_stack(jit: &JITState, asm: &mut Assembler, function: &Function, state: &FrameState) {
    // This function does not call gen_save_sp() at the moment because
    // gen_send_without_block_direct() spills stack slots above SP for arguments.
    gen_incr_counter(asm, Counter::vm_write_stack_count);
    asm_comment!(asm, "spill stack");

    let mut offset = state.stack_size() as i32;
    // Whether the cursor is in a frame's locals area; see StackMapEntry::SkipVmEnvData.
    let mut locals_area = false;
    for entry in build_stack_map(jit, function, state) {
        match entry {
            // Skip over locals in stack memory
            StackMapEntry::Opnd(_) if locals_area => {
                offset -= 1;
            }
            StackMapEntry::Opnd(opnd) => {
                offset -= 1;
                asm.mov(Opnd::mem(64, SP, offset * SIZEOF_VALUE_I32), opnd);
            }
            StackMapEntry::Skip(skip) => {
                offset -= skip as i32;
            }
            StackMapEntry::SkipVmEnvData => {
                offset -= VM_ENV_DATA_SIZE as i32;
                locals_area = true;
            }
            StackMapEntry::PrevFrame { receiver } => {
                // The inlined callee's receiver slot, if any. Like Skip(receiver as usize),
                // but it also switches frames on the decoder side.
                offset -= i32::from(receiver);
                locals_area = false;
            }
            // Only gen_prepare_non_leaf_call() prepends this, and it doesn't spill.
            StackMapEntry::BasePtr { .. } => unreachable!("build_stack_map() does not emit BasePtr"),
        }
    }
}

/// Prepare for VM fallback helpers that read arguments from the VM stack.
fn gen_prepare_fallback_call(jit: &JITState, asm: &mut Assembler, function: &Function, state: &FrameState) {
    // Put the stack to memory as the interpreter opcode handler we'll call expects, then put a
    // JITFrame to match.
    gen_spill_stack(jit, asm, function, state);
    gen_prepare_non_leaf_call_with_operand_stack(jit, asm, function, state, OperandStack::AlreadySpilled);
}

/// Build entries for Ruby stack values that need materialization. The actual
/// JITFrame entries are encoded by the register allocator, where VReg locations
/// on the native stack are known.
fn build_stack_map(jit: &JITState, function: &Function, state: &FrameState) -> Vec<StackMapEntry> {
    let mut stack = Vec::new();
    let mut current_state = state.clone();
    loop {
        let to_entry = |insn_id| {
            let opnd = jit.get_opnd(insn_id);
            assert!(
                matches!(opnd, Opnd::Value(_) | Opnd::VReg { .. }),
                "FrameState should only reference Opnd::Value or Opnd::VReg, but got: {opnd:?}",
            );
            StackMapEntry::Opnd(opnd)
        };

        // Operand stack, top-down.
        stack.extend(current_state.stack().rev().copied().map(to_entry));
        // Frame environment data (me/cref, specval, flags) already lives in memory.
        // This entry also marks the start of the locals area.
        stack.push(StackMapEntry::SkipVmEnvData);
        // Locals, top-down (local[L-1] .. local[0]).
        let spilled_locals = current_state.spilled_locals();
        let mut run_of_spilled_locals = 0;
        for (idx, &insn_id) in current_state.locals().enumerate().rev() {
            // Skip spilled slots which are already initialized on entry.
            if spilled_locals.get(idx) {
                run_of_spilled_locals += 1;
            } else {
                if run_of_spilled_locals > 0 {
                    stack.push(StackMapEntry::Skip(run_of_spilled_locals));
                    run_of_spilled_locals = 0;
                }
                stack.push(to_entry(insn_id));
            }
        }
        if run_of_spilled_locals > 0 {
            stack.push(StackMapEntry::Skip(run_of_spilled_locals));
        }

        let Some(caller) = current_state.caller() else {
            break;
        };
        let caller_state = function.frame_state(caller);
        stack.push(StackMapEntry::PrevFrame { receiver: inlined_frame_has_receiver(&caller_state) });
        current_state = caller_state;
    }
    stack
}

/// Whether the stack map should carry this frame's own operand stack values.
#[derive(Clone, Copy, PartialEq)]
enum OperandStack {
    /// The operand stack lives in registers and native stack slots, so the stack
    /// map describes it and materialization writes it back.
    Describe,
    /// The operand stack is already spilled to VM stack memory by the caller of
    /// this routine, so the stack map only moves the cursor past it. See
    /// [gen_prepare_fallback_call()].
    AlreadySpilled,
}

/// Whether an inlined frame called from `caller_state` has its receiver in the VM stack slot below
/// its local table. A method call does, but an inlined block called by `invokeblock` doesn't.
fn inlined_frame_has_receiver(caller_state: &FrameState) -> bool {
    let caller_opcode = unsafe { rb_iseq_bare_opcode_at_pc(caller_state.iseq, caller_state.pc) } as u32;
    caller_opcode != YARVINSN_invokeblock
}

/// Prepare for calling a C function that may call an arbitrary method.
/// Use gen_prepare_leaf_call_with_gc() if the method is leaf but allocates objects.
fn gen_prepare_non_leaf_call(jit: &JITState, asm: &mut Assembler, function: &Function, state: &FrameState) {
    gen_prepare_non_leaf_call_with_operand_stack(jit, asm, function, state, OperandStack::Describe);
}

fn gen_prepare_non_leaf_call_with_operand_stack(
    jit: &JITState,
    asm: &mut Assembler,
    function: &Function,
    state: &FrameState,
    operand_stack: OperandStack,
) {
    // Anchor the stack map on a private copy of SP rather than on cfp->sp. The callee is free to
    // use the stack map after pushing through and moving cfp->sp (e.g. rb_funcall() + a raise in
    // vm_callee_setup_arg()).
    let stack_size = state.stack_size();
    let mut stack_map = vec![StackMapEntry::BasePtr {
        slot_index: jit.base_ptr_slot_index(state.depth),
        stack_size: stack_size.try_into().expect("stack size overflow"),
    }];
    let frame_entries = build_stack_map(jit, function, state);
    match operand_stack {
        OperandStack::Describe => stack_map.extend(frame_entries),
        OperandStack::AlreadySpilled => {
            // build_stack_map() emits this frame's operand stack first, top-down,
            // one entry per slot. Replace those entries with a cursor skip.
            if stack_size > 0 {
                stack_map.push(StackMapEntry::Skip(stack_size));
            }
            stack_map.extend(frame_entries.into_iter().skip(stack_size));
        }
    }
    let jit_frame = gen_prepare_call_with_gc(asm, state, false);

    // NOTE(alan): This store can be done once per CFP switch, but analysis is required
    //             to avoid the store in functions that make no non-leaf call.
    asm_comment!(asm, "save SP as the stack map anchor");
    asm.mov(Opnd::mem(64, NATIVE_BASE_PTR, jit.base_ptr_slot_native_base_ptr_offset()), SP);

    // Remember the stack map in case it raises an exception
    // and the interpreter uses the stack for handling the exception
    asm.stack_map(stack_map, jit_frame, state.depth);
}

/// Frame metadata written by gen_push_frame()
struct ControlFrame {
    recv: Opnd,
    iseq: Option<IseqPtr>,
    cme: *const rb_callable_method_entry_t,
    frame_type: u32,
    /// The [`VM_ENV_DATA_INDEX_SPECVAL`] slot of the frame.
    /// For the type of frames we push, block handler or the parent EP.
    specval: Opnd,
    /// Whether to write block_code = 0 at frame push time.
    /// True when the callee ISEQ may write to block_code (has send/invokesuper/invokeblock).
    write_block_code: bool,
    /// Number of caller arguments a forwardable callee (`def foo(...)`) keeps below
    /// the `...` local. `None` for non-forwardable callees.
    forwarded_argc: Option<usize>,
}

/// Compile an interpreter frame
fn gen_push_frame(asm: &mut Assembler, argc: usize, state: &FrameState, frame: ControlFrame) {
    // Locals are written by the callee frame on side-exits or non-leaf calls

    // See vm_push_frame() for details
    asm_comment!(asm, "push cme, specval, frame type");
    // ep[-2]: cref of cme
    let local_size = if let Some(iseq) = frame.iseq {
        (unsafe { get_iseq_body_local_table_size(iseq) }) as i32 + frame.forwarded_argc.unwrap_or(0) as i32
    } else {
        0
    };
    let ep_offset = state.stack().len() as i32 + local_size - argc as i32 + VM_ENV_DATA_SIZE as i32 - 1;
    // ep[-2]: CME
    asm.store(Opnd::mem(64, SP, (ep_offset - 2) * SIZEOF_VALUE_I32), VALUE::from(frame.cme).into());
    // ep[-1]: specval
    asm.store(Opnd::mem(64, SP, (ep_offset - 1) * SIZEOF_VALUE_I32), frame.specval);
    // ep[0]: ENV_FLAGS
    asm.store(Opnd::mem(64, SP, ep_offset * SIZEOF_VALUE_I32), frame.frame_type.into());

    // Write to the callee CFP
    fn cfp_opnd(offset: i32) -> Opnd {
        Opnd::mem(64, CFP, offset - (RUBY_SIZEOF_CONTROL_FRAME as i32))
    }

    asm_comment!(asm, "push callee control frame");

    if frame.iseq.is_some() {
        // PC, SP, and ISEQ are written lazily by the callee on side-exits, non-leaf calls, or GC.
        // cfp->jit_return will be written by gen_entry_point() on the callee after this frame push.
        if frame.write_block_code {
            asm_comment!(asm, "write block_code for iseq that may use it");
            asm.mov(cfp_opnd(RUBY_OFFSET_CFP_BLOCK_CODE), 0.into());
        }
    } else {
        // C frames don't have a PC and ISEQ in normal operation. ISEQ frames set PC on gen_write_jit_frame().
        // When runtime checks are enabled we poison the PC for C frames so accidental reads stand out.
        if let (None, Some(pc)) = (frame.iseq, PC_POISON) {
            asm.mov(Opnd::mem(64, CFP, RUBY_OFFSET_CFP_PC), Opnd::const_ptr(pc));
        }
        let new_sp = asm.lea(Opnd::mem(64, SP, (ep_offset + 1) * SIZEOF_VALUE_I32));
        asm.mov(cfp_opnd(RUBY_OFFSET_CFP_SP), new_sp);
        // block_code must be written explicitly because the interpreter reads
        // captured->code.ifunc directly from cfp->block_code (not through JITFrame).
        // Without this, stale data from a previous frame occupying this CFP slot
        // can be used as an ifunc pointer, causing a segfault.
        asm.mov(cfp_opnd(RUBY_OFFSET_CFP_BLOCK_CODE), 0.into());
        // C frames share a single static JITFrame (rb_zjit_c_frame). Setting
        // cfp->jit_return to the ZJIT_JIT_RETURN_C_FRAME sentinel tells
        // CFP_ZJIT_FRAME() to use that shared frame, so we don't need to
        // allocate a per-call JITFrame for C method pushes.
        asm.mov(cfp_opnd(RUBY_OFFSET_CFP_JIT_RETURN), (ZJIT_JIT_RETURN_C_FRAME as usize).into());
    }

    asm.mov(cfp_opnd(RUBY_OFFSET_CFP_SELF), frame.recv);
    let ep = asm.lea(Opnd::mem(64, SP, ep_offset * SIZEOF_VALUE_I32));
    asm.mov(cfp_opnd(RUBY_OFFSET_CFP_EP), ep);
}

/// Stack overflow check: fails if CFP<=SP at any point in the callee.
fn gen_stack_overflow_check(jit: &mut JITState, asm: &mut Assembler, function: &Function, state: &FrameState, stack_growth: usize) {
    asm_comment!(asm, "stack overflow check");
    // vm_push_frame() checks it against a decremented cfp, and CHECK_VM_STACK_OVERFLOW0
    // adds to the margin another control frame with `&bounds[1]`.
    const { assert!(RUBY_SIZEOF_CONTROL_FRAME % SIZEOF_VALUE == 0, "sizeof(rb_control_frame_t) is a multiple of sizeof(VALUE)"); }
    let cfp_growth = 2 * (RUBY_SIZEOF_CONTROL_FRAME / SIZEOF_VALUE);
    let peak_offset = (cfp_growth + stack_growth) * SIZEOF_VALUE;
    let stack_limit = asm.lea(Opnd::mem(64, SP, peak_offset as i32));
    asm.cmp(CFP, stack_limit);
    asm.jbe(side_exit(jit, function, state, StackOverflow));
}

/// Convert ISEQ into High-level IR
fn compile_iseq(iseq: IseqPtr) -> Result<Function, CompileError> {
    // Convert ZJIT instructions back to bare instructions
    unsafe { crate::cruby::rb_zjit_profile_disable(iseq) };

    // Reject ISEQs with very large temp stacks.
    // We cannot encode too large offsets to access locals in arm64.
    let stack_max = unsafe { rb_get_iseq_body_stack_max(iseq) };
    if stack_max >= i8::MAX as u32 {
        debug!("ISEQ stack too large: {stack_max}");
        return Err(CompileError::IseqStackTooLarge);
    }

    let function = trace_compile_phase("build_hir", ||
        crate::stats::with_time_stat(Counter::compile_hir_build_time_ns, || iseq_to_hir(iseq))
    );
    let mut function = match function {
        Ok(function) => function,
        Err(err) => {
            debug!("ZJIT: iseq_to_hir: {err:?}: {}", iseq_get_location(iseq, 0));
            return Err(CompileError::ParseError(err));
        }
    };
    if !get_option!(disable_hir_opt) {
        trace_compile_phase("optimize", || function.optimize());
    }
    function.dump_hir();
    let non_final_version = get_or_create_iseq_payload(iseq).versions.len() + 1 < max_iseq_versions();
    if non_final_version {
        reset_profiles_remaining(iseq);
    }
    Ok(function)
}

/// Build a Target::SideExit
fn side_exit(jit: &JITState, function: &Function, state: &FrameState, reason: SideExitReason) -> Target {
    let exit = build_side_exit(jit, function, state);
    Target::SideExit(Box::new(SideExitTarget { exit, reason }))
}

/// Build a Target::SideExit that optionally triggers exit_recompile on the exit path.
fn side_exit_with_recompile(jit: &JITState, function: &Function, state: &FrameState, reason: SideExitReason, recompile: Option<Recompile>) -> Target {
    let mut exit = build_side_exit(jit, function, state);
    exit.recompile = recompile.map(|_| SideExitRecompile {
        compiled_iseq: Opnd::Value(VALUE::from(jit.iseq())),
    });
    Target::SideExit(Box::new(SideExitTarget { exit, reason }))
}

/// Build a side-exit context
fn build_side_exit(jit: &JITState, function: &Function, state: &FrameState) -> SideExit {
    let stack_map = SideExitStackMap {
        stack: build_stack_map(jit, function, state),
        frame_depth: state.depth,
        jit_frame: PendingJITFrame::new_iseq(state.pc, state.iseq),
    };
    SideExit {
        pc: Opnd::const_ptr(state.pc),
        vm_stack_size: state.stack().len(),
        iseq: state.iseq,
        stack_map,
        recompile: None,
    }
}

#[cfg(target_arch = "x86_64")]
macro_rules! c_callable {
    ($(#[$outer:meta])*
    $vis:vis fn $f:ident $args:tt $(-> $ret:ty)? $body:block) => {
        $(#[$outer])*
        $vis extern "sysv64" fn $f $args $(-> $ret)? $body
    };
}
#[cfg(target_arch = "aarch64")]
macro_rules! c_callable {
    ($(#[$outer:meta])*
    $vis:vis fn $f:ident $args:tt $(-> $ret:ty)? $body:block) => {
        $(#[$outer])*
        $vis extern "C" fn $f $args $(-> $ret)? $body
    };
}

c_callable! {
    /// Called from JIT side-exit code to invalidate an [`IseqVersion`] for recompilation.
    ///
    /// `compiled_iseq_raw` is the ISEQ that was actually compiled. For an exit out
    /// of inlined code, the inliner folds the callee's body into the outer ISEQ, so
    /// the outer ISEQ's version holds the failing guard and must be invalidated to
    /// force a recompile. For non-inlined code, it is the same as the frame ISEQ.
    ///
    /// The version gets invalidated after `--zjit-num-exits-until-invalidate` recompile exits.
    /// Invalidation resets the ISEQ's call counter and re-stubs incoming JIT-to-JIT calls,
    /// so every entry runs the profiling window in the interpreter before the next compile.
    pub(crate) fn exit_recompile(compiled_iseq_raw: VALUE) {
        // Fast check before taking the VM lock: skip if compiled_iseq's latest version is
        // invalidated, at the version limit, or kept because the code region is full.
        {
            let compiled_iseq: IseqPtr = compiled_iseq_raw.as_iseq();
            let payload = get_or_create_iseq_payload(compiled_iseq);
            let already_done = payload.versions.last()
                .map_or(false, |v| unsafe { v.as_ref() }.is_invalidated())
                || payload.versions.len() >= max_iseq_versions()
                || ZJITState::get_code_block().has_dropped_bytes();
            if already_done {
                return;
            }

            // Wait for the configured number of recompile exits before invalidation.
            payload.num_exits_until_invalidate = payload.num_exits_until_invalidate.saturating_sub(1);
            if payload.num_exits_until_invalidate > 0 {
                return;
            }
        }

        with_vm_lock(src_loc!(), || {
            let compiled_iseq: IseqPtr = compiled_iseq_raw.as_iseq();
            let payload = get_or_create_iseq_payload(compiled_iseq);
            if let Some(version) = payload.versions.last_mut() {
                let cb = ZJITState::get_code_block();
                invalidate_iseq_version(cb, compiled_iseq, version);
                cb.mark_all_executable();
            }
        });
    }
}

/// Generated code calls this function when a JIT-to-JIT call has no code to call yet, with the
/// callee's frame pushed and the arguments in the callee's locals. See [gen_iseq_call].
/// Returns the address of the callee's code, which the call then remembers. Returns null if there
/// is none; then the interpreter can run the callee's frame and all the frames below it, and
/// the caller should return Qundef for it to do so.
/// This function is expected to be called repeatedly when ZJIT fails to compile the callee.
/// We should be able to compile most (if not all) ISEQs by side-exiting at unsupported
/// instructions, so this should be used primarily for cb.has_dropped_bytes() situations.
extern "C" fn function_stub_hit(return_addr: usize, cfp: CfpPtr, sp: *mut VALUE, ec: EcPtr, args: *const VALUE) -> *const u8 {
    // The call is the one that the stub returns to
    let iseq_call_ptr = call_site(return_addr) as *const c_void;
    let code_ptr = {
        // Make sure cfp is ready to be scanned by other Ractors and GC before taking the barrier
        {
            // Borrow the IseqCall without touching its reference count: Rc counts aren't atomic, and
            // other Ractors may run this block for the same stub before we take the VM lock.
            let iseq_call = unsafe { &*(iseq_call_ptr as *const IseqCall) };
            let iseq = iseq_call.iseq.get();
            let opt_table = unsafe { iseq.opt_table_slice() };
            let entry_idx = iseq_call.jit_entry_idx.to_usize();
            let entry_insn_idx = opt_table.get(entry_idx)
                .unwrap_or_else(|| panic!("function_stub: opt_table out of bounds. {opt_table:?}, entry_idx={entry_idx}"))
                .as_u32();
            // gen_push_frame() doesn't set PC, ISEQ, or block_code, so we need to set them before exit.
            // function_stub_hit_body() may allocate and call gc_validate_pc(), so we always set PC and ISEQ.
            // Clear jit_return so the interpreter reads cfp->pc and cfp->iseq directly.
            // cfp->sp is set to the base pointer, so it needs to be fixed before exit.
            let pc = unsafe { rb_iseq_pc_at_idx(iseq, entry_insn_idx) };
            unsafe { rb_set_cfp_pc(cfp, pc) };
            unsafe { (*cfp)._iseq = iseq };
            unsafe { (*cfp).jit_return = std::ptr::null_mut() };
            unsafe { (*cfp).block_code = std::ptr::null() };
            let ec_cfp = unsafe { ec.byte_add(RUBY_OFFSET_EC_CFP as usize) as *mut CfpPtr };
            unsafe { *ec_cfp = cfp };
            unsafe { rb_set_cfp_sp(cfp, sp) };

            // If the callee fails to compile, we exit to the interpreter with the callee frame,
            // so put the arguments in its locals first. `args` are the receiver, the arguments,
            // and the block if the ISEQ takes one.
            // prepare_for_exit() will reshape these around any optional positional gaps.
            let argc = iseq_call.argc.to_usize();
            // The entry to run comes before them when the ISEQ takes one
            let args = unsafe { args.add(usize::from(iseq_takes_entry_selector(iseq))) };
            let local_size = unsafe { get_iseq_body_local_table_size(iseq) }.to_usize();
            let params = unsafe { iseq.params() };
            let block_spill = params.flags.has_block().then(|| {
                let block_local_idx: usize = params.block_start.try_into()
                    .expect("ISEQ block_start should be non-negative");
                (argc + 1, block_local_idx) // +1 for self
            });
            let spills = (0..argc).map(|arg_idx| (arg_idx + 1, arg_idx)) // +1 for self
                .chain(block_spill);
            for (c_arg_idx, local_idx) in spills {
                unsafe {
                    *sp.offset(-(local_size_and_idx_to_bp_offset(local_size, local_idx) as isize)) = *args.add(c_arg_idx);
                }
            }
        }

        let stub_hit = || {
            // The generated code keeps a reference to the IseqCall, so borrow it
            let iseq_call = unsafe { &*(iseq_call_ptr as *const IseqCall) };
            let iseq = iseq_call.iseq.get();
            let argc = iseq_call.argc;
            let num_opts_filled = iseq_call.jit_entry_idx;

            // JIT-to-JIT calls don't eagerly fill nils to non-parameter locals.
            // If we side-exit from function_stub_hit (before JIT code runs), we need to set them here.
            fn prepare_for_exit(iseq: IseqPtr, cfp: CfpPtr, sp: *mut VALUE, argc: u16, num_opts_filled: u16, compile_error: Option<&CompileError>) {
                unsafe {
                    // Caller frames are materialized by the materialize_exit trampoline before unwinding native frames.
                    // The current frame's pc and iseq are already set by function_stub_hit before this point.

                    // Set SP which gen_push_frame() doesn't set
                    rb_set_cfp_sp(cfp, sp);

                    let local_size = get_iseq_body_local_table_size(iseq).to_usize();
                    let params = iseq.params();
                    let params_size = params.size.to_usize();
                    let frame_base = sp.offset(-local_size_and_idx_to_bp_offset(local_size, 0) as isize);
                    let locals = slice::from_raw_parts_mut(frame_base, local_size);
                    // Fill nils to uninitialized (non-parameter) locals
                    locals.get_mut(params_size..).unwrap_or_default().fill(Qnil);

                    // SendDirect packs args without gaps for unfilled optionals.
                    // When we exit to the interpreter, we need to shift args right
                    // to create the gap and nil-fill the unfilled optional slots.
                    //
                    // Example: def target(req, a = a, b = b, kw:); target(1, kw: 2)
                    //   lead_num=1, opt_num=2, opts_filled=0, argc=2
                    //
                    //   locals[] as placed by SendDirect (argc=2, no gaps):
                    //     [req, kw_val, ?, ?, ?, ...]
                    //      0    1
                    //      ^----caller's args----^
                    //
                    //   locals[] expected by interpreter (params_size=4):
                    //     [req,  a,   b,  kw_val, ?, ...]
                    //      0     1    2   3
                    //            ^nil ^nil^--moved--^
                    //
                    //   gap_start = lead_num + opts_filled = 1
                    //   gap_end   = lead_num + opt_num     = 3
                    //   We move locals[gap_start..argc] to locals[gap_end..], then
                    //   nil-fill locals[gap_start..gap_end].
                    let opt_num: usize = params.opt_num.try_into().expect("ISEQ opt_num should be non-negative");
                    let opts_filled = num_opts_filled.to_usize();
                    let opts_unfilled = opt_num.saturating_sub(opts_filled);
                    if opts_unfilled > 0 {
                        let argc = argc.to_usize();
                        let lead_num: usize = params.lead_num.try_into().expect("ISEQ lead_num should be non-negative");
                        let param_locals = &mut locals[..params_size];
                        // Gap of unspecified optional parameters
                        let gap_start = lead_num + opts_filled;
                        let gap_end = lead_num + opt_num;
                        // When there are arguments in the gap, shift them past the gap
                        let args_overlapping_gap = gap_start..argc;
                        if !args_overlapping_gap.is_empty() {
                            assert!(
                                gap_end.checked_add(args_overlapping_gap.len())
                                    .is_some_and(|new_end| new_end <= param_locals.len()) ,
                                "shift past gap out-of-bounds. params={params:#?} args_overlapping_gap={args_overlapping_gap:?}"
                            );
                            param_locals.copy_within(args_overlapping_gap, gap_end);
                        }
                        // Nil-fill the now-vacant optional parameter slots
                        param_locals[gap_start..gap_end].fill(Qnil);
                    }
                }

                // Increment a compile error counter for --zjit-stats
                if let Some(compile_error) = compile_error {
                    if get_option!(stats) {
                        incr_counter_by(exit_counter_for_compile_error(compile_error), 1);
                    }
                }
            }

            // If we already know we can't compile the ISEQ, or there is insufficient native
            // stack space, fail early without cb.mark_all_executable().
            // TODO: Alan thinks the payload status part of this check can happen without the VM lock, since the whole
            // code path can be made read-only. But you still need the check as is while holding the VM lock in any case.
            let cb = ZJITState::get_code_block();
            let native_stack_full = unsafe { rb_ec_stack_check(ec as _) } != 0;
            // A call from JIT code compiles the callee here, not in rb_zjit_iseq_gen_entry_point(), so
            // record the lexical scope of the callee frame here as well for its folded constant paths.
            update_cref(iseq, unsafe { rb_zjit_frame_cref(cfp) });
            let payload = get_or_create_iseq_payload(iseq);
            // cfp is the callee's (this ISEQ's) frame here, so its method entry gives
            // the owning class and thus whether `self` is always a heap object.
            let cme = unsafe { rb_vm_frame_method_entry(cfp) };
            payload.self_is_heap_object = !cme.is_null()
                && iseq_self_is_heap_object(iseq, unsafe { (*cme).owner });
            let last_status = payload.versions.last().map(|version| &unsafe { version.as_ref() }.status);
            let compile_error = match last_status {
                Some(IseqStatus::CantCompile(err)) => Some(err),
                _ if !can_start_compile() => Some(&CompileError::OutOfMemory),
                _ if native_stack_full => {
                    incr_counter!(skipped_native_stack_full);
                    Some(&CompileError::NativeStackTooLarge)
                },
                _ => None,
            };
            if let Some(compile_error) = compile_error {
                prepare_for_exit(iseq, cfp, sp, argc, num_opts_filled, Some(compile_error));
                incr_exit_counter(exit_compile_error);
                return std::ptr::null();
            }

            // Exit to the interpreter until the callee ISEQ collects enough profiles.
            if !unsafe { rb_zjit_iseq_has_profiled_enough(iseq) } {
                prepare_for_exit(iseq, cfp, sp, argc, num_opts_filled, None);
                incr_exit_counter(Counter::exit_function_stub_not_profiled);
                return std::ptr::null();
            }

            // Otherwise, attempt to compile the ISEQ. We have to mark_all_executable() beyond this point.
            let code_ptr = with_compile_time_stat(compile_time_ns, || function_stub_hit_body(cb, iseq_call));
            let code_ptr = match code_ptr {
                Ok(code_ptr) => {
                    if let Some(version) = payload.versions.last_mut() {
                        // The version unlinks the call when it's invalidated. We hold the VM lock,
                        // so it's fine to touch the reference count, which isn't atomic.
                        let iseq_call = unsafe {
                            Rc::increment_strong_count(iseq_call_ptr as *const IseqCall);
                            Rc::from_raw(iseq_call_ptr as *const IseqCall)
                        };
                        unsafe { version.as_mut() }.incoming.push(iseq_call);
                    }
                    code_ptr.raw_ptr(cb)
                }
                Err(compile_error) => {
                    prepare_for_exit(iseq, cfp, sp, argc, num_opts_filled, Some(&compile_error));
                    incr_exit_counter(exit_compile_error);
                    std::ptr::null()
                }
            };
            cb.mark_all_executable();
            code_ptr
        };

        // Skip disabling GC until we figure out whether stub_hit() would compile the ISEQ.
        // Disabling GC would finish any lazy sweep here.
        with_vm_lock_no_gc_disable(src_loc!(), || {
            let payload = get_iseq_payload_ptr(unsafe { &*(iseq_call_ptr as *const IseqCall) }.iseq.get());
            let cant_compile = !payload.is_null() && matches!(
                unsafe { &*payload }.versions.last().map(|version| &unsafe { version.as_ref() }.status),
                Some(IseqStatus::CantCompile(_)));

            // If we know we can't compile the ISEQ, call stub_hit() without disabling GC.
            if cant_compile || ZJITState::get_code_block().has_dropped_bytes() {
                #[cfg(debug_assertions)]
                let gc_count = unsafe { rb_gc_count() };
                let code_ptr = stub_hit();
                #[cfg(debug_assertions)]
                assert_eq!(gc_count, unsafe { rb_gc_count() }, "GC must not run in function_stub_hit with the GC enabled");
                return code_ptr;
            }

            // A compile needs the GC disabled. See: with_vm_lock()
            let gc_disabled = unsafe { rb_gc_disable() }.test();
            let code_ptr = stub_hit();
            if !gc_disabled {
                unsafe { rb_gc_enable(); }
            }
            code_ptr
        })
    };

    if code_ptr.is_null() {
        // The interpreter takes over. Have the JIT frames below the callee be ones that it can run.
        if get_option!(stats) || !get_option!(no_exit_counting) {
            incr_counter!(side_exit_count);
        }
        unsafe { backend::exit::rb_zjit_materialize_frames(ec, cfp) };
    }
    code_ptr
}

/// Compile an ISEQ for a JIT-to-JIT call that has no code to call
fn function_stub_hit_body(cb: &mut CodeBlock, iseq_call: &IseqCall) -> Result<CodePtr, CompileError> {
    // Compile the callee ISEQ
    let IseqCodePtrs { start_ptr, jit_entry_ptrs } = gen_iseq(cb, iseq_call.iseq.get(), None).inspect_err(|err| {
        debug!("{err:?}: gen_iseq failed: {}", iseq_get_location(iseq_call.iseq.get(), 0));
    })?;

    // The compile above generated the interpreter entry along with the JIT-to-JIT entries, so install it now.
    unsafe { rb_zjit_iseq_set_jit_entry(iseq_call.iseq.get(), start_ptr.raw_ptr(cb) as *mut c_void); }

    // Have the call go straight to the code from now on
    let jit_entry_ptr = jit_entry_ptrs[iseq_call.jit_entry_idx.to_usize()];
    iseq_call.link(cb, jit_entry_ptr);

    Ok(jit_entry_ptr)
}

/// Call the code of an ISEQ whose frame is pushed, with CFP and SP being that frame's.
/// `c_args` are the receiver, the arguments, and the block if the ISEQ takes one. The entry to
/// run goes before them when the ISEQ has several: see iseq_takes_entry_selector().
/// This is a direct call. It goes to a stub at first, which has function_stub_hit() compile
/// the callee and write its address into the call.
fn gen_iseq_call(asm: &mut Assembler, iseq_call: &IseqCallRef, c_args: Vec<Opnd>) -> Opnd {
    asm_comment!(asm, "call {}", iseq_get_location(iseq_call.iseq.get(), 0));
    let mut args = vec![EC, CFP, SP];
    if iseq_takes_entry_selector(iseq_call.iseq.get()) {
        args.push(Opnd::UImm(u64::from(iseq_call.jit_entry_idx) + 1));
    }
    args.extend(c_args);
    iseq_call.num_args.set(args.len() - 3);
    let (ret, call_index) = asm.jit_call_patchable(args);
    iseq_call.call_index.set(Some(call_index));
    ret
}

/// The function that a JIT-to-JIT call with `num_args` arguments calls when there's no code to
/// call. It takes what the callee takes. It has function_stub_hit() find the callee's code and
/// calls that, or returns Qundef for the caller to leave to the interpreter when there's none.
fn gen_call_stub(cb: &mut CodeBlock, num_args: usize) -> Result<CodePtr, CompileError> {
    if let Some(&stub) = ZJITState::get_call_stubs().get(&num_args) {
        return Ok(stub);
    }
    let mut asm = Assembler::new(num_args, 0);
    let args: Vec<Opnd> = (0..num_args).map(|idx| asm.param(idx)).collect();
    let buffer = asm.alloc_stack(num_args.max(1));
    for (idx, &arg) in args.iter().enumerate() {
        asm.store(Opnd::mem(64, buffer, (idx * SIZEOF_VALUE) as i32), arg);
    }
    let return_address = asm.return_address();
    let code = asm_ccall!(asm, function_stub_hit, return_address, CFP, SP, EC, buffer);
    let call_block = asm.new_block_here();
    let fail_block = asm.new_block_here();
    asm.cmp(code, 0.into());
    asm.branch(Cond::Ne, Target::block(call_block, vec![]), Target::block(fail_block, vec![]));

    asm.set_current_block(fail_block);
    asm.cret(Qundef.into());

    asm.set_current_block(call_block);
    let mut call_args = vec![EC, CFP, SP];
    call_args.extend(args);
    let ret = asm.jit_call_opnd(code, call_args);
    asm.cret(ret);

    let stub = asm.compile(cb)?.entry;
    ZJITState::get_call_stubs().insert(num_args, stub);
    Ok(stub)
}

/// JIT-to-JIT calls by the address that they return to
static CALL_SITES: RwLock<Option<HashMap<usize, usize>>> = RwLock::new(None);

/// Have function_stub_hit() know the call that returns to `return_addr`
fn register_call_site(return_addr: usize, iseq_call: *const IseqCall) {
    let mut sites = CALL_SITES.write().unwrap();
    sites.get_or_insert_with(HashMap::new).insert(return_addr, iseq_call as usize);
}

/// The call that returns to `return_addr`
fn call_site(return_addr: usize) -> *const IseqCall {
    let sites = CALL_SITES.read().unwrap();
    let iseq_call = sites.as_ref().and_then(|sites| sites.get(&return_addr).copied());
    iseq_call.expect("a call stub is only called from JIT-to-JIT calls") as *const IseqCall
}

/// What the interpreter calls to run compiled code: `func` is what
/// rb_zjit_iseq_gen_entry_point() returned for the ISEQ of `cfp`.
pub extern "C" fn zjit_entry(ec: EcPtr, cfp: CfpPtr, func: *const u8) -> VALUE {
    // Run the interpreter entry
    unsafe { crate::backend::exit::zjit_enter(ec, cfp, (*cfp).sp, 0, func) }
}

/// Reserve native stack space and write operands into it.
fn gen_push_opnds(asm: &mut Assembler, opnds: &[Opnd]) -> Opnd {
    let argv = if opnds.len() > 0 {
        asm_comment!(asm, "allocate space on C stack for {} values", opnds.len());
        asm.alloc_stack(opnds.len())
    } else {
        asm_comment!(asm, "no opnds to allocate");
        Opnd::UImm(0)
    };

    gen_write_operands(asm, opnds, argv);

    argv
}

/// Write operands into stack slots previously reserved by asm.alloc_stack().
fn gen_write_operands(asm: &mut Assembler, opnds: &[Opnd], stack: Opnd) {
    for (idx, &opnd) in opnds.iter().enumerate() {
        asm.mov(Opnd::mem(VALUE_BITS, stack, idx as i32 * SIZEOF_VALUE_I32), opnd);
    }
}

fn gen_toregexp(jit: &mut JITState, asm: &mut Assembler, function: &Function, opt: usize, values: Vec<Opnd>, state: &FrameState) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);

    let first_opnd_ptr = gen_push_opnds(asm, &values);
    asm_ccall!(asm, rb_reg_new_from_values, values.len().into(), first_opnd_ptr, opt.into())
}

fn gen_string_concat(jit: &mut JITState, asm: &mut Assembler, function: &Function, strings: Vec<Opnd>, state: &FrameState) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);

    let first_string_ptr = gen_push_opnds(asm, &strings);
    asm_ccall!(asm, rb_str_concat_literals, strings.len().into(), first_string_ptr)
}

// Generate RSTRING_PTR
fn get_string_ptr(asm: &mut Assembler, string: Opnd) -> Opnd {
    asm_comment!(asm, "get string pointer for embedded or heap");
    let string = asm.load_mem(string);
    let flags = Opnd::mem(VALUE_BITS, string, RUBY_OFFSET_RBASIC_FLAGS);
    asm.test(flags, (RSTRING_NOEMBED as u64).into());
    let heap_ptr = asm.load(Opnd::mem(
        usize::BITS as u8,
        string,
        RUBY_OFFSET_RSTRING_AS_HEAP_PTR,
    ));
    // Load the address of the embedded array
    // (struct RString *)(obj)->as.ary
    let ary = asm.lea(Opnd::mem(VALUE_BITS, string, RUBY_OFFSET_RSTRING_AS_ARY));
    asm.csel_nz(heap_ptr, ary)
}

fn gen_string_coderange(jit: &mut JITState, asm: &mut Assembler, string: Opnd, cached: Opnd) -> Opnd {
    let hir_block_id = asm.current_block().hir_block_id;
    let rpo_idx = asm.current_block().rpo_index;
    let result_block = asm.new_block(hir_block_id, false, rpo_idx);
    let result_edge = |coderange| Target::Block(Box::new(BranchEdge {
        target: result_block,
        args: vec![coderange],
    }));

    // If the code range is unknown, we need to scan the string to compute it.
    asm.cmp(cached, RUBY_ENC_CODERANGE_UNKNOWN.into());
    asm.jne(result_edge(cached));

    // Scan the string for the code range. The string's flag bits will update with the code range value.
    let scanned = asm_ccall!(asm, rbimpl_enc_str_coderange_scan, string);
    let scanned = asm.and(scanned, RUBY_ENC_CODERANGE_MASK.to_usize().into());
    asm.jmp(result_edge(scanned));

    asm.set_current_block(result_block);
    let param = asm.new_block_param(VALUE_BITS);
    param
}

fn gen_string_getbyte(asm: &mut Assembler, string: Opnd, index: Opnd) -> Opnd {
    let string_ptr = get_string_ptr(asm, string);
    // TODO(max): Use SIB indexing here once the backend supports it
    let string_ptr = asm.add(string_ptr, index);
    let byte = asm.load(Opnd::mem(8, string_ptr, 0));
    // Zero-extend the byte to 64 bits
    let byte = byte.with_num_bits(64);
    let byte = asm.and(byte, 0xFF.into());
    // Tag the byte
    let byte = asm.lshift(byte, Opnd::UImm(1));
    asm.or(byte, Opnd::UImm(1))
}

fn gen_string_byteslice(asm: &mut Assembler, string: Opnd, beg: Opnd, len: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_leaf_call_with_gc(asm, state);
    asm_ccall!(asm, rb_str_byte_substr, string, beg, len)
}

fn gen_string_setbyte_fixnum(asm: &mut Assembler, string: Opnd, index: Opnd, value: Opnd) -> Opnd {
    // rb_str_setbyte is not leaf, but we guard types, index ranges, and string flags in HIR
    asm_ccall!(asm, rb_str_setbyte, string, index, value)
}

fn gen_string_append(jit: &mut JITState, asm: &mut Assembler, function: &Function, string: Opnd, val: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    // With a string argument, rb_str_concat() is rb_str_buf_append()
    asm_ccall!(asm, rb_str_buf_append, string, val)
}

fn gen_string_append_codepoint(jit: &mut JITState, asm: &mut Assembler, function: &Function, string: Opnd, val: Opnd, state: &FrameState) -> Opnd {
    gen_prepare_non_leaf_call(jit, asm, function, state);
    asm_ccall!(asm, rb_jit_str_concat_codepoint, string, val)
}

fn gen_load_fixnum(asm: &mut Assembler, ptr: Opnd, num_bytes: usize, byteswap: bool) -> Opnd {
    let num_bits = (num_bytes * 8) as u8;
    let value = asm.load(Opnd::mem(num_bits, ptr, 0));

    let value = if byteswap {
        asm.byteswap(value.with_num_bits(num_bits))
    } else {
        value
    };

    // x86 loads and swaps narrower than 32 bits leave the rest of the register
    // alone, so mask before tagging.
    let value = value.with_num_bits(64);
    let value = match num_bits {
        8 => asm.and(value, 0xFF.into()),
        16 => asm.and(value, 0xFFFF.into()),
        32 => value,
        bits => unreachable!("Invalid number of bits. {}", bits)
    };

    // Tag the value
    let value = asm.lshift(value, Opnd::UImm(1));
    asm.or(value, Opnd::UImm(RUBY_FIXNUM_FLAG as u64))
}

/// Generate a JIT entry that just increments exit_compilation_failure and exits
fn gen_compile_error_counter(cb: &mut CodeBlock, compile_error: &CompileError) -> Result<CodePtr, CompileError> {
    let mut asm = Assembler::new(0, 0);
    // This entry returns to the interpreter with nothing to materialize
    gen_count_side_exit(&mut asm);
    gen_incr_exit_counter(&mut asm, exit_compile_error);
    gen_incr_exit_counter(&mut asm, exit_counter_for_compile_error(compile_error));
    asm.cret(Qundef.into());

    asm.compile(cb).map(|code| code.entry)
}

/// Generate a JIT entry that just increments side_exit_count and exit_exception_handler and exits
fn gen_exception_handler_counter(cb: &mut CodeBlock) -> Result<CodePtr, CompileError> {
    // The interpreter calls this one itself
    let mut asm = Assembler::new_c(0, 0);
    gen_count_side_exit(&mut asm);
    gen_incr_exit_counter(&mut asm, Counter::exit_exception_handler);
    asm.cret(Qundef.into());

    asm.compile(cb).map(|code| code.entry)
}

/// Store info about a JIT-to-JIT call
#[derive(Debug)]
pub struct IseqCall {
    /// Callee ISEQ
    pub iseq: Cell<IseqPtr>,

    /// Index that corresponds to an entry in [crate::cruby::IseqAccess::opt_table_slice]
    jit_entry_idx: u16,

    /// Argument count passing to the HIR function
    argc: u16,

    /// Index of the call among the patchable calls of the function it's in, once it's generated
    call_index: Cell<Option<usize>>,

    /// Number of arguments that the call passes: the receiver, the arguments, and maybe a block
    num_args: Cell<usize>,

    /// Where the call instructions are. LLVM may make copies of a call.
    sites: RefCell<Vec<CodePtr>>,

    /// What the call goes to when it has no code to call. See gen_call_stub().
    stub: Cell<Option<CodePtr>>,
}

pub type IseqCallRef = Rc<IseqCall>;

impl IseqCall {
    /// Allocate a new IseqCall
    fn new(iseq: IseqPtr, jit_entry_idx: u16, argc: u16) -> IseqCallRef {
        let iseq_call = IseqCall {
            iseq: Cell::new(iseq),
            call_index: Cell::new(None),
            num_args: Cell::new(0),
            sites: RefCell::new(vec![]),
            stub: Cell::new(None),
            jit_entry_idx,
            argc,
        };
        Rc::new(iseq_call)
    }

    /// Have the call go to `target`
    fn link(&self, cb: &mut CodeBlock, target: CodePtr) {
        for &site in self.sites.borrow().iter() {
            backend::write_call(cb, site, target);
        }
    }

    /// Forget the callee's code, so that the next call asks for it again
    pub fn unlink(&self, cb: &mut CodeBlock) {
        if let Some(stub) = self.stub.get() {
            self.link(cb, stub);
        }
    }
}


#[cfg(test)]
#[path = "codegen_tests.rs"]
mod tests;
