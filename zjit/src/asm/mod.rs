//! Model for creating generating textual assembler code.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::rc::Rc;
use std::cell::RefCell;
use std::mem;
use crate::state::rb_zjit_compiling_p;
use crate::stats::CompileError;
use crate::virtualmem::*;

// Lots of manual vertical alignment in there that rustfmt doesn't handle well.
#[rustfmt::skip]
#[cfg(target_arch = "x86_64")]
pub mod x86_64;
#[cfg(target_arch = "aarch64")]
pub mod arm64;

/// Index to a label created by cb.new_label()
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub struct Label(pub usize);

/// Name of a label, used for printing. It is `Copy` so that creating a label doesn't allocate.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
pub enum LabelName {
    /// Label of a LIR basic block lowered from an HIR basic block
    Block(crate::hir::BlockId, crate::backend::lir::BlockId),
    /// Label with a fixed name
    Static(&'static str),
}

impl From<&'static str> for LabelName {
    fn from(name: &'static str) -> Self {
        LabelName::Static(name)
    }
}

impl fmt::Display for LabelName {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            LabelName::Block(hir_block_id, lir_block_id) => write!(f, "{hir_block_id}_{lir_block_id}"),
            LabelName::Static(name) => write!(f, "{name}"),
        }
    }
}

/// The object that knows how to encode the branch instruction.
type BranchEncoder = Box<dyn Fn(&mut CodeBlock, i64, i64) -> Result<(), ()>>;

/// Reference to an ASM label
pub struct LabelRef {
    // Position in the code block where the label reference exists
    pos: usize,

    // Label which this refers to
    label: Label,

    /// The number of bytes that this label reference takes up in the memory.
    /// It's necessary to know this ahead of time so that when we come back to
    /// patch it it takes the same amount of space.
    num_bytes: usize,

    /// The object that knows how to encode the branch instruction.
    encode: BranchEncoder,
}

/// Block of memory into which instructions can be assembled
pub struct CodeBlock {
    // Memory for storing the encoded instructions
    mem_block: Rc<RefCell<VirtualMem>>,

    // Memory block size
    mem_size: usize,

    // Current writing position
    write_pos: usize,

    // Table of registered label addresses
    label_addrs: Vec<usize>,

    // Table of registered label names
    label_names: Vec<LabelName>,

    // References to labels
    label_refs: Vec<LabelRef>,

    // A switch for keeping comments. They take up memory.
    keep_comments: bool,

    // Comments for assembly instructions, if that feature is enabled
    asm_comments: BTreeMap<usize, Vec<String>>,

    // Set if the CodeBlock is unable to output some instructions,
    // for example, when there is not enough space or when a jump
    // target is too far away.
    dropped_bytes: bool,

    /// Writes at or past this position are dropped. Equal to `mem_size` except while
    /// [Self::place_code] is trying to fit code into a free chunk.
    write_limit: usize,

    /// Free chunks of previously-used code memory below the frontier, as `start => end`
    /// (exclusive) positions. Chunks never overlap or touch: [Self::free_code] coalesces
    /// neighbours, and a chunk that reaches the frontier lowers the frontier instead.
    ///
    /// The frontier (the bump pointer) is `write_pos` whenever no placement or
    /// [Self::with_write_ptr] is in progress.
    free_chunks: BTreeMap<usize, usize>,

    /// When Some, [Self::place_code] allocates from `free_chunks` before the frontier and
    /// logs every range it hands out here, so that the code can be freed with its owner.
    owned_allocs: Option<Vec<Range<usize>>>,

    /// The range written by the last [Self::place_code], for disassembly dumps.
    last_placed: Option<Range<usize>>,
}

/// Free chunks smaller than this are not worth keeping track of. A placement that would
/// leave a smaller tail takes the whole chunk instead.
const MIN_FREE_CHUNK_BYTES: usize = 32;

/// How many free chunks [CodeBlock::place_code] tries (smallest first) before falling back
/// to the largest chunk and then the frontier. Each attempt re-runs the emitter.
const MAX_PLACEMENT_ATTEMPTS: usize = 8;

