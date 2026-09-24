//! Baseline compiler. It generates a direct call to the interpreter's function
//! for each YARV instruction (see rb_zjit_baseline_* in vm.c), so it supports
//! every instruction. The functions keep the PC and SP in the control frame,
//! and C functions handle anything but continuing to the next instruction.
//!
//! Baseline code is the first tier. It runs zjit_* instructions to profile the ISEQ,
//! and it compiles the ISEQ with the HIR compiler at rb_zjit_call_threshold calls.

#![allow(non_upper_case_globals)]

use crate::asm::CodeBlock;
use crate::cruby::*;
use crate::virtualmem::CodePtr;

unsafe extern "C" {
    fn rb_zjit_baseline_insn_func(opcode: i32) -> *const u8;
    fn rb_zjit_baseline_frame_changed(ec: EcPtr, cfp: CfpPtr, next_cfp: CfpPtr) -> VALUE;
    fn rb_zjit_baseline_exec(ec: EcPtr, cfp: CfpPtr) -> VALUE;
    fn rb_zjit_baseline_tier_up(ec: EcPtr, cfp: CfpPtr);
    fn rb_zjit_baseline_calls_ptr(iseq: IseqPtr) -> *mut u32;
}

/// Return the call counter of an ISEQ
pub fn calls_ptr(iseq: IseqPtr) -> *mut u32 {
    unsafe { rb_zjit_baseline_calls_ptr(iseq) }
}

