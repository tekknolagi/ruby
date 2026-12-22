/*===- InProcess.h - C entry point for running the passes inside ZJIT -----===*
 *
 * libzjit-mlir exports these so that ZJIT (Rust) can dlopen it and run the
 * ported passes on a function it is compiling: build the function with
 * zjit_mlir_function_new, zjit_mlir_add_block and zjit_mlir_add_op, then call
 * zjit_mlir_optimize and read back what became of it.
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
  ZJIT_MLIR_CONST_CBOOL,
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

/* A point on the HIR type lattice, or the type of a Snapshot. */
typedef struct {
  uint64_t bits;
  uint64_t spec_value;
  uint8_t spec_kind; /* as in zjit_mlir_const, or ZJIT_MLIR_STATE_TYPE */
} zjit_mlir_type;

#define ZJIT_MLIR_STATE_TYPE 255

enum zjit_mlir_attr_kind {
  ZJIT_MLIR_ATTR_INT,   /* 64 bit integer */
  ZJIT_MLIR_ATTR_INT32, /* 32 bit integer */
  ZJIT_MLIR_ATTR_BOOL,
  ZJIT_MLIR_ATTR_STRING,
  ZJIT_MLIR_ATTR_TYPE,
  ZJIT_MLIR_ATTR_INT32_ARRAY,
};

/* An attribute of an operation. Which of the fields after `kind` matter
 * depends on `kind`. */
typedef struct {
  const char *name;
  size_t name_length;
  uint8_t kind; /* a zjit_mlir_attr_kind */
  int64_t integer;
  const char *string;
  size_t string_length;
  zjit_mlir_type type;
  const int32_t *array;
  size_t array_length;
} zjit_mlir_attr;

/* An HIR instruction. Values are known by the id of the instruction that
 * defines them and blocks by the order in which they were added. */
typedef struct {
  const char *name; /* of the Insn variant, e.g. "FixnumAdd" */
  size_t name_length;
  uint32_t id;
  const uint32_t *operands;
  size_t num_operands;
  const uint32_t *successors;
  size_t num_successors;
  int has_result;
  zjit_mlir_type result_type;
  const zjit_mlir_attr *attrs;
  size_t num_attrs;
} zjit_mlir_op;

/* Kinds of operation that the passes create. */
enum zjit_mlir_new_op {
  ZJIT_MLIR_NEW_CONST,
  ZJIT_MLIR_NEW_FIXNUM_RSHIFT,
  ZJIT_MLIR_NEW_FIXNUM_AND,
  ZJIT_MLIR_NEW_JUMP,
  ZJIT_MLIR_NEW_COND_BRANCH,
  ZJIT_MLIR_NEW_UNREACHABLE,
  ZJIT_MLIR_NEW_SIDE_EXIT,
};

/* A function under construction, then the same function optimized. */
typedef struct zjit_mlir_function zjit_mlir_function;

/* `vm` answers questions about the Ruby objects that the function mentions. */
zjit_mlir_function *zjit_mlir_function_new(const zjit_mlir_vm *vm,
                                           int has_ever_inlined);
void zjit_mlir_function_free(zjit_mlir_function *function);

/* Say where the builtin class behind a C global such as `rb_cInteger` is. */
void zjit_mlir_set_builtin(zjit_mlir_function *function, const char *name,
                           size_t name_length, uint64_t klass);

/* Append a block with the given parameters. All blocks have to be there before
 * the first operation is, and the first one is the entries block. */
void zjit_mlir_add_block(zjit_mlir_function *function,
                         const uint32_t *param_ids,
                         const zjit_mlir_type *param_types, size_t num_params);

/* Append an operation to a block. Its operands have to exist already, which
 * they do if blocks are filled in reverse post-order. Returns 0 on success. */
int zjit_mlir_add_op(zjit_mlir_function *function, uint32_t block,
                     const zjit_mlir_op *op);

/* Run the pass pipeline and describe the resulting function in `*result`,
 * which stays valid until the function is freed. Returns 0 on success;
 * otherwise the caller's function is to be considered untouched and
 * zjit_mlir_error says what went wrong.
 *
 * The description is a sequence of integers. A value is the id of the
 * instruction defining it, or -(K+1) for the K-th operation that the passes
 * created.
 *
 *   <number of new operations> <number of blocks> <number of replacements>
 *   per block, in layout order:
 *     <block> <nparams> <param>... <nops>
 *     per operation:
 *       <def> <new op kind> <noperands> <value>... <nsuccessors> (<block> <nargs>)... <a> <b>
 *   per replacement, in order:
 *     <replaced value> <value that took its place>
 *
 * <def> is the operation's own id, in the same form as a value. <new op kind>
 * is a zjit_mlir_new_op for new operations and -1 otherwise. For a new Const,
 * <a> is its zjit_mlir_const_kind and <b> its value; for a new SideExit, <a>
 * is the id of the guard it takes the place of.
 *
 * ZJIT has data keyed by instruction (profiles), hence the replacements:
 * either side of one may no longer be in the function.
 */
int zjit_mlir_optimize(zjit_mlir_function *function, const int64_t **result,
                       size_t *length);

const char *zjit_mlir_error(const zjit_mlir_function *function);

#ifdef __cplusplus
}
#endif

#endif /* ZJIT_IN_PROCESS_H */