impl CodeBlock {
    /// Make a new CodeBlock
    pub fn new(mem_block: Rc<RefCell<VirtualMem>>, keep_comments: bool) -> Self {
        let mem_size = mem_block.borrow().virtual_region_size();
        Self {
            mem_block,
            mem_size,
            write_pos: 0,
            label_addrs: Vec::new(),
            label_names: Vec::new(),
            label_refs: Vec::new(),
            keep_comments,
            asm_comments: BTreeMap::new(),
            dropped_bytes: false,
            write_limit: mem_size,
            free_chunks: BTreeMap::new(),
            owned_allocs: None,
            last_placed: None,
        }
    }

    /// Size of the region in bytes that we have allocated physical memory for.
    pub fn mapped_region_size(&self) -> usize {
        self.mem_block.borrow().mapped_region_size()
    }

    /// Size of the region in bytes where writes could be attempted.
    pub fn virtual_region_size(&self) -> usize {
        self.mem_size
    }

    /// Add an assembly comment if the feature is on.
    pub fn add_comment(&mut self, comment: &str) {
        if !self.keep_comments {
            return;
        }

        let cur_ptr = self.get_write_ptr().raw_addr(self);

        // If there's no current list of comments for this line number, add one.
        let this_line_comments = self.asm_comments.entry(cur_ptr).or_default();

        // Unless this comment is the same as the last one at this same line, add it.
        if this_line_comments.last().map(String::as_str) != Some(comment) {
            this_line_comments.push(comment.to_string());
        }
    }

    pub fn comments_at(&self, pos: usize) -> Option<&Vec<String>> {
        self.asm_comments.get(&pos)
    }

    pub fn get_write_pos(&self) -> usize {
        self.write_pos
    }

    pub fn write_mem(&self, write_ptr: CodePtr, byte: u8) -> Result<(), WriteError> {
        self.mem_block.borrow_mut().write_byte(write_ptr, byte)
    }

    /// Get a (possibly dangling) direct pointer to the current write position
    pub fn get_write_ptr(&self) -> CodePtr {
        self.get_ptr(self.write_pos)
    }

    /// Set the current write position from a pointer
    pub fn set_write_ptr(&mut self, code_ptr: CodePtr) {
        let pos = code_ptr.as_offset() - self.mem_block.borrow().start_ptr().as_offset();
        self.write_pos = pos.try_into().unwrap();
    }

    /// Invoke a callback with write_ptr temporarily adjusted to a given address
    pub fn with_write_ptr(&mut self, code_ptr: CodePtr, callback: impl Fn(&mut CodeBlock)) -> Range<CodePtr> {
        // Temporarily update the write_pos. Ignore the dropped_bytes flag at the old address.
        let old_write_pos = self.write_pos;
        let old_dropped_bytes = self.dropped_bytes;
        // Rewriting existing code never allocates, so suspend placement while we do it.
        let old_owned_allocs = self.owned_allocs.take();
        let old_write_limit = mem::replace(&mut self.write_limit, self.mem_size);
        self.set_write_ptr(code_ptr);
        self.dropped_bytes = false;

        // Invoke the callback
        callback(self);

        // Build a code range modified by the callback
        let ret = code_ptr..self.get_write_ptr();

        // Restore the original write_pos and dropped_bytes flag.
        self.dropped_bytes = old_dropped_bytes;
        self.write_pos = old_write_pos;
        self.owned_allocs = old_owned_allocs;
        self.write_limit = old_write_limit;
        ret
    }

    /// Get a (possibly dangling) direct pointer into the executable memory block
    pub fn get_ptr(&self, offset: usize) -> CodePtr {
        self.mem_block.borrow().start_ptr().add_bytes(offset)
    }

    /// Write a single byte at the current position.
    pub fn write_byte(&mut self, byte: u8) {
        if self.write_pos >= self.write_limit {
            // Out of room in the chunk place_code() is trying to fill
            self.dropped_bytes = true;
            return;
        }
        let write_ptr = self.get_write_ptr();
        // TODO: check has_capacity()
        if self.mem_block.borrow_mut().write_byte(write_ptr, byte).is_ok() {
            self.write_pos += 1;
        } else {
            self.dropped_bytes = true;
        }
    }