/// Compile an ISEQ with the baseline compiler
#[cfg(target_arch = "aarch64")]
pub fn gen_baseline(cb: &mut CodeBlock, iseq: IseqPtr) -> Option<CodePtr> {
    use crate::asm::{Label, arm64::*};
    use crate::invariants::track_no_trace_point_assumption;
    use crate::options::rb_zjit_call_threshold;
    use crate::payload::{get_or_create_iseq_payload, IseqCodePtrs, IseqStatus, IseqVersion};
    const EC: A64Opnd = X19;
    const CFP: A64Opnd = X20;
    const SP: A64Opnd = X31;

    let pc_at = |insn_idx: u32| unsafe { rb_iseq_pc_at_idx(iseq, insn_idx) } as u64;
    let opcode_at = |insn_idx: u32| unsafe { rb_iseq_opcode_at_pc(iseq, rb_iseq_pc_at_idx(iseq, insn_idx)) } as u32;
    let bare_opcode_at = |insn_idx: u32| unsafe { rb_iseq_bare_opcode_at_pc(iseq, rb_iseq_pc_at_idx(iseq, insn_idx)) } as u32;
    let load_imm = |cb: &mut CodeBlock, reg, value: u64| {
        movz(cb, reg, A64Opnd::new_uimm(value & 0xffff), 0);
        for shift in [16, 32, 48] {
            movk(cb, reg, A64Opnd::new_uimm((value >> shift) & 0xffff), shift);
        }
    };
    let call = |cb: &mut CodeBlock, func: *const u8| {
        mov(cb, C_ARG_REGS[0], EC);
        mov(cb, C_ARG_REGS[1], CFP);
        load_imm(cb, X16, func as u64);
        blr(cb, X16);
    };
    // Branch to a label if the condition holds. With None, branch always.
    let branch = |cb: &mut CodeBlock, cond: Option<u8>, label: Label| {
        let Some(cond) = cond else {
            cb.label_ref(label, 4, |cb, src_addr, dst_addr| {
                // +1 since src_addr is after the instruction
                b(cb, InstructionOffset::from_insns(((dst_addr - src_addr) / 4 + 1) as i32));
                Ok(())
            });
            return;
        };
        cb.label_ref(label, 8, move |cb, src_addr, dst_addr| {
            let offset = (dst_addr - src_addr) / 4 + 2;
            if bcond_offset_fits_bits(offset) {
                bcond(cb, cond, InstructionOffset::from_insns(offset as i32));
                nop(cb);
            } else {
                bcond(cb, Condition::inverse(cond), InstructionOffset::from_insns(2));
                b(cb, InstructionOffset::from_insns((offset - 1) as i32));
            }
            Ok(())
        });
    };
    // Branch to a label if the condition holds for comparing cfp->pc with the PC of insn_idx
    let branch_pc = |cb: &mut CodeBlock, cond: u8, insn_idx: u32, label: Label| {
        ldur(cb, X9, A64Opnd::new_mem(64, CFP, RUBY_OFFSET_CFP_PC));
        load_imm(cb, X10, pc_at(insn_idx));
        cmp(cb, X9, X10);
        branch(cb, Some(cond), label);
    };

    // Reuse the baseline code if it's not invalidated
    let payload = get_or_create_iseq_payload(iseq);
    if let Some(IseqStatus::Compiled(code_ptrs)) = payload.baseline.map(|version| &unsafe { version.as_ref() }.status) {
        return Some(code_ptrs.start_ptr);
    }

    // Instruction functions don't fire events, so let the interpreter run trace_* instructions
    if unsafe { rb_zjit_iseq_tracing_currently_enabled() } {
        return None;
    }

    // Profile every instruction that has a zjit_* instruction
    unsafe { rb_zjit_profile_enable(iseq) };
    let iseq_size = unsafe { get_iseq_encoded_size(iseq) };
    let mut insn_idx = 0;
    while insn_idx < iseq_size {
        let opcode = unsafe { rb_iseq_opcode_at_pc(iseq, rb_iseq_pc_at_idx(iseq, insn_idx)) } as u32;
        if (YARVINSN_trace_nop..YARVINSN_zjit_getinstancevariable).contains(&opcode) {
            return None;
        }
        insn_idx += insn_len(opcode as usize);
    }

    let insn_labels: Vec<Label> = (0..iseq_size).map(|idx| cb.new_label(format!("insn_{idx}"))).collect();
    let exec_label = cb.new_label("exec".into());
    let return_label = cb.new_label("return".into());
    let entry_label = cb.new_label("entry".into());
    let frame_changed_label = cb.new_label("frame_changed".into());

    // Save EC and CFP in callee-saved registers
    let start_ptr = cb.get_write_ptr();
    stp_pre(cb, X29, X30, A64Opnd::new_mem(128, SP, -16));
    mov(cb, X29, SP);
    stp_pre(cb, X19, X20, A64Opnd::new_mem(128, SP, -16));
    mov(cb, EC, C_ARG_REGS[0]);
    mov(cb, CFP, C_ARG_REGS[1]);

    // Count calls, and compile the ISEQ with the HIR compiler after profiling it until the call threshold.
    // The interpreter counts the call that compiles the baseline code, and the first entry counts it again.
    load_imm(cb, X9, calls_ptr(iseq) as u64);
    ldur(cb, W10, A64Opnd::new_mem(32, X9, 0));
    add(cb, W10, W10, A64Opnd::new_uimm(1));
    stur(cb, W10, A64Opnd::new_mem(32, X9, 0));
    load_imm(cb, X11, (unsafe { rb_zjit_call_threshold } + 1).into());
    cmp(cb, W10, W11);
    branch(cb, Some(Condition::NE), entry_label);
    call(cb, rb_zjit_baseline_tier_up as *const u8);
    cb.write_label(entry_label);

    // Jump to the instruction where the frame starts
    let mut entries: Vec<u32> = unsafe { iseq.params() }.opt_table_slice().iter().map(|pc| pc.as_u32()).collect();
    entries.push(0);
    entries.sort();
    entries.dedup();
    for entry in entries {
        branch_pc(cb, Condition::EQ, entry, insn_labels[entry as usize]);
    }
    branch(cb, None, exec_label);

    let mut patch_ptrs = vec![];
    let mut insn_idx = 0;
    while insn_idx < iseq_size {
        let opcode = bare_opcode_at(insn_idx);
        let next_idx = insn_idx + insn_len(opcode as usize);
        let continue_label = cb.new_label(format!("continue_{insn_idx}"));

        // Call the instruction function. If it may push or pop a frame, call the frame_changed stub when it returns non-NULL.
        // TracePoint patches the start of it to jump to exec_label.
        cb.write_label(insn_labels[insn_idx as usize]);
        patch_ptrs.push(cb.get_write_ptr());
        call(cb, unsafe { rb_zjit_baseline_insn_func(opcode_at(insn_idx) as i32) });
        if may_change_frame(opcode) {
            cb.label_ref(continue_label, 4, |cb, src_addr, dst_addr| {
                cbz(cb, X0, InstructionOffset::from_insns(((dst_addr - src_addr) / 4 + 1) as i32));
                Ok(())
            });
            cb.label_ref(frame_changed_label, 4, |cb, src_addr, dst_addr| {
                bl(cb, InstructionOffset::from_insns(((dst_addr - src_addr) / 4 + 1) as i32));
                Ok(())
            });
        }

        // Follow the PC if the instruction may jump
        cb.write_label(continue_label);
        let target_idx = |operand: usize| (next_idx as i64 + unsafe { *rb_iseq_pc_at_idx(iseq, insn_idx).add(operand) }.as_i64()) as u32;
        match opcode {
            YARVINSN_jump | YARVINSN_jump_without_ints => branch(cb, None, insn_labels[target_idx(1) as usize]),
            YARVINSN_branchif | YARVINSN_branchunless | YARVINSN_branchnil
            | YARVINSN_branchif_without_ints | YARVINSN_branchunless_without_ints | YARVINSN_branchnil_without_ints => {
                branch_pc(cb, Condition::NE, next_idx, insn_labels[target_idx(1) as usize]);
            }
            YARVINSN_opt_new => branch_pc(cb, Condition::NE, next_idx, insn_labels[target_idx(2) as usize]),
            YARVINSN_opt_case_dispatch => branch_pc(cb, Condition::NE, next_idx, exec_label),
            _ => {}
        }
        insn_idx = next_idx;
    }

    // Call rb_zjit_baseline_frame_changed(ec, cfp, x0). Return to the caller of the stub
    // if it returns Qundef, or return the value from the ISEQ otherwise.
    cb.write_label(frame_changed_label);
    stp_pre(cb, X30, X9, A64Opnd::new_mem(128, SP, -16));
    mov(cb, C_ARG_REGS[2], X0);
    call(cb, rb_zjit_baseline_frame_changed as *const u8);
    ldp_post(cb, X30, X9, A64Opnd::new_mem(128, SP, 16));
    cmp(cb, X0, A64Opnd::new_uimm(Qundef.as_u64()));
    branch(cb, Some(Condition::NE), return_label);
    ret(cb, A64Opnd::None);

    // Run the rest of the frame in C
    cb.write_label(exec_label);
    call(cb, rb_zjit_baseline_exec as *const u8);
    cb.write_label(return_label);
    ldp_post(cb, X19, X20, A64Opnd::new_mem(128, SP, 16));
    ldp_post(cb, X29, X30, A64Opnd::new_mem(128, SP, 16));
    ret(cb, A64Opnd::None);

    if cb.has_dropped_bytes() {
        cb.clear_labels();
        return None;
    }
    let exec_ptr = cb.resolve_label(exec_label);
    cb.link_labels().ok()?;
    unsafe { rb_jit_icache_invalidate(start_ptr.raw_ptr(cb) as _, cb.get_write_ptr().raw_ptr(cb) as _) };

    // Let TracePoint patch the instructions to run in C, which runs trace_* instructions
    let mut version = IseqVersion::new(iseq);
    unsafe { version.as_mut() }.status = IseqStatus::Compiled(IseqCodePtrs { start_ptr, jit_entry_ptrs: vec![] });
    payload.baseline = Some(version);
    for patch_ptr in patch_ptrs {
        track_no_trace_point_assumption(patch_ptr, exec_ptr, version);
    }
    Some(start_ptr)
}

