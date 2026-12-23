//! Leaving generated code for the interpreter.
//!
//! A side exit in generated code is an `llvm.experimental.patchpoint` call to [zjit_exit_thunk],
//! which hands every register to [zjit_exit_handler]. The handler finds out which exit it is from
//! the return address, and where the values that the interpreter needs are from the stack map
//! that LLVM wrote for that call. It rebuilds the interpreter's frames and then has the thunk
//! continue at the place in the function that returns `Qundef`.
//!
//! A `PatchPoint` is the same thing with the call left out: LLVM reserves room for it and still
//! writes the stack map. Invalidating the assumption writes the call into that room.

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::RwLock;

use crate::cruby::*;
use crate::hir::SideExitReason;
use crate::options::get_option;
use crate::payload::JITFrame;
use crate::stats::{counter_ptr, exit_counter_ptr, exit_counter_ptr_for_opcode, Counter};

/// The size of the code that calls [zjit_exit_thunk] in a side exit
#[cfg(target_arch = "aarch64")]
pub const EXIT_CALL_BYTES: usize = 16;
#[cfg(target_arch = "x86_64")]
pub const EXIT_CALL_BYTES: usize = 13;

/// The room that a `PatchPoint` reserves: enough for a call to the function's trampoline
/// to [zjit_exit_thunk]. Functions run through many of these, so they are as small as can be.
#[cfg(target_arch = "aarch64")]
pub const PATCH_POINT_BYTES: usize = 4;
#[cfg(target_arch = "x86_64")]
pub const PATCH_POINT_BYTES: usize = 5;

/// The size of a trampoline to [zjit_exit_thunk]
#[cfg(target_arch = "aarch64")]
pub const TRAMPOLINE_BYTES: usize = 16;
#[cfg(target_arch = "x86_64")]
pub const TRAMPOLINE_BYTES: usize = 14;

/// Index of the return address into generated code among what the thunk saves
#[cfg(target_arch = "aarch64")]
const RETURN_ADDRESS_INDEX: usize = 30;
#[cfg(target_arch = "x86_64")]
const RETURN_ADDRESS_INDEX: usize = 16;

/// Registers that the call sequence itself uses, so they can't hold a value for the handler
#[cfg(target_arch = "aarch64")]
const CALL_SCRATCH_REGS: &[u16] = &[16, 17, 30];
#[cfg(target_arch = "x86_64")]
const CALL_SCRATCH_REGS: &[u16] = &[11];

