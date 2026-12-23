//! The code generator in libzjit-mlir (see zjit/mlir/include/ZJIT/Codegen.h), which builds a
//! function in MLIR's LLVM dialect and has LLVM turn it into machine code.

use std::ffi::{c_char, c_int, c_void, CStr, CString};

/// `zjit_cg_function` in Codegen.h
#[repr(C)]
pub struct CgFunction {
    _opaque: [u8; 0],
}

/// `zjit_cg_value`, `zjit_cg_block` and `zjit_cg_var` in Codegen.h
pub type CgValue = i32;
pub type CgBlock = i32;
pub type CgVar = i32;

/// `zjit_cg_code` in Codegen.h
#[repr(C)]
pub struct CgCode {
    pub entry: *const u8,
    pub bytes: *const u8,
    pub arena_used: usize,
    pub stackmaps: *const u8,
    pub stackmaps_size: usize,
}

pub const BINOP_ADD: c_int = 0;
pub const BINOP_SUB: c_int = 1;
pub const BINOP_MUL: c_int = 2;
pub const BINOP_AND: c_int = 3;
pub const BINOP_OR: c_int = 4;
pub const BINOP_XOR: c_int = 5;
pub const BINOP_SHL: c_int = 6;
pub const BINOP_ASHR: c_int = 7;
pub const BINOP_LSHR: c_int = 8;

pub const ICMP_EQ: c_int = 0;
pub const ICMP_NE: c_int = 1;
pub const ICMP_SLT: c_int = 2;
pub const ICMP_SLE: c_int = 3;
pub const ICMP_SGT: c_int = 4;
pub const ICMP_SGE: c_int = 5;
pub const ICMP_ULT: c_int = 6;
pub const ICMP_ULE: c_int = 7;
pub const ICMP_UGT: c_int = 8;
pub const ICMP_UGE: c_int = 9;

pub const DUMP_MLIR: c_int = 0;
pub const DUMP_LLVM: c_int = 1;
pub const DUMP_ASM: c_int = 2;

macro_rules! cg_library {
    ($( $field:ident = $symbol:literal : fn($($arg:ident : $ty:ty),*) $(-> $ret:ty)?; )+) => {
        /// The `zjit_cg_*` functions of libzjit-mlir
        pub struct CgLibrary {
            $( pub $field: unsafe extern "C" fn($($arg: $ty),*) $(-> $ret)?, )+
        }

        impl CgLibrary {
            fn load(path: &CStr) -> CgLibrary {
                const RTLD_NOW: c_int = 2;
                let handle = unsafe { dlopen(path.as_ptr(), RTLD_NOW) };
                if handle.is_null() {
                    panic!("ZJIT: could not load {path:?}, which generates machine code. Build it in zjit/mlir or point --zjit-mlir at it.");
                }
                let symbol = |name: &CStr| {
                    let address = unsafe { dlsym(handle, name.as_ptr()) };
                    if address.is_null() {
                        panic!("ZJIT: {path:?} does not define {name:?}");
                    }
                    address
                };
                unsafe {
                    CgLibrary {
                        $( $field: std::mem::transmute::<*mut c_void, _>(symbol($symbol)), )+
                    }
                }
            }
        }
    };
}