    /// Write multiple bytes starting from the current position.
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_byte(*byte);
        }
    }

    /// Write an integer over the given number of bits at the current position.
    pub fn write_int(&mut self, val: u64, num_bits: u32) {
        assert!(num_bits > 0);
        assert!(num_bits % 8 == 0);

        // Switch on the number of bits
        match num_bits {
            8 => self.write_byte(val as u8),
            16 => self.write_bytes(&[(val & 0xff) as u8, ((val >> 8) & 0xff) as u8]),
            32 => self.write_bytes(&[
                (val & 0xff) as u8,
                ((val >> 8) & 0xff) as u8,
                ((val >> 16) & 0xff) as u8,
                ((val >> 24) & 0xff) as u8,
            ]),
            _ => {
                let mut cur = val;

                // Write out the bytes
                for _byte in 0..(num_bits / 8) {
                    self.write_byte((cur & 0xff) as u8);
                    cur >>= 8;
                }
            }
        }
    }

    /// Check if bytes have been dropped (unwritten because of insufficient space)
    pub fn has_dropped_bytes(&self) -> bool {
        self.dropped_bytes
    }

    /// Forget that we ran out of memory, e.g. because code GC freed some.
    pub fn clear_dropped_bytes(&mut self) {
        self.dropped_bytes = false;
    }

    /// True if there's no room for new code: the frontier can't grow and the free list
    /// is empty.
    pub fn out_of_memory(&self) -> bool {
        self.dropped_bytes && self.free_chunks.is_empty()
    }

    /// Set dropped_bytes to false if the current zjit_alloc_bytes() + code_region_size
    /// + page_size is below --zjit-mem-size.
    pub fn update_dropped_bytes(&mut self) {
        if self.mem_block.borrow().can_allocate() {
            self.dropped_bytes = false;

            // Memory is available again, so let the interpreter resume
            // triggering compilation.
            unsafe { rb_zjit_compiling_p = true; }
        }
    }

    /// Start logging the code ranges [Self::place_code] allocates, so they can be given
    /// back with [Self::free_code] when their owner (an ISEQ version) dies. Returns the
    /// previous log, which must be passed to [Self::end_owned_allocs].
    pub fn begin_owned_allocs(&mut self) -> Option<Vec<Range<usize>>> {
        self.owned_allocs.replace(vec![])
    }

    /// Stop logging allocations and return the ranges allocated since the matching
    /// [Self::begin_owned_allocs].
    pub fn end_owned_allocs(&mut self, previous: Option<Vec<Range<usize>>>) -> Vec<Range<usize>> {
        mem::replace(&mut self.owned_allocs, previous).expect("end_owned_allocs without begin_owned_allocs")
    }

    /// Emit one unit of code (one `Assembler::compile`) somewhere in the code region.
    ///
    /// Outside of an owned-allocation session this just emits at the frontier, as ZJIT
    /// always has. Inside one, this is a deliberately simple malloc: we don't know the
    /// size of the code up front and the emitter is not relocatable, so we try free chunks
    /// smallest-first and re-run `emit` until the code fits (best fit by trial), then fall
    /// back to the frontier. `emit` must be re-runnable and must not commit side effects
    /// unless it succeeds; the backends' emit phase qualifies since PosMarkers only fire
    /// on success. Placement time is traded for space.
    pub fn place_code<T>(&mut self, mut emit: impl FnMut(&mut CodeBlock) -> Result<T, CompileError>) -> Result<T, CompileError> {
        let frontier = self.write_pos;
        if self.owned_allocs.is_none() || self.free_chunks.is_empty() {
            let result = emit(self);
            if result.is_ok() {
                self.last_placed = Some(frontier..self.write_pos);
                if let Some(log) = self.owned_allocs.as_mut() {
                    log.push(frontier..self.write_pos);
                }
            }
            return result;
        }

        // Candidate chunks: smallest first, capped, plus the largest one as a last resort.
        let mut candidates: Vec<(usize, usize)> = self.free_chunks.iter().map(|(&start, &end)| (start, end)).collect();
        candidates.sort_by_key(|&(start, end)| (end - start, start));
        let largest = *candidates.last().unwrap();
        candidates.truncate(MAX_PLACEMENT_ATTEMPTS);
        if candidates.last() != Some(&largest) {
            candidates.push(largest);
        }

        let saved_dropped_bytes = self.dropped_bytes;
        let mut min_size = 0;
        for (start, end) in candidates {
            if end - start < min_size {
                continue;
            }
            self.write_pos = start;
            self.write_limit = end;
            self.dropped_bytes = false;
            let result = emit(self);
            let used_end = self.write_pos;
            let overflowed = self.dropped_bytes;

            // Go back to the frontier no matter what happened
            self.write_pos = frontier;
            self.write_limit = self.mem_size;
            self.dropped_bytes = saved_dropped_bytes;

            match result {
                Ok(value) if !overflowed => {
                    // Take the chunk and give back the tail if it's big enough to matter
                    self.free_chunks.remove(&start);
                    let used = if end - used_end >= MIN_FREE_CHUNK_BYTES {
                        self.free_chunks.insert(used_end, end);
                        start..used_end
                    } else {
                        start..end
                    };
                    if crate::state::ZJITState::has_instance() {
                        crate::stats::incr_counter_by(crate::stats::Counter::code_gc_reused_bytes, (used.end - used.start) as u64);
                    }
                    self.last_placed = Some(start..used_end);
                    self.owned_allocs.as_mut().unwrap().push(used);
                    return Ok(value);
                }
                Ok(_) | Err(CompileError::OutOfMemory) => {
                    // Didn't fit. The code is bigger than this chunk, so skip anything smaller.
                    self.remove_comments_in(start..end);
                    min_size = end - start + 1;
                }
                Err(err) => return Err(err),
            }
        }

        // Nothing in the free list fits. Bump allocate.
        let result = emit(self);
        if result.is_ok() {
            self.last_placed = Some(frontier..self.write_pos);
            self.owned_allocs.as_mut().unwrap().push(frontier..self.write_pos);
        }
        result
    }

    /// Range written by the last successful [Self::place_code], if any.
    pub fn take_last_placed(&mut self) -> Option<Range<usize>> {
        self.last_placed.take()
    }

    /// Return a range previously handed out by [Self::place_code] to the free list. The
    /// caller guarantees nothing will execute, patch, or point into it anymore.
    pub fn free_code(&mut self, range: Range<usize>) {
        assert!(range.start <= range.end && range.end <= self.write_pos, "freeing code past the frontier: {range:?}");
        if range.is_empty() {
            return;
        }

        // Make stray jumps into freed code trap instead of running stale or reused code.
        let trap_byte = if cfg!(target_arch = "x86_64") { 0x1E } else { 0x00 };
        {
            let mut mem_block = self.mem_block.borrow_mut();
            for pos in range.clone() {
                let ptr = mem_block.start_ptr().add_bytes(pos);
                let _ = mem_block.write_byte(ptr, trap_byte);
            }
        }
        self.remove_comments_in(range.clone());

        // Insert, coalescing with neighbours
        let (mut start, mut end) = (range.start, range.end);
        if let Some((&prev_start, &prev_end)) = self.free_chunks.range(..start).next_back() {
            assert!(prev_end <= start, "double free of code: {range:?} overlaps {prev_start}..{prev_end}");
            if prev_end == start {
                self.free_chunks.remove(&prev_start);
                start = prev_start;
            }
        }
        if let Some((&next_start, _)) = self.free_chunks.range(start..).next() {
            assert!(next_start >= end, "double free of code: {range:?} overlaps chunk at {next_start}");
        }
        if let Some(next_end) = self.free_chunks.remove(&end) {
            end = next_end;
        }

        if end == self.write_pos {
            // The chunk reaches the frontier: lower the frontier instead.
            self.write_pos = start;
        } else {
            self.free_chunks.insert(start, end);
        }
    }

    /// Total bytes in the free list
    pub fn free_code_bytes(&self) -> usize {
        self.free_chunks.iter().map(|(start, end)| end - start).sum()
    }

    /// Number of chunks in the free list
    pub fn free_code_chunks(&self) -> usize {
        self.free_chunks.len()
    }

    /// Drop assembly comments attached to addresses in a given range of positions.
    fn remove_comments_in(&mut self, range: Range<usize>) {
        if self.asm_comments.is_empty() {
            return;
        }
        let start = self.get_ptr(range.start).raw_addr(self);
        let end = self.get_ptr(range.end).raw_addr(self);
        let doomed: Vec<usize> = self.asm_comments.range(start..end).map(|(&addr, _)| addr).collect();
        for addr in doomed {
            self.asm_comments.remove(&addr);
        }
    }

    /// Allocate a new label with a given name
    pub fn new_label(&mut self, name: impl Into<LabelName>) -> Label {
        let name = name.into();
        if let LabelName::Static(name) = name {
            assert!(!name.contains(' '), "use underscores in label names, not spaces");
        }

        // This label doesn't have an address yet
        self.label_addrs.push(0);
        self.label_names.push(name);

        Label(self.label_addrs.len() - 1)
    }

    /// Write a label at the current address
    pub fn write_label(&mut self, label: Label) {
        self.label_addrs[label.0] = self.write_pos;
    }

    // Add a label reference at the current write position
    pub fn label_ref(&mut self, label: Label, num_bytes: usize, encode: impl Fn(&mut CodeBlock, i64, i64) -> Result<(), ()> + 'static) {
        assert!(label.0 < self.label_addrs.len());

        // Keep track of the reference
        self.label_refs.push(LabelRef { pos: self.write_pos, label, num_bytes, encode: Box::new(encode) });

        // Move past however many bytes the instruction takes up.
        // Reserve the bytes by writing them rather than by moving the cursor
        // over them. Pages are mapped on first write, so a cursor bump alone
        // leaves a page that cannot be mapped.
        const RESERVED: [u8; 16] = [0; 16];
        assert!(num_bytes <= RESERVED.len(), "label reference wants {num_bytes} bytes");
        self.write_bytes(&RESERVED[..num_bytes]);
    }

    // Link internal label references
    pub fn link_labels(&mut self) -> Result<(), ()> {
        let orig_pos = self.write_pos;
        let mut link_result = Ok(());

        // For each label reference
        for label_ref in mem::take(&mut self.label_refs) {
            let ref_pos = label_ref.pos;
            let label_idx = label_ref.label.0;
            assert!(ref_pos < self.mem_size);

            let label_addr = self.label_addrs[label_idx];
            assert!(label_addr < self.mem_size);

            self.write_pos = ref_pos;
            let encode_result = (label_ref.encode.as_ref())(self, (ref_pos + label_ref.num_bytes) as i64, label_addr as i64);
            link_result = link_result.and(encode_result);

            // Verify number of bytes written when the callback returns Ok
            if encode_result.is_ok() {
                assert_eq!(self.write_pos, ref_pos + label_ref.num_bytes, "label_ref \
                    callback didn't write number of bytes it claimed to write upfront");
            }
        }

        self.write_pos = orig_pos;

        // Clear the label positions and references
        self.label_addrs.clear();
        self.label_names.clear();
        assert!(self.label_refs.is_empty());

        link_result
    }

    /// Convert a Label to CodePtr
    pub fn resolve_label(&self, label: Label) -> CodePtr {
        self.get_ptr(self.label_addrs[label.0])
    }

    pub fn clear_labels(&mut self) {
        self.label_addrs.clear();
        self.label_names.clear();
        self.label_refs.clear();
    }

    /// Make all the code in the region executable. Call this at the end of a write session.
    pub fn mark_all_writable(&mut self) {
        self.mem_block.borrow_mut().mark_all_writable();
    }

    pub fn mark_all_executable(&mut self) {
        self.mem_block.borrow_mut().mark_all_executable();
    }

    /// Call a func with the disasm of generated code for testing
    #[allow(unused_variables)]
    #[cfg(all(test, feature = "disasm"))]
    pub fn disasm(&self) -> String {
        let start_addr = self.get_ptr(0).raw_addr(self);
        let end_addr = self.get_write_ptr().raw_addr(self);
        crate::disasm::disasm_addr_range(self, start_addr, end_addr)
    }

    /// Return the hex dump of generated code for testing
    #[cfg(test)]
    pub fn hexdump(&self) -> String {
        format!("{:x}", self)
    }
}