/// Save the registers, indexed by their DWARF numbers, and call [zjit_exit_handler] with them.
/// Then continue where it says to, with the native stack as it was before the call to the thunk
/// and with the first saved register, which holds return values, as the handler left it. Nothing
/// that the handler clobbers is restored: where we continue only returns from the function.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn zjit_exit_thunk() {
    core::arch::naked_asm!(
        "sub sp, sp, #272",
        "stp x0, x1, [sp, #0]",
        "stp x2, x3, [sp, #16]",
        "stp x4, x5, [sp, #32]",
        "stp x6, x7, [sp, #48]",
        "stp x8, x9, [sp, #64]",
        "stp x10, x11, [sp, #80]",
        "stp x12, x13, [sp, #96]",
        "stp x14, x15, [sp, #112]",
        "stp x16, x17, [sp, #128]",
        "stp x18, x19, [sp, #144]",
        "stp x20, x21, [sp, #160]",
        "stp x22, x23, [sp, #176]",
        "stp x24, x25, [sp, #192]",
        "stp x26, x27, [sp, #208]",
        "stp x28, x29, [sp, #224]",
        "str x30, [sp, #240]",
        "add x16, sp, #272",
        "str x16, [sp, #248]",
        "mov x0, sp",
        "bl {handler}",
        "mov x16, x0",
        "ldr x0, [sp, #0]",
        "add sp, sp, #272",
        "br x16",
        handler = sym zjit_exit_handler,
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn zjit_exit_thunk() {
    core::arch::naked_asm!(
        "sub rsp, 136",
        "mov [rsp + 0], rax",
        "mov [rsp + 8], rdx",
        "mov [rsp + 16], rcx",
        "mov [rsp + 24], rbx",
        "mov [rsp + 32], rsi",
        "mov [rsp + 40], rdi",
        "mov [rsp + 48], rbp",
        "lea rax, [rsp + 144]",
        "mov [rsp + 56], rax",
        "mov [rsp + 64], r8",
        "mov [rsp + 72], r9",
        "mov [rsp + 80], r10",
        "mov [rsp + 88], r11",
        "mov [rsp + 96], r12",
        "mov [rsp + 104], r13",
        "mov [rsp + 112], r14",
        "mov [rsp + 120], r15",
        "mov rax, [rsp + 136]",
        "mov [rsp + 128], rax",
        "mov rdi, rsp",
        "call {handler}",
        "mov rcx, rax",
        "mov rax, [rsp + 0]",
        "add rsp, 136",
        "mov [rsp], rcx",
        "ret",
        handler = sym zjit_exit_handler,
    )
}

/// Call the generated function `func` with its first four arguments. Generated functions keep
/// no register for their caller and take arguments in registers of their own, so this saves
/// what C expects to survive a call and puts the arguments where LLVM's `preserve_none`
/// convention has them.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn zjit_enter(ec: EcPtr, cfp: CfpPtr, sp: *mut VALUE, selector: usize, func: *const u8) -> VALUE {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-176]!",
        "mov x29, sp",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "stp x23, x24, [sp, #48]",
        "stp x25, x26, [sp, #64]",
        "stp x27, x28, [sp, #80]",
        "stp d8, d9, [sp, #96]",
        "stp d10, d11, [sp, #112]",
        "stp d12, d13, [sp, #128]",
        "stp d14, d15, [sp, #144]",
        "mov x20, x0",
        "mov x21, x1",
        "mov x22, x2",
        "mov x23, x3",
        "blr x4",
        "ldp x19, x20, [sp, #16]",
        "ldp x21, x22, [sp, #32]",
        "ldp x23, x24, [sp, #48]",
        "ldp x25, x26, [sp, #64]",
        "ldp x27, x28, [sp, #80]",
        "ldp d8, d9, [sp, #96]",
        "ldp d10, d11, [sp, #112]",
        "ldp d12, d13, [sp, #128]",
        "ldp d14, d15, [sp, #144]",
        "ldp x29, x30, [sp], #176",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn zjit_enter(ec: EcPtr, cfp: CfpPtr, sp: *mut VALUE, selector: usize, func: *const u8) -> VALUE {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "sub rsp, 8",
        "mov r12, rdi",
        "mov r13, rsi",
        "mov r14, rdx",
        "mov r15, rcx",
        "call r8",
        "add rsp, 8",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

/// The address of [zjit_exit_thunk]
pub fn exit_thunk_addr() -> usize {
    zjit_exit_thunk as *const () as usize
}

/// The machine code of a trampoline: a jump to [zjit_exit_thunk] from anywhere, which leaves the
/// return address of the call to the trampoline in place.
pub fn trampoline_bytes() -> [u8; TRAMPOLINE_BYTES] {
    let target = exit_thunk_addr() as u64;
    let mut bytes = [0; TRAMPOLINE_BYTES];
    #[cfg(target_arch = "aarch64")]
    {
        bytes[0..4].copy_from_slice(&0x58000050u32.to_le_bytes()); // ldr x16, #8
        bytes[4..8].copy_from_slice(&0xD61F0200u32.to_le_bytes()); // br x16
        bytes[8..16].copy_from_slice(&target.to_le_bytes());
    }
    #[cfg(target_arch = "x86_64")]
    {
        bytes[0..6].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]); // jmp [rip + 0]
        bytes[6..14].copy_from_slice(&target.to_le_bytes());
    }
    bytes
}

/// The machine code that calls the trampoline at `trampoline` from a patch point at `patch_point`
pub fn patch_point_call_bytes(patch_point: usize, trampoline: usize) -> [u8; PATCH_POINT_BYTES] {
    #[cfg(target_arch = "aarch64")]
    {
        let offset = trampoline as i64 - patch_point as i64;
        assert!(offset % 4 == 0 && (-(1 << 27)..(1 << 27)).contains(&offset), "the trampoline should be within reach of the patch point");
        (0x94000000u32 | ((offset >> 2) as u32 & 0x03ff_ffff)).to_le_bytes() // bl trampoline
    }
    #[cfg(target_arch = "x86_64")]
    {
        let offset = trampoline as i64 - (patch_point + PATCH_POINT_BYTES) as i64;
        let offset = i32::try_from(offset).expect("the trampoline should be within reach of the patch point");
        let mut bytes = [0; PATCH_POINT_BYTES];
        bytes[0] = 0xE8; // call trampoline
        bytes[1..5].copy_from_slice(&offset.to_le_bytes());
        bytes
    }
}

