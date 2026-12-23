# ZJIT HIR as an MLIR dialect

An experiment: ZJIT's high-level IR expressed as an out-of-tree MLIR dialect
(`zjit`), with the optimization passes from `Function::optimize` that don't
need profiles ported to C++ on top of it. They come in two forms:

- `libzjit-mlir`, a shared library that ZJIT loads to run those passes in
  place of its own while compiling (`--zjit-mlir`);
- `zjit-opt`, an `mlir-opt`-style driver for working on the passes offline.

`libzjit-mlir` is also ZJIT's only code generator: ZJIT has no backend of its
own any more, and `--zjit` doesn't work without the library. See "Machine
code" below.

## Build

Needs LLVM/MLIR (developed against Homebrew LLVM 23) and a Ruby to generate the
type lattice from `zjit/src/hir_type/gen_hir_type.rb`'s output.

```bash
cmake -G Ninja -S . -B build \
  -DMLIR_DIR=/opt/homebrew/opt/llvm/lib/cmake/mlir \
  -DCMAKE_BUILD_TYPE=RelWithDebInfo -DLLVM_ENABLE_ASSERTIONS=ON
ninja -C build        # produces build/zjit-opt and build/libzjit-mlir.dylib
```

## Using it as the JIT

```bash
ruby --zjit --zjit-mlir=$PWD/build/libzjit-mlir.dylib program.rb
```

For every function it compiles, ZJIT builds HIR, specializes and inlines as
usual, then rebuilds the function on the MLIR side through the C API in
include/ZJIT/InProcess.h: `zjit_mlir_add_block` and `zjit_mlir_add_op` create
the blocks and ops directly, without going through text. `zjit_mlir_optimize`
runs the pipeline and describes the result as a sequence of integers, which
ZJIT imports back into its `Function` and generates code from
(`Function::optimize_with_mlir` in zjit/src/hir/mlir.rs).

The API is the library's own, on top of MLIR's C++ builders, rather than
`mlir-c` bound from Rust: the dialect's types and the description of the
result need entry points of their own in any case, and this way ZJIT needs
neither MLIR headers nor bindings to build.

- Each op carries the `id` of the HIR instruction it came from. Instruction
  fields that the passes don't look at (call info, method entries, frame
  state) never leave ZJIT: the importer picks the original instruction up
  again by id and only rewires its operands. Ops that the passes create are
  few in kind (constants, jumps, a side exit, a shift) and are rebuilt from
  their description.
- The library asks the VM about Ruby objects through callbacks: their class,
  how two classes are related, and the constant folds that look inside a
  frozen object.
- The library reports each value it replaced with another one, which ZJIT
  records in its union-find. Profiles are keyed by instruction, so without
  this the next round of `type_specialize` (after inlining) loses them.
- If the library turns a function down, ZJIT runs its own passes on it.
  `RubyVM::ZJIT.stats` counts both outcomes as `mlir_pipeline_count` and
  `mlir_fallback_count`.

`make zjit-test` runs ZJIT's unit tests through the library when `ZJIT_MLIR`
is set to its path.

## Machine code

ZJIT lowers each HIR function to a function in MLIR's LLVM dialect through the
`zjit_cg_*` builders in include/ZJIT/Codegen.h (zjit/src/backend/mod.rs keeps
the shape of the assembler that zjit/src/codegen.rs was written against).
The library translates it to LLVM IR, optimizes it, and compiles it in memory
for the address that ZJIT is going to put it at. ZJIT finds the library at
`--zjit-mlir`, or `ZJIT_MLIR`, or where the build above leaves it.
`ZJIT_LLVM_OPT` sets the optimization level (0 to 3, 2 by default), and
`ZJIT_LLVM_PASSES` the LLVM IR passes that run before instruction selection
(`early-cse,instcombine` by default, empty for none).

- A compiled function is `{i64 × 4} fn(ec, cfp, sp, selector, args...)`. `selector`
  picks the entry: 0 for the interpreter's, `n + 1` for the JIT-to-JIT entry
  that has `n` optional parameters filled in.
