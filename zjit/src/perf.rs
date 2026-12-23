//! Linux perf(1) [annotations](https://github.com/torvalds/linux/blob/v7.2/tools/perf/Documentation/jit-interface.txt) that help to symbolicate generated code.

use crate::backend::CodeBlock;
use crate::cruby::{IseqPtr, iseq_get_location};
use crate::options::{get_option, PerfMap};
use crate::options::debug;
use crate::virtualmem::CodePtr;

/// Register a non-empty code range under `symbol_name` in the perf map.
pub(crate) fn register_range(cb: &CodeBlock, symbol_name: String, start: CodePtr, end: CodePtr) {
    let start_ptr = start.raw_addr(cb);
    let end_ptr = end.raw_addr(cb);
    if start_ptr < end_ptr {
        register(symbol_name, start_ptr, end_ptr - start_ptr);
    }
}

/// Register the code emitted from `start` through the current write pointer
/// under `symbol_name` in the perf map, if perf output is enabled.
pub(crate) fn register_current_code_range(cb: &CodeBlock, symbol_name: &str, start: CodePtr) {
    if get_option!(perf).is_some() {
        register_range(cb, symbol_name.to_string(), start, cb.get_write_ptr());
    }
}

/// Register an ISEQ code range when ISEQ perf output is enabled.
pub(crate) fn register_current_iseq_range(cb: &CodeBlock, iseq: IseqPtr, start: CodePtr) {
    if get_option!(perf) == Some(PerfMap::ISEQ) {
        register_range(cb, iseq_get_location(iseq, 0), start, cb.get_write_ptr());
    }
}

/// Write an entry to the perf map in /tmp.
fn register(symbol_name: String, start_ptr: usize, code_size: usize) {
    use std::io::Write;
    let perf_map = format!("/tmp/perf-{}.map", std::process::id());
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&perf_map) else {
        debug!("Failed to open perf map file: {perf_map}");
        return;
    };
    let mut file = std::io::BufWriter::new(file);
    let Ok(_) = writeln!(file, "{start_ptr:#x} {code_size:#x} ZJIT: {symbol_name}") else {
        debug!("Failed to write {symbol_name} to perf map file: {perf_map}");
        return;
    };
}
