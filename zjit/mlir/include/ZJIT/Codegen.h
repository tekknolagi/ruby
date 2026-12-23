//===- Codegen.h - Native code through the LLVM dialect -----------*- C -*-===//
//
// The C API that ZJIT's code generator (zjit/src/codegen.rs) drives to turn a
// function into machine code. ZJIT describes the function one low-level
// operation at a time; this library builds it in MLIR's LLVM dialect,
// translates that to LLVM IR and has LLVM emit the code into memory ZJIT owns.
//
// Everything is a 64-bit integer: a value is an `i64`, memory is addressed with
// an integer base and displacement, and a callee is an address. Operations on
// narrower integers say so with a bit width; their result is zero-extended.
// Comparisons give a condition, which only `select` and `cond_br` take.
//
// Values and blocks are named by small integers handed out by the functions
// that create them. Operations are appended to the current block.
//
//===----------------------------------------------------------------------===//

#ifndef ZJIT_CODEGEN_H
#define ZJIT_CODEGEN_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct zjit_cg_function zjit_cg_function;
typedef int32_t zjit_cg_value;
typedef int32_t zjit_cg_block;

enum zjit_cg_binop {
  ZJIT_CG_ADD,
  ZJIT_CG_SUB,
  ZJIT_CG_MUL,
  ZJIT_CG_AND,
  ZJIT_CG_OR,
  ZJIT_CG_XOR,
  ZJIT_CG_SHL,
  ZJIT_CG_ASHR,
  ZJIT_CG_LSHR,
};

enum zjit_cg_pred {
  ZJIT_CG_EQ,
  ZJIT_CG_NE,
  ZJIT_CG_SLT,
  ZJIT_CG_SLE,
  ZJIT_CG_SGT,
  ZJIT_CG_SGE,
  ZJIT_CG_ULT,
  ZJIT_CG_ULE,
  ZJIT_CG_UGT,
  ZJIT_CG_UGE,
};

/// A function `i64 name(i64 × num_params)`. The current block is its entry
/// block. `fixed_frame_slots` is the number of slots at the top of the frame
/// area (see zjit_cg_frame_base) that the caller lays out itself.
zjit_cg_function *zjit_cg_function_new(const char *name, int num_params,
                                       int fixed_frame_slots);
void zjit_cg_function_free(zjit_cg_function *function);
/// The message of the last failure.
const char *zjit_cg_error(const zjit_cg_function *function);

zjit_cg_value zjit_cg_param(zjit_cg_function *function, int index);

zjit_cg_block zjit_cg_block_new(zjit_cg_function *function);
/// Give `block` one more parameter and return it.
zjit_cg_value zjit_cg_block_add_param(zjit_cg_function *function,
                                      zjit_cg_block block);
void zjit_cg_set_block(zjit_cg_function *function, zjit_cg_block block);

zjit_cg_value zjit_cg_const(zjit_cg_function *function, int64_t value);
zjit_cg_value zjit_cg_binop(zjit_cg_function *function, int kind, int bits,
                            zjit_cg_value left, zjit_cg_value right);
/// `left <kind> right` with `kind` one of ADD, SUB and MUL, as signed integers
/// of `bits` bits. Returns the condition "the result overflowed" and puts the
/// result in `*result`.
zjit_cg_value zjit_cg_overflow(zjit_cg_function *function, int kind, int bits,
                               zjit_cg_value left, zjit_cg_value right,
                               zjit_cg_value *result);
zjit_cg_value zjit_cg_bswap(zjit_cg_function *function, int bits,
                            zjit_cg_value value);
zjit_cg_value zjit_cg_icmp(zjit_cg_function *function, int pred, int bits,
                           zjit_cg_value left, zjit_cg_value right);
zjit_cg_value zjit_cg_select(zjit_cg_function *function, zjit_cg_value cond,
                             zjit_cg_value if_true, zjit_cg_value if_false);

/// Read `bits` bits at `base + disp`, sign- or zero-extended.
zjit_cg_value zjit_cg_load(zjit_cg_function *function, zjit_cg_value base,
                           int64_t disp, int bits, int sign_extend);
/// Write the low `bits` bits of `value` at `base + disp`.
void zjit_cg_store(zjit_cg_function *function, zjit_cg_value base, int64_t disp,
                   int bits, zjit_cg_value value);

/// Call the C function at address `callee`: `i64 callee(i64 × num_args)`.
zjit_cg_value zjit_cg_call(zjit_cg_function *function, zjit_cg_value callee,
                           const zjit_cg_value *args, int num_args);
/// Call the generated function at address `callee`, which was made with
/// zjit_cg_set_jit_cc().
/// It gives back three values in registers besides its result, which go in
/// `pinned`: see zjit_cg_ret_jit().
zjit_cg_value zjit_cg_call_jit(zjit_cg_function *function, zjit_cg_value callee,
                               const zjit_cg_value *args, int num_args,
                               zjit_cg_value *pinned);
/// Like zjit_cg_call_jit(), but the call instruction has no target yet. It is
/// `num_bytes` of room for a direct call, which ends where the stack map
/// record `id` says. The record's locations are three constants, the frame
/// area (see zjit_cg_frame_base(), which is past its end), and then where each
/// of `live` is on the stack during the call.
zjit_cg_value zjit_cg_call_jit_patchable(zjit_cg_function *function, int64_t id,
                                         int num_bytes,
                                         const zjit_cg_value *args,
                                         int num_args,
                                         const zjit_cg_value *live,
                                         int num_live,
                                         zjit_cg_value *pinned);