/// Run assert_snapshot! only if cfg!(feature = "disasm").
/// $actual can be not only `cb.disasm()` but also `disasms!(cb1, cb2, ...)`.
#[cfg(test)]
#[macro_export]
macro_rules! assert_disasm_snapshot {
    ($actual: expr, @$($tt: tt)*) => {{
        #[cfg(feature = "disasm")]
        assert_snapshot!($actual, @$($tt)*)
    }};
}

/// Combine multiple cb.disasm() results to match all of them at once, which allows
/// us to avoid running the set of zjit-test -> zjit-test-update multiple times.
#[cfg(all(test, feature = "disasm"))]
#[macro_export]
macro_rules! disasms {
    ($( $cb:expr ),+ $(,)?) => {{
        crate::disasms_with!("", $( $cb ),+)
    }};
}

/// Basically `disasms!` but allows a non-"" delimiter, such as "\n"
#[cfg(all(test, feature = "disasm"))]
#[macro_export]
macro_rules! disasms_with {
    ($join:expr, $( $cb:expr ),+ $(,)?) => {{
        vec![$( $cb.disasm() ),+].join($join)
    }};
}

/// Combine multiple cb.hexdump() results to match all of them at once, which allows
/// us to avoid running the set of zjit-test -> zjit-test-update multiple times.
#[cfg(test)]
#[macro_export]
macro_rules! hexdumps {
    ($( $cb:expr ),+ $(,)?) => {{
        vec![$( $cb.hexdump() ),+].join("\n")
    }};
}

