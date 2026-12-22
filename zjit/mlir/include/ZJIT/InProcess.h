/*===- InProcess.h - C entry point for running the passes inside ZJIT -----===*
 *
 * libzjit-mlir exports these so that ZJIT (Rust) can dlopen it and run the
 * ported passes on a function it is compiling.
 *
 *===----------------------------------------------------------------------===*/

#ifndef ZJIT_IN_PROCESS_H
#define ZJIT_IN_PROCESS_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Parse `text` (one module holding one `zjit.func`, as ZJIT prints it), run
 * the pass pipeline and describe the resulting function in `*out`.
 *
 * Returns 0 on success. Otherwise `*out` is an error message and the function
 * is to be considered untouched. Either way `*out` is to be released with
 * zjit_mlir_free.
 *
 * The result is line based. Blocks appear in layout order, each followed by
 * its operations:
 *
 *   B <block> <nparams> <param>...
 *   O <name> <def> <noperands> <value>... <nsuccessors> (<block> <nargs>)... (<key> <value>)...
 *
 * <block> is the position of the block in the input and a value is one of
 *   v<N>      the result of the input op whose `id` attribute is N
 *   p<B>.<I>  parameter I (in the input) of block B
 *   n<K>      the result of the K-th op created by the passes
 * <def> says which op this is: v<N> for the input op with `id` N, n<K> for a
 * new op with a result and `-` for a new op without one. New ops are described
 * by key/value pairs: `kind` and `value` for Const, and `from` for a SideExit
 * that takes the place of the guard with `id` <value>.
 */
int zjit_mlir_optimize(const char *text, size_t length, char **out);

void zjit_mlir_free(char *out);

#ifdef __cplusplus
}
#endif

#endif /* ZJIT_IN_PROCESS_H */