/// The address that the function returns to.
zjit_cg_value zjit_cg_return_address(zjit_cg_function *function);
/// Give the function the calling convention of generated code, in which no
/// register survives a call, instead of C's, and which zjit_cg_ret_jit()
/// returns from. Call it before anything else. Generated functions call each
/// other a lot and return early a lot, and this way they don't save registers
/// for their callers on the way in.
void zjit_cg_set_jit_cc(zjit_cg_function *function);

/// A mutable variable, for the few things that are assigned more than once.
/// LLVM turns it back into SSA values.
int32_t zjit_cg_var_new(zjit_cg_function *function);
zjit_cg_value zjit_cg_var_get(zjit_cg_function *function, int32_t var);
void zjit_cg_var_set(zjit_cg_function *function, int32_t var,
                     zjit_cg_value value);

/// The address of `num_slots` 8-byte slots in the native frame.
zjit_cg_value zjit_cg_alloc_stack(zjit_cg_function *function, int num_slots);

/// The frame area is a run of 8-byte slots in the native frame that outlives
/// every call the function makes. Slot `i` (from 1) is at `base - 8 * i`, with
/// `base` the value this returns. The first `fixed_frame_slots` are the
/// caller's to lay out; then come the home slots; then the scratch slots that
/// zjit_cg_compile is told about.
zjit_cg_value zjit_cg_frame_base(zjit_cg_function *function);
/// The frame slot that always holds `value` once it is defined, for something
/// outside the function to read it while a call is in progress.
int32_t zjit_cg_home_slot(zjit_cg_function *function, zjit_cg_value value);
/// A frame slot that the caller fills by itself.
int32_t zjit_cg_frame_slot_new(zjit_cg_function *function);
/// The number of slots handed out so far: fixed and home.
int32_t zjit_cg_frame_slots(const zjit_cg_function *function);

void zjit_cg_br(zjit_cg_function *function, zjit_cg_block dest,
                const zjit_cg_value *args, int num_args);
void zjit_cg_cond_br(zjit_cg_function *function, zjit_cg_value cond,
                     zjit_cg_block if_true, const zjit_cg_value *true_args,
                     int num_true_args, zjit_cg_block if_false,
                     const zjit_cg_value *false_args, int num_false_args);
/// Go to `cases[i]` if `value == i`, or else to `otherwise`.
void zjit_cg_switch(zjit_cg_function *function, zjit_cg_value value,
                    zjit_cg_block otherwise, const zjit_cg_block *cases,
                    int num_cases);
void zjit_cg_ret(zjit_cg_function *function, zjit_cg_value value);
/// Return from a function made with zjit_cg_set_jit_cc(). No register
/// survives a call to one, so it hands the three `pinned` values back to its
/// caller in registers, next to its result: the caller needs them right away,
/// and would have to keep them on the stack otherwise. `pinned` is null when
/// the caller isn't going to look at them.
void zjit_cg_ret_jit(zjit_cg_function *function, zjit_cg_value value,
                     const zjit_cg_value *pinned);
/// Trap; end the block.
void zjit_cg_abort(zjit_cg_function *function);
/// Stop in a debugger, then carry on.
void zjit_cg_breakpoint(zjit_cg_function *function);

/// `llvm.experimental.patchpoint`: `num_bytes` of code that calls `target`, or
/// that does nothing if `target` is 0, and a stackmap record `id` saying where
/// the `live` values are at that point.
void zjit_cg_patchpoint(zjit_cg_function *function, int64_t id, int num_bytes,
                        int64_t target, const zjit_cg_value *live,
                        int num_live);
/// The same, for a `target` that returns a value.
zjit_cg_value zjit_cg_patchpoint_value(zjit_cg_function *function, int64_t id,
                                       int num_bytes, int64_t target,
                                       const zjit_cg_value *live,
                                       int num_live);
/// `llvm.experimental.stackmap`: a stackmap record `id` and no code.
void zjit_cg_stackmap(zjit_cg_function *function, int64_t id,
                      const zjit_cg_value *live, int num_live);

struct zjit_cg_code {
  /// The function's address, inside the arena.
  const uint8_t *entry;
  /// The `arena_used` bytes to copy to the start of the arena. Valid until
  /// the function is freed.
  const uint8_t *bytes;
  /// How much of the arena the function takes, from its start.
  size_t arena_used;
  /// The `__llvm_stackmaps` section. Valid until the function is freed.
  const uint8_t *stackmaps;
  size_t stackmaps_size;
};

/// Emit the function as it will sit at `arena`, which is not written to:
/// the caller copies `code->bytes` there. `scratch_slots` more slots are
/// added to the frame area. `opt_level` is LLVM's code
/// generation level, 0 to 3. Returns 0 on success, 1 if the arena is too
/// small and 2 on any other failure.
int zjit_cg_compile(zjit_cg_function *function, int scratch_slots,
                    int opt_level, uint8_t *arena, size_t arena_size,
                    struct zjit_cg_code *code);

enum zjit_cg_dump {
  /// The function in the LLVM dialect.
  ZJIT_CG_DUMP_MLIR,
  /// The LLVM IR it was translated to. Needs zjit_cg_keep_dumps before
  /// zjit_cg_compile, as does the next.
  ZJIT_CG_DUMP_LLVM,
  /// The assembly LLVM made of it.
  ZJIT_CG_DUMP_ASM,
};

/// Keep what ZJIT_CG_DUMP_LLVM and ZJIT_CG_DUMP_ASM need when compiling.
void zjit_cg_keep_dumps(zjit_cg_function *function);
/// Text for `what`, valid until the next call or until the function is freed.
const char *zjit_cg_dump(zjit_cg_function *function, int what);

#ifdef __cplusplus
}
#endif

#endif // ZJIT_CODEGEN_H