/// The trampolines in generated code, in address order. Each function that has patch points
/// ends with one.
static TRAMPOLINES: RwLock<Vec<usize>> = RwLock::new(Vec::new());

/// Remember the trampoline that a function ends with
pub fn register_trampoline(address: usize) {
    let mut trampolines = TRAMPOLINES.write().unwrap();
    let index = trampolines.partition_point(|&trampoline| trampoline < address);
    trampolines.insert(index, address);
}

/// The trampoline of the function that the patch point at `patch_point` is in
pub fn trampoline_for(patch_point: usize) -> usize {
    let trampolines = TRAMPOLINES.read().unwrap();
    let index = trampolines.partition_point(|&trampoline| trampoline < patch_point);
    *trampolines.get(index).expect("a function with patch points ends with a trampoline")
}

/// Where a stack map says a value is
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Location {
    /// In a register
    Register(u16),
    /// The value is the register plus an offset
    Direct(u16, i32),
    /// In memory, at the register plus an offset
    Indirect(u16, i32),
    Constant(u64),
}

impl Location {
    unsafe fn read(self, regs: *const u64) -> u64 {
        unsafe {
            match self {
                Location::Register(reg) => *regs.add(reg as usize),
                Location::Direct(reg, offset) => (*regs.add(reg as usize)).wrapping_add(offset as i64 as u64),
                Location::Indirect(reg, offset) => {
                    let address = (*regs.add(reg as usize)).wrapping_add(offset as i64 as u64);
                    *(address as *const u64)
                }
                Location::Constant(value) => value,
            }
        }
    }
}

/// A record of an `llvm.experimental.stackmap` or `llvm.experimental.patchpoint`
#[derive(Debug)]
pub struct StackMapRecord {
    pub id: u64,
    /// Offset of the instruction from the start of the function
    pub offset: u32,
    pub locations: Vec<Location>,
}

/// Parse a `__llvm_stackmaps` section (version 3) that describes one function.
pub fn parse_stack_maps(bytes: &[u8]) -> Result<Vec<StackMapRecord>, String> {
    struct Reader<'a> { bytes: &'a [u8], pos: usize }
    impl Reader<'_> {
        fn take(&mut self, n: usize) -> Result<&[u8], String> {
            let slice = self.bytes.get(self.pos..self.pos + n).ok_or("truncated stack maps")?;
            self.pos += n;
            Ok(slice)
        }
        fn u8(&mut self) -> Result<u8, String> { Ok(self.take(1)?[0]) }
        fn u16(&mut self) -> Result<u16, String> { Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap())) }
        fn u32(&mut self) -> Result<u32, String> { Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
        fn u64(&mut self) -> Result<u64, String> { Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap())) }
        fn align8(&mut self) { self.pos = self.pos.next_multiple_of(8); }
    }

    let mut records = vec![];
    if bytes.is_empty() {
        return Ok(records);
    }
    let mut reader = Reader { bytes, pos: 0 };
    let version = reader.u8()?;
    if version != 3 {
        return Err(format!("stack map version {version}"));
    }
    reader.take(3)?;
    let num_functions = reader.u32()?;
    let num_constants = reader.u32()?;
    let num_records = reader.u32()?;
    if num_functions != 1 {
        return Err(format!("stack maps for {num_functions} functions"));
    }
    reader.take(24 * num_functions as usize)?;
    let mut constants = vec![];
    for _ in 0..num_constants {
        constants.push(reader.u64()?);
    }
    for _ in 0..num_records {
        let id = reader.u64()?;
        let offset = reader.u32()?;
        reader.u16()?;
        let num_locations = reader.u16()?;
        let mut locations = vec![];
        for _ in 0..num_locations {
            let kind = reader.u8()?;
            reader.u8()?;
            let size = reader.u16()?;
            let reg = reader.u16()?;
            reader.u16()?;
            let offset = reader.u32()? as i32;
            let location = match kind {
                1 => Location::Register(reg),
                2 => Location::Direct(reg, offset),
                3 => Location::Indirect(reg, offset),
                4 => Location::Constant(offset as i64 as u64),
                5 => Location::Constant(*constants.get(offset as usize).ok_or("bad stack map constant")?),
                _ => return Err(format!("stack map location kind {kind}")),
            };
            if matches!(location, Location::Register(_) | Location::Indirect(..)) && size != 8 {
                return Err(format!("stack map location of {size} bytes"));
            }
            if let Location::Register(reg) | Location::Direct(reg, _) | Location::Indirect(reg, _) = location {
                if reg as usize > 31 || CALL_SCRATCH_REGS.contains(&reg) {
                    return Err(format!("stack map location in register {reg}"));
                }
            }
            locations.push(location);
        }
        reader.align8();
        reader.u16()?;
        let num_live_outs = reader.u16()?;
        reader.take(4 * num_live_outs as usize)?;
        reader.align8();
        records.push(StackMapRecord { id, offset, locations });
    }
    Ok(records)
}

