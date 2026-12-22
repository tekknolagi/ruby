/*===- InProcess.h - C entry point for running the passes inside ZJIT -----===*
 *
 * libzjit-mlir exports these so that ZJIT (Rust) can dlopen it and run the
 * ported passes on a function it is compiling.
 *
 *===----------------------------------------------------------------------===*/

#ifndef ZJIT_IN_PROCESS_H
#define ZJIT_IN_PROCESS_H

#include <stddef.h>

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* A constant that the VM computed, along with its HIR type. */
typedef struct {
  uint8_t kind;      /* a zjit_mlir_const_kind */
  int64_t bits;      /* as in the `value` attribute of zjit.Const */
  uint64_t type_bits;
  uint8_t spec_kind; /* Any, Type, TypeExact, Object, Int, Double, Empty */
  uint64_t spec_value;
} zjit_mlir_const;

enum zjit_mlir_const_kind {
  ZJIT_MLIR_CONST_VALUE,
  ZJIT_MLIR_CONST_CINT64,
  ZJIT_MLIR_CONST_CSHAPE,
};

/* What to evaluate; `a` and `b` are the arguments to `fold` below. */
enum zjit_mlir_fold {
  ZJIT_MLIR_FOLD_SHAPE,              /* shape id at offset b of object a */
  ZJIT_MLIR_FOLD_ARRAY_LENGTH,       /* length of array a */
  ZJIT_MLIR_FOLD_STRING_EQUAL,       /* whether strings a and b are equal */
  ZJIT_MLIR_FOLD_ARRAY_AREF,         /* element b of array a */
  ZJIT_MLIR_FOLD_ARRAY_AREF_CHECKED, /* same, or nil if out of bounds */
  ZJIT_MLIR_FOLD_HASH_AREF,          /* value for key b in hash a */
};

/* The questions that the passes have for the Ruby VM. */
typedef struct {
  /* The class of a heap object, or 0 if it has none. */
  uint64_t (*class_of)(uint64_t object);
  /* 0 if `klass` <= `other`, 1 if `other` < `klass`, 2 if unrelated. */
  int (*class_relationship)(uint64_t klass, uint64_t other);
  /* Evaluate something about objects known at compile time. Returns 0 and
   * leaves `result` alone if the answer could change later. */
  int (*fold)(int what, uint64_t a, int64_t b, zjit_mlir_const *result);
} zjit_mlir_vm;

/* Parse `text` (one module holding one `zjit.func`, as ZJIT prints it), run
 * the pass pipeline and describe the resulting function in `*out`.
 *
 * `vm` answers questions about Ruby objects that the function mentions. It can
 * be null, in which case the `zjit.runtime` attribute of the module has to
 * have the answers and folds that need to look inside an object are errors.
 *
 * Returns 0 on success. Otherwise `*out` is an error message and the function
 * is to be considered untouched. Either way `*out` is to be released with
 * zjit_mlir_free.
 *
 * Every operation in the input needs an integer `id` attribute, by which the
 * result refers to it. The result is line based:
 *
 *   N <number of operations that the passes created>
 *   B <block> <nparams> <param>...
 *   O <name> <def> <noperands> <value>... <nsuccessors> (<block> <nargs>)... (<key> <value>)...
 *   E <value> <value>
 *
 * Blocks (B) appear in layout order, each followed by its operations (O).
 * <block> is the position of the block in the input and a value is one of
 *   v<N>      the result of the input op with `id` N
 *   p<B>.<I>  parameter I (in the input) of block B
 *   n<K>      the result of the K-th op created by the passes
 * <def> says which op this is, as the name of its result (even if it has
 * none). New ops are described by key/value pairs: `kind` and `value` for
 * Const, and `from` for a SideExit that takes the place of the guard with
 * `id` <value>.
 *
 * E lines come last and list, in order, each value that the passes replaced
 * and what they replaced it with. Either may no longer be in the function.
 */
int zjit_mlir_optimize(const char *text, size_t length, const zjit_mlir_vm *vm,
                       char **out);

void zjit_mlir_free(char *out);

#ifdef __cplusplus
}
#endif

#endif /* ZJIT_IN_PROCESS_H */
