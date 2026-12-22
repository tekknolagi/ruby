# ZJIT HIR as an MLIR dialect

An experiment: ZJIT's high-level IR expressed as an out-of-tree MLIR dialect
(`zjit`), with the VM-independent optimization passes from `Function::optimize`
ported to C++ on top of it. `zjit-opt` is an `mlir-opt`-style driver.

## Build

Needs LLVM/MLIR (developed against Homebrew LLVM 23) and a Ruby to generate the
type lattice from `zjit/src/hir_type/gen_hir_type.rb`'s output.

```bash
cmake -G Ninja -S . -B build \
  -DMLIR_DIR=/opt/homebrew/opt/llvm/lib/cmake/mlir \
  -DCMAKE_BUILD_TYPE=RelWithDebInfo -DLLVM_ENABLE_ASSERTIONS=ON
ninja -C build        # produces build/zjit-opt
```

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
- Constant folds that inspect a live Ruby object (length or element of a
  frozen array, hash lookup, comparing two known strings, shape of a known
  object). `--zjit-fold-constants` fails with "needs the live VM" when it
  reaches one.
- The counter that `--zjit-stats` leaves behind for an eliminated inline frame.

## Tests

```bash
# FileCheck tests, one RUN-line runner since Homebrew has no lit
ruby test/run.rb $PWD/build:/opt/homebrew/opt/llvm/bin test/*.mlir

# Compare the ports with ZJIT's own passes on a directory of dumps
ruby test/differential.rb [-v] build/zjit-opt /tmp/dump
```