/// Something the interpreter needs that the handler puts in a native stack slot
#[derive(Clone, Copy, Debug)]
pub enum Capture {
    /// The value at this index among the values the call keeps alive
    Live(usize),
    /// The object in this slot of the oopmap
    Oop(*const VALUE),
}

/// The values that every exit keeps alive, before the ones that go in the interpreter's frames
pub const EXIT_LIVE_EC: usize = 0;
pub const EXIT_LIVE_CFP: usize = 1;
pub const EXIT_LIVE_SP: usize = 2;
pub const EXIT_LIVE_BASE: usize = 3;
pub const EXIT_FIXED_LIVES: usize = 4;

/// Where the handler finds a value that it puts in a native stack slot. A function has
/// about one of these per exit and value that the interpreter needs, so it's one word:
/// a kind in the low byte, a register in the next two, and an offset or an index into
/// [ExitSite::wide] in the high half.
#[derive(Clone, Copy, Debug)]
pub struct Source(u64);

/// A value that the handler puts in a native stack slot, that isn't in a register or in memory
#[derive(Clone, Copy, Debug)]
pub enum WideSource {
    Constant(u64),
    /// The object in this slot of the oopmap
    Oop(*const VALUE),
}

impl Source {
    const REGISTER: u64 = 0;
    const DIRECT: u64 = 1;
    const INDIRECT: u64 = 2;
    const WIDE: u64 = 3;

    fn new(kind: u64, reg: u16, payload: u32) -> Source {
        Source(kind | (reg as u64) << 8 | (payload as u64) << 32)
    }

    /// Pack the captures of an exit, given where the values that its call keeps alive are
    pub fn pack(captures: &[Capture], locations: &[Location]) -> (Box<[Source]>, Box<[WideSource]>) {
        let mut wide = vec![];
        let mut push_wide = |source: WideSource| {
            wide.push(source);
            Source::new(Source::WIDE, 0, wide.len() as u32 - 1)
        };
        let sources = captures.iter().map(|capture| match *capture {
            Capture::Live(index) => match locations[EXIT_FIXED_LIVES + index] {
                Location::Register(reg) => Source::new(Source::REGISTER, reg, 0),
                Location::Direct(reg, offset) => Source::new(Source::DIRECT, reg, offset as u32),
                Location::Indirect(reg, offset) => Source::new(Source::INDIRECT, reg, offset as u32),
                Location::Constant(value) => push_wide(WideSource::Constant(value)),
            },
            Capture::Oop(oop) => push_wide(WideSource::Oop(oop)),
        }).collect();
        (sources, wide.into_boxed_slice())
    }

    unsafe fn read(self, regs: *const u64, wide: &[WideSource]) -> u64 {
        let reg = (self.0 >> 8) as u16;
        let payload = (self.0 >> 32) as u32;
        let location = match self.0 & 0xff {
            Source::REGISTER => Location::Register(reg),
            Source::DIRECT => Location::Direct(reg, payload as i32),
            Source::INDIRECT => Location::Indirect(reg, payload as i32),
            _ => return match wide[payload as usize] {
                WideSource::Constant(value) => value,
                WideSource::Oop(oop) => unsafe { (*oop).as_u64() },
            },
        };
        unsafe { location.read(regs) }
    }
}