/// Produce hex string output from the bytes in a code block
impl fmt::LowerHex for CodeBlock {
    fn fmt(&self, fmtr: &mut fmt::Formatter) -> fmt::Result {
        for pos in 0..self.write_pos {
            let mem_block = &*self.mem_block.borrow();
            let byte = unsafe { mem_block.start_ptr().raw_ptr(mem_block).add(pos).read() };
            fmtr.write_fmt(format_args!("{byte:02x}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
impl CodeBlock {
    /// Stubbed CodeBlock for testing. Can't execute generated code.
    pub fn new_dummy() -> Self {
        const DEFAULT_MEM_SIZE: usize = 1024 * 1024;
        CodeBlock::new_dummy_sized(DEFAULT_MEM_SIZE)
    }

    pub fn new_dummy_sized(mem_size: usize) -> Self {
        use crate::virtualmem::*;
        let virt_mem = VirtualMem::alloc(mem_size, None);
        Self::new(Rc::new(RefCell::new(virt_mem)), false)
    }
}

impl crate::virtualmem::CodePtrBase for CodeBlock {
    fn base_ptr(&self) -> std::ptr::NonNull<u8> {
        self.mem_block.borrow().base_ptr()
    }
}

/// Compute the number of bits needed to encode a signed value
pub fn imm_num_bits(imm: i64) -> u8
{
    // Compute the smallest size this immediate fits in
    if imm >= i8::MIN.into() && imm <= i8::MAX.into() {
        return 8;
    }
    if imm >= i16::MIN.into() && imm <= i16::MAX.into() {
        return 16;
    }
    if imm >= i32::MIN.into() && imm <= i32::MAX.into() {
        return 32;
    }

    64
}

/// Compute the number of bits needed to encode an unsigned value
pub fn uimm_num_bits(uimm: u64) -> u8
{
    // Compute the smallest size this immediate fits in
    if uimm <= u8::MAX.into() {
        return 8;
    }
    else if uimm <= u16::MAX.into() {
        return 16;
    }
    else if uimm <= u32::MAX.into() {
        return 32;
    }

    64
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn test_imm_num_bits()
    {
        assert_eq!(imm_num_bits(i8::MIN.into()), 8);
        assert_eq!(imm_num_bits(i8::MAX.into()), 8);

        assert_eq!(imm_num_bits(i16::MIN.into()), 16);
        assert_eq!(imm_num_bits(i16::MAX.into()), 16);

        assert_eq!(imm_num_bits(i32::MIN.into()), 32);
        assert_eq!(imm_num_bits(i32::MAX.into()), 32);

        assert_eq!(imm_num_bits(i64::MIN), 64);
        assert_eq!(imm_num_bits(i64::MAX), 64);
    }

    #[test]
    fn test_uimm_num_bits() {
        assert_eq!(uimm_num_bits(u8::MIN.into()), 8);
        assert_eq!(uimm_num_bits(u8::MAX.into()), 8);

        assert_eq!(uimm_num_bits(((u8::MAX as u16) + 1).into()), 16);
        assert_eq!(uimm_num_bits(u16::MAX.into()), 16);

        assert_eq!(uimm_num_bits(((u16::MAX as u32) + 1).into()), 32);
        assert_eq!(uimm_num_bits(u32::MAX.into()), 32);

        assert_eq!(uimm_num_bits((u32::MAX as u64) + 1), 64);
        assert_eq!(uimm_num_bits(u64::MAX), 64);
    }

    /// Emitter for place_code() tests that writes `n` nops
    fn emit_nops(n: usize) -> impl FnMut(&mut CodeBlock) -> Result<(), CompileError> {
        move |cb| {
            for _ in 0..n {
                cb.write_byte(0x90);
            }
            if cb.has_dropped_bytes() { Err(CompileError::OutOfMemory) } else { Ok(()) }
        }
    }

    #[test]
    fn test_code_free_list() {
        let mut cb = CodeBlock::new_dummy();
        let prev = cb.begin_owned_allocs();
        for n in [100, 200, 300, 400] {
            cb.place_code(emit_nops(n)).unwrap();
        }
        assert_eq!(cb.end_owned_allocs(prev), vec![0..100, 100..300, 300..600, 600..1000]);

        // A free chunk at the frontier lowers the frontier instead
        cb.free_code(100..300);
        cb.free_code(600..1000);
        assert_eq!(cb.get_write_pos(), 600);
        assert_eq!((cb.free_code_chunks(), cb.free_code_bytes()), (1, 200));

        let prev = cb.begin_owned_allocs();
        cb.place_code(emit_nops(150)).unwrap(); // fits the 200-byte chunk, leaving a 50-byte tail
        cb.place_code(emit_nops(250)).unwrap(); // fits nothing in the free list
        cb.place_code(emit_nops(40)).unwrap();  // fits the tail exactly enough to take all of it
        assert_eq!(cb.end_owned_allocs(prev), vec![100..250, 600..850, 250..300]);
        assert_eq!(cb.free_code_bytes(), 0);

        // Best fit: the smallest chunk that fits wins (and the 10-byte tail isn't kept)
        cb.free_code(0..100);
        cb.free_code(300..600);
        let prev = cb.begin_owned_allocs();
        cb.place_code(emit_nops(90)).unwrap();
        assert_eq!(cb.end_owned_allocs(prev), vec![0..100]);

        // Neighbours coalesce
        cb.free_code(0..100);
        cb.free_code(100..250);
        cb.free_code(250..300);
        assert_eq!((cb.free_code_chunks(), cb.free_code_bytes()), (1, 600));

        // Without an owned-allocation session, code goes to the frontier as before
        let frontier = cb.get_write_pos();
        cb.place_code(emit_nops(10)).unwrap();
        assert_eq!(cb.get_write_pos(), frontier + 10);
        assert_eq!(cb.free_code_bytes(), 600);
    }

    #[test]
    fn test_label_ref_at_an_unmappable_page_sets_dropped_bytes() {
        // Two pages of address space, but a memory limit that only lets
        // the first page be mapped.
        let page_size = unsafe { crate::cruby::rb_jit_get_page_size() } as usize;
        let limit = crate::stats::zjit_alloc_bytes() + page_size + page_size / 2;
        let virt_mem = VirtualMem::alloc(2 * page_size, Some(limit));
        let mut cb = CodeBlock::new(Rc::new(RefCell::new(virt_mem)), false);

        // Fill the mappable page up to 2 bytes below its end, so that
        // a 5-byte jump reservation straddles into the unmappable page.
        for _ in 0..(page_size - 2) {
            cb.write_byte(0x90);
        }
        assert!(!cb.has_dropped_bytes(), "the first page must map");

        // label_ref() must reserve its bytes by writing them, so that the
        // unmappable page surfaces as dropped_bytes here, where the caller
        // still reads it and turns it into CompileError::OutOfMemory.
        let label = cb.new_label("over_the_page_boundary");
        cb.label_ref(label, 5, |cb, _, _| {
            cb.write_bytes(&[0; 5]);
            Ok(())
        });
        cb.write_label(label);

        // Mirror what compile_with_regs does after emit. It calls link_labels()
        // only if emit did not go OOM. This reproduces an assertion failure in
        // link_labels() when dropped_bytes isn't updated properly.
        if !cb.has_dropped_bytes() {
            cb.link_labels().unwrap();
        }
        assert!(cb.has_dropped_bytes(), "the reservation must discover the unmappable page");
    }
}