/// Return true if the instruction function may push or pop a frame, i.e. it may return non-NULL.
/// Keep this in sync with RESTORE_REGS(), vm_pop_frame(), and CALL_SIMPLE_METHOD() in insns.def.
#[cfg(target_arch = "aarch64")]
fn may_change_frame(opcode: u32) -> bool {
    matches!(opcode,
        YARVINSN_send | YARVINSN_sendforward | YARVINSN_opt_send_without_block | YARVINSN_invokesuper
        | YARVINSN_invokesuperforward | YARVINSN_invokeblock | YARVINSN_defineclass
        | YARVINSN_leave | YARVINSN_opt_invokebuiltin_delegate_leave
        // Instructions that fall back to opt_send_without_block
        | YARVINSN_objtostring | YARVINSN_opt_str_freeze | YARVINSN_opt_ary_freeze | YARVINSN_opt_hash_freeze
        | YARVINSN_opt_str_uminus | YARVINSN_opt_plus | YARVINSN_opt_minus | YARVINSN_opt_mult | YARVINSN_opt_div
        | YARVINSN_opt_mod | YARVINSN_opt_eq | YARVINSN_opt_neq | YARVINSN_opt_lt | YARVINSN_opt_le | YARVINSN_opt_gt
        | YARVINSN_opt_ge | YARVINSN_opt_ltlt | YARVINSN_opt_and | YARVINSN_opt_or | YARVINSN_opt_aref | YARVINSN_opt_aset
        | YARVINSN_opt_length | YARVINSN_opt_size | YARVINSN_opt_empty_p | YARVINSN_opt_succ | YARVINSN_opt_not
        | YARVINSN_opt_regexpmatch2 | YARVINSN_opt_nil_p)
}

#[cfg(not(target_arch = "aarch64"))]
pub fn gen_baseline(_cb: &mut CodeBlock, _iseq: IseqPtr) -> Option<CodePtr> {
    None
}