/// What [zjit_exit_handler] needs to know about one exit
pub struct ExitSite {
    pub reason: SideExitReason,
    /// Whether to count the exit by its reason
    pub count_reason: bool,
    /// The number of values on the operand stack of the frame that exits
    pub vm_stack_size: usize,
    /// The inlining depth of the frame that exits
    pub frame_depth: usize,
    /// The slot of the frame area that the first of `sources` goes in. The rest follow it.
    pub capture_base: i32,
    /// What to put in the frame area, for the JITFrame's stack map to refer to
    pub sources: Box<[Source]>,
    /// The sources that don't fit in a [Source]
    pub wide: Box<[WideSource]>,
    /// The JITFrame that describes the frame that exits
    pub jit_frame: *const JITFrame,
    /// The reason, if the exit is to be recorded for `--zjit-trace-exits`
    pub trace_reason: Option<CString>,
    /// The oopmap slot of the ISEQ to recompile, if the exit asks for that
    pub recompile: Option<*const VALUE>,
    /// Where the values that every exit keeps alive are
    pub fixed: [Location; EXIT_FIXED_LIVES],
    /// Where in the function to continue, to return Qundef from it
    pub resume: usize,
}

// Exit sites are immutable once registered, and what they point to lives forever.
unsafe impl Send for ExitSite {}
unsafe impl Sync for ExitSite {}

/// Exit sites by the address that the call to the thunk returns to
static EXIT_SITES: RwLock<Option<HashMap<usize, &'static ExitSite>>> = RwLock::new(None);

/// Make [zjit_exit_handler] recognize the call that returns to `return_addr`
pub fn register_exit_site(return_addr: usize, site: ExitSite) {
    let site: &'static ExitSite = Box::leak(Box::new(site));
    let mut sites = EXIT_SITES.write().unwrap();
    sites.get_or_insert_with(HashMap::new).insert(return_addr, site);
}

/// Called by [zjit_exit_thunk] with the registers as they were at the call to the thunk.
/// Return the address to continue at.
extern "C" fn zjit_exit_handler(regs: *mut u64) -> usize {
    let return_addr = unsafe { *regs.add(RETURN_ADDRESS_INDEX) } as usize;
    let site: &'static ExitSite = {
        let sites = EXIT_SITES.read().unwrap();
        match sites.as_ref().and_then(|sites| sites.get(&return_addr)) {
            Some(site) => site,
            None => {
                drop(sites);
                panic!("ZJIT: exit from unknown code at {return_addr:#x}");
            }
        }
    };

    unsafe {
        let live = |index: usize| site.fixed[index].read(regs);
        let ec = live(EXIT_LIVE_EC) as EcPtr;
        let cfp = live(EXIT_LIVE_CFP) as CfpPtr;
        let sp = live(EXIT_LIVE_SP) as *mut VALUE;
        let base = live(EXIT_LIVE_BASE) as *mut u64;

        if site.count_reason {
            *exit_counter_ptr(site.reason) += 1;
            if let SideExitReason::UnhandledYARVInsn(opcode) = site.reason {
                *exit_counter_ptr_for_opcode(opcode) += 1;
            }
        }

        // The interpreter's operand stack ends here
        (*cfp).sp = sp.add(site.vm_stack_size);

        // Put what the stack map of the JITFrame refers to where it says it is
        for (index, source) in site.sources.iter().enumerate() {
            *base.sub(site.capture_base as usize + index) = source.read(regs, &site.wide);
        }
        *base.sub(site.frame_depth + 1) = site.jit_frame as u64;

        if let Some(reason) = &site.trace_reason {
            crate::state::rb_zjit_record_exit_stack(reason.as_ptr());
        }
        if let Some(iseq) = site.recompile {
            crate::codegen::exit_recompile(*iseq);
        }
        if get_option!(stats) || !get_option!(no_exit_counting) {
            *counter_ptr(Counter::side_exit_count) += 1;
        }

        rb_zjit_materialize_frames(ec, cfp);

        // We continue right after a call in the function whose result the function returns
        *regs = Qundef.as_u64();
    }
    site.resume
}

unsafe extern "C" {
    pub fn rb_zjit_materialize_frames(ec: EcPtr, cfp: CfpPtr);
}