- Compiled functions use LLVM's `preserve_none` calling convention, so they
  save no registers for their callers. The interpreter calls them through
  `zjit_enter`, which saves what C expects to survive a call.
- LLVM can't pin a value to a register across calls, so a compiled function
  returns `{result, ec, cfp, sp}`: EC, the caller's CFP (its own frame is
  popped), and the SP it was called with come back in registers next to the
  result, and the caller carries on with those instead of reloading its own
  from the stack. A function that returns `Qundef` leaves the three unset.
- A side exit is an `llvm.experimental.patchpoint` that calls
  `zjit_exit_thunk`. The handler behind it looks the call up by its return
  address, copies the values that the interpreter needs from where LLVM's
  stack map says they are into the function's frame, materializes the frames,
  and continues at the function's block that returns `Qundef`.
- An invariant `PatchPoint` is a patchpoint with no target, which is room for
  one instruction. Invalidation writes a call there to a trampoline at the
  end of the function, which jumps to `zjit_exit_thunk`. Patch points that
  follow each other with no call in between and the same exit share one.
- A C call that can raise or allocate has its `JITFrame` stack map point at
  slots in the function's frame, which the values it needs are stored in
  when they're defined. They stay in registers too, as C saves those.
- A call to compiled code is an `llvm.experimental.gc.statepoint` with no
  target, which is room for one call instruction that ZJIT writes: to a stub
  that compiles the callee at first, then to the callee. The caller's frame
  values are its `deopt` operands, with the frame area first to say where
  the others are in relation to it. The callee saves no register, so the
  register allocator has every value that's needed afterwards in a stack
  slot already, and the `JITFrame` stack map points at those; only values
  that nothing uses afterwards cost a store. This relies on LLVM's
  `use-registers-for-deopt-values` and `restrict-statepoint-remat` options,
  which the library turns on.
- Heap objects that the code refers to are loaded from the oopmap, slots that
  the GC marks and updates through the ISEQ's payload.

`--zjit-dump-lir` prints the LLVM dialect function, and `--zjit-dump-disasm`
the assembly that LLVM emits.

## Getting IR

ZJIT writes each function it compiles as MLIR with `--zjit-dump-mlir=DIR`:
`NAME.N.in.mlir` just before the ported passes run in pipeline iteration N, and
`NAME.N.out.mlir` after them.

```bash
ruby --zjit --zjit-dump-mlir=/tmp/dump program.rb
build/zjit-opt --zjit-pipeline /tmp/dump/NAME.0.in.mlir
```

Each pass is also available on its own (`zjit-opt --help`, flags starting with
`--zjit-`).

## Representation

- One op per `Insn` variant (`zjit.FixnumAdd`), operands in `for_each_operand`
  order. Basic block parameters are MLIR block arguments.
- `!zjit.t<...>` is a point on ZJIT's type lattice, including class, object
  and integer specializations. `!zjit.state` is the type of a `Snapshot`.
- Type inference rewrites value types in place, where ZJIT keeps them in a
  side table.
- `make_equal_to` is replace-all-uses-with followed by erasing the op.
- Effects are an op interface.
- The type lattice asks the VM questions (is this class a subclass of that
  one, what is the class of this object). The dump answers them ahead of time
  in a `zjit.runtime` module attribute.
- Instruction fields that the ported passes don't read are carried in an
  opaque `payload` string.

## Not ported

- `type_specialize`, `inline_methods` and `convert_no_profile_sends`, which
  read profiles, method tables and iseqs.
- In `zjit-opt` only: constant folds that inspect a live Ruby object (length
  or element of a frozen array, hash lookup, comparing two known strings,
  shape of a known object). `--zjit-fold-constants` fails with "needs the
  live VM" when it reaches one. Inside ZJIT these are done through the VM
  callbacks.
- The counter that `--zjit-stats` leaves behind for an eliminated inline frame.

## Tests

```bash
# FileCheck tests, one RUN-line runner since Homebrew has no lit
ruby test/run.rb $PWD/build:/opt/homebrew/opt/llvm/bin test/*.mlir

# Compare the ports with ZJIT's own passes on a directory of dumps
ruby test/differential.rb [-v] build/zjit-opt /tmp/dump
```