cg_library! {
    function_new = c"zjit_cg_function_new": fn(name: *const c_char, num_params: c_int, fixed_frame_slots: c_int) -> *mut CgFunction;
    function_free = c"zjit_cg_function_free": fn(f: *mut CgFunction);
    error = c"zjit_cg_error": fn(f: *const CgFunction) -> *const c_char;
    param = c"zjit_cg_param": fn(f: *mut CgFunction, index: c_int) -> CgValue;
    block_new = c"zjit_cg_block_new": fn(f: *mut CgFunction) -> CgBlock;
    block_add_param = c"zjit_cg_block_add_param": fn(f: *mut CgFunction, block: CgBlock) -> CgValue;
    set_block = c"zjit_cg_set_block": fn(f: *mut CgFunction, block: CgBlock);
    constant = c"zjit_cg_const": fn(f: *mut CgFunction, value: i64) -> CgValue;
    binop = c"zjit_cg_binop": fn(f: *mut CgFunction, kind: c_int, bits: c_int, left: CgValue, right: CgValue) -> CgValue;
    overflow = c"zjit_cg_overflow": fn(f: *mut CgFunction, kind: c_int, bits: c_int, left: CgValue, right: CgValue, result: *mut CgValue) -> CgValue;
    bswap = c"zjit_cg_bswap": fn(f: *mut CgFunction, bits: c_int, value: CgValue) -> CgValue;
    icmp = c"zjit_cg_icmp": fn(f: *mut CgFunction, pred: c_int, bits: c_int, left: CgValue, right: CgValue) -> CgValue;
    select = c"zjit_cg_select": fn(f: *mut CgFunction, cond: CgValue, if_true: CgValue, if_false: CgValue) -> CgValue;
    load = c"zjit_cg_load": fn(f: *mut CgFunction, base: CgValue, disp: i64, bits: c_int, sign_extend: c_int) -> CgValue;
    store = c"zjit_cg_store": fn(f: *mut CgFunction, base: CgValue, disp: i64, bits: c_int, value: CgValue);
    call = c"zjit_cg_call": fn(f: *mut CgFunction, callee: CgValue, args: *const CgValue, num_args: c_int) -> CgValue;
    call_jit = c"zjit_cg_call_jit": fn(f: *mut CgFunction, callee: CgValue, args: *const CgValue, num_args: c_int, pinned: *mut CgValue) -> CgValue;
    set_jit_cc = c"zjit_cg_set_jit_cc": fn(f: *mut CgFunction);
    call_jit_patchable = c"zjit_cg_call_jit_patchable": fn(f: *mut CgFunction, id: i64, num_bytes: c_int, args: *const CgValue, num_args: c_int, live: *const CgValue, num_live: c_int, pinned: *mut CgValue) -> CgValue;
    return_address = c"zjit_cg_return_address": fn(f: *mut CgFunction) -> CgValue;
    var_new = c"zjit_cg_var_new": fn(f: *mut CgFunction) -> CgVar;
    var_get = c"zjit_cg_var_get": fn(f: *mut CgFunction, var: CgVar) -> CgValue;
    var_set = c"zjit_cg_var_set": fn(f: *mut CgFunction, var: CgVar, value: CgValue);
    alloc_stack = c"zjit_cg_alloc_stack": fn(f: *mut CgFunction, num_slots: c_int) -> CgValue;
    frame_base = c"zjit_cg_frame_base": fn(f: *mut CgFunction) -> CgValue;
    home_slot = c"zjit_cg_home_slot": fn(f: *mut CgFunction, value: CgValue) -> i32;
    frame_slot_new = c"zjit_cg_frame_slot_new": fn(f: *mut CgFunction) -> i32;
    frame_slots = c"zjit_cg_frame_slots": fn(f: *const CgFunction) -> i32;
    br = c"zjit_cg_br": fn(f: *mut CgFunction, dest: CgBlock, args: *const CgValue, num_args: c_int);
    cond_br = c"zjit_cg_cond_br": fn(f: *mut CgFunction, cond: CgValue, if_true: CgBlock, true_args: *const CgValue, num_true_args: c_int, if_false: CgBlock, false_args: *const CgValue, num_false_args: c_int);
    switch = c"zjit_cg_switch": fn(f: *mut CgFunction, value: CgValue, otherwise: CgBlock, cases: *const CgBlock, num_cases: c_int);
    ret = c"zjit_cg_ret": fn(f: *mut CgFunction, value: CgValue);
    ret_jit = c"zjit_cg_ret_jit": fn(f: *mut CgFunction, value: CgValue, pinned: *const CgValue);
    abort = c"zjit_cg_abort": fn(f: *mut CgFunction);
    breakpoint = c"zjit_cg_breakpoint": fn(f: *mut CgFunction);
    patchpoint = c"zjit_cg_patchpoint": fn(f: *mut CgFunction, id: i64, num_bytes: c_int, target: i64, live: *const CgValue, num_live: c_int);
    patchpoint_value = c"zjit_cg_patchpoint_value": fn(f: *mut CgFunction, id: i64, num_bytes: c_int, target: i64, live: *const CgValue, num_live: c_int, pinned: *mut CgValue) -> CgValue;
    stackmap = c"zjit_cg_stackmap": fn(f: *mut CgFunction, id: i64, live: *const CgValue, num_live: c_int);
    compile = c"zjit_cg_compile": fn(f: *mut CgFunction, scratch_slots: c_int, opt_level: c_int, arena: *mut u8, arena_size: usize, code: *mut CgCode) -> c_int;
    keep_dumps = c"zjit_cg_keep_dumps": fn(f: *mut CgFunction);
    dump = c"zjit_cg_dump": fn(f: *mut CgFunction, what: c_int) -> *const c_char;
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// Where libzjit-mlir is: `--zjit-mlir`, or `ZJIT_MLIR`, or where zjit/mlir builds it.
fn library_path() -> CString {
    if let Some(path) = crate::options::get_option_ref!(mlir) {
        return path.clone();
    }
    if let Some(path) = std::env::var_os("ZJIT_MLIR") {
        use std::os::unix::ffi::OsStringExt;
        if let Ok(path) = CString::new(path.into_vec()) {
            return path;
        }
    }
    let extension = if cfg!(target_os = "macos") { "dylib" } else { "so" };
    CString::new(format!("{}/mlir/build/libzjit-mlir.{extension}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

impl CgLibrary {
    /// The code generator. ZJIT has no other way to make machine code, so failing to load it is fatal.
    pub fn get() -> &'static CgLibrary {
        static LIBRARY: std::sync::OnceLock<CgLibrary> = std::sync::OnceLock::new();
        LIBRARY.get_or_init(|| CgLibrary::load(&library_path()))
    }
}

/// How hard LLVM tries: `ZJIT_LLVM_OPT=0..3`
pub fn opt_level() -> c_int {
    static LEVEL: std::sync::OnceLock<c_int> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        std::env::var("ZJIT_LLVM_OPT").ok()
            .and_then(|level| level.parse::<c_int>().ok())
            .map_or(2, |level| level.clamp(0, 3))
    })
}
