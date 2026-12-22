//! Export HIR as MLIR in the `zjit` dialect (see zjit/mlir).
//!
//! `--zjit-dump-mlir=<dir>` writes each function twice per optimization pipeline iteration: once
//! before the VM-independent passes run (`.in.mlir`) and once after (`.out.mlir`). The files are
//! in MLIR's generic operation syntax, so they parse without the dialect being registered.
//!
//! The type lattice consults the live VM (`class_of`, `rb_class_inherited_p`, addresses of
//! builtin classes). A tool reading these files runs out of process, so each module also carries
//! a `zjit.runtime` attribute with the VM facts that the function's types depend on.

use std::collections::BTreeSet;
use std::ffi::{c_char, c_int, c_void};
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::hir_type::Specialization;

/// Number of `Function::optimize` calls that have dumped MLIR so far.
static SEQUENCE: AtomicUsize = AtomicUsize::new(0);

/// Builtin classes that the tables in hir_type.inc.rs refer to, by the name of their C global.
macro_rules! builtin_classes {
    ($($name:ident),* $(,)?) => {
        [$((stringify!($name), &raw const crate::cruby::$name)),*]
    };
}

fn builtin_classes() -> [(&'static str, *const VALUE); 17] {
    builtin_classes![
        rb_cArray, rb_cBasicObject, rb_cClass, rb_cFalseClass, rb_cFloat, rb_cHash, rb_cInteger,
        rb_cModule, rb_cNilClass, rb_cNumeric, rb_cObject, rb_cRange, rb_cRegexp, rb_cSet,
        rb_cString, rb_cSymbol, rb_cTrueClass,
    ]
}

/// Destination for the MLIR dumps of one `Function::optimize` call.
pub struct MlirDump {
    /// `<dir>/<pid>-<seq>-<iseq name>`, to which `.<iteration>.{in,out}.mlir` is appended.
    path_prefix: PathBuf,
}

impl MlirDump {
    /// Return a dump destination for `fun` if `--zjit-dump-mlir` is on.
    pub fn new(fun: &Function) -> Option<MlirDump> {
        let dir = crate::options::get_option_ref!(dump_mlir)?;
        let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name: String = function_name(fun).chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c } else { '_' })
            .take(80)
            .collect();
        Some(MlirDump { path_prefix: dir.join(format!("{}-{seq:05}-{name}", std::process::id())) })
    }

    /// Write `fun` as it is now. `stage` is `in` or `out`.
    pub fn write(&self, fun: &Function, iteration: usize, stage: &str, has_ever_inlined: bool) {
        let mut path = self.path_prefix.clone().into_os_string();
        path.push(format!(".{iteration}.{stage}.mlir"));
        let text = MlirPrinter::new(fun).print(has_ever_inlined);
        if let Err(e) = std::fs::write(&path, text) {
            eprintln!("Failed to write '{}': {e}", PathBuf::from(path).display());
        }
    }
}

fn function_name(fun: &Function) -> String {
    if fun.iseq.is_null() {
        String::from("<manual>")
    } else {
        iseq_get_location(fun.iseq, 0)
    }
}

/// Quote `s` as an MLIR string literal.
fn quote(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 2);
    result.push('"');
    for byte in s.bytes() {
        match byte {
            b'"' => result.push_str("\\\""),
            b'\\' => result.push_str("\\\\"),
            b'\n' => result.push_str("\\n"),
            b'\t' => result.push_str("\\t"),
            0x20..=0x7e => result.push(byte as char),
            // MLIR spells any other byte as two hex digits
            _ => write!(result, "\\{byte:02X}").unwrap(),
        }
    }
    result.push('"');
    result
}

/// The name of the enum variant, taken from the `Debug` output of a value.
fn variant_name(debug: &str) -> &str {
    let end = debug.find([' ', '{', '(']).unwrap_or(debug.len());
    &debug[..end]
}

/// Whether the `Debug` output of an instruction whose operands are all `InsnId(0)` mentions
/// anything other than operands.
fn has_payload(debug: &str) -> bool {
    let rest = debug[variant_name(debug).len()..]
        .replace("InsnId(0)", "")
        .replace("Some()", "")
        .replace("None", "");
    // What remains of an operand-only instruction is field names and punctuation
    let mut field_name = String::new();
    for c in rest.chars() {
        if c.is_alphanumeric() || c == '_' {
            field_name.push(c);
        } else if c == ':' {
            field_name.clear();
        } else if matches!(c, ' ' | '{' | '}' | '[' | ']' | '(' | ')' | ',') {
            if !field_name.is_empty() { return true; }
        } else {
            return true;
        }
    }
    !field_name.is_empty()
}

/// The inverse of `variant_name` and `const_bits` for the constants that the passes create.
fn const_from_bits(kind: &str, bits: i64) -> Option<Const> {
    match kind {
        "Value" => Some(Const::Value(VALUE(bits as usize))),
        "CBool" => Some(Const::CBool(bits != 0)),
        "CInt64" => Some(Const::CInt64(bits)),
        "CShape" => Some(Const::CShape(ShapeId(bits as u32))),
        _ => None,
    }
}

fn const_bits(val: Const) -> i64 {
    match val {
        Const::Value(v) => v.0 as i64,
        Const::CBool(v) => v as i64,
        Const::CInt8(v) => v as i64,
        Const::CInt16(v) => v as i64,
        Const::CInt32(v) => v as i64,
        Const::CInt64(v) => v,
        Const::CUInt8(v) => v as i64,
        Const::CUInt16(v) => v as i64,
        Const::CUInt32(v) => v as i64,
        Const::CAttrIndex(v) => v as i64,
        Const::CShape(v) => v.0 as i64,
        Const::CUInt64(v) => v as i64,
        Const::CPtr(v) => v as i64,
        Const::CDouble(v) => v.to_bits() as i64,
    }
}

struct MlirPrinter<'a> {
    fun: &'a Function,
    /// Print for libzjit-mlir rather than for a file: tag each operation with the `id` of its
    /// instruction and leave out the fields that only this side needs. The instruction stays
    /// behind in the `Function` and is picked up again by `Function::import_mlir`.
    in_process: bool,
    /// Every type printed so far, to know which VM facts to snapshot.
    types: Vec<Type>,
}

impl<'a> MlirPrinter<'a> {
    fn new(fun: &'a Function) -> Self {
        MlirPrinter { fun, in_process: false, types: vec![] }
    }

    fn resolve(&self, insn_id: InsnId) -> InsnId {
        self.fun.union_find.borrow().find_const(insn_id)
    }

    /// Print the type of the value that `insn_id` defines.
    fn value_type(&mut self, insn_id: InsnId) -> String {
        if matches!(self.fun.insns[insn_id], Insn::Snapshot { .. }) {
            return "!zjit.state".into();
        }
        self.type_attr(self.fun.type_of(insn_id))
    }

    fn type_attr(&mut self, ty: Type) -> String {
        self.types.push(ty);
        ty.print_mlir().to_string()
    }

    /// The attributes of the instruction at (already resolved) `insn_id`.
    fn attributes(&mut self, insn_id: InsnId) -> Vec<String> {
        let insn = &self.fun.insns[insn_id];
        let mut attrs = vec![];
        if self.in_process {
            attrs.push(format!("id = {}", insn_id.0));
        }
        let segments = |sizes: &[usize]| {
            let sizes: Vec<String> = sizes.iter().map(|size| size.to_string()).collect();
            format!("operandSegmentSizes = array<i32: {}>", sizes.join(", "))
        };
        let has_block_operand = |block: &Option<BlockHandler>| {
            matches!(block, Some(BlockHandler::BlockArgProc(_) | BlockHandler::SpecVal(_))) as usize
        };
        // Whether everything the instruction carries is covered by declared attributes
        let mut fully_declared = false;
        match insn {
            Insn::Const { val } => {
                attrs.push(format!("kind = {}", quote(variant_name(&format!("{val:?}")))));
                attrs.push(format!("value = {}", const_bits(*val)));
                fully_declared = true;
            }
            Insn::LoadField { offset, .. } | Insn::StoreField { offset, .. } => {
                attrs.push(format!("offset = {offset} : i32"));
            }
            Insn::GuardType { guard_type, .. } => {
                attrs.push(format!("guard_type = {}", self.type_attr(*guard_type)));
                fully_declared = true;
            }
            Insn::RefineType { new_type, .. } => {
                attrs.push(format!("new_type = {}", self.type_attr(*new_type)));
                fully_declared = true;
            }
            Insn::GuardBitEquals { expected, .. } => {
                attrs.push(format!("expected = {}", self.type_attr(Type::from_const(*expected))));
            }
            Insn::PatchPoint { invariant, .. } => {
                attrs.push(format!("invariant = {}", quote(&format!("{invariant:?}"))));
                fully_declared = true;
            }
            Insn::CCall { elidable, .. } => {
                attrs.push(format!("elidable = {elidable}"));
            }
            Insn::CCallWithFrame(data) => {
                attrs.push(format!("elidable = {}", data.elidable));
            }
            Insn::FixnumBitCheck { index, .. } => {
                attrs.push(format!("index = {index}"));
                fully_declared = true;
            }
            Insn::Snapshot { state } => {
                attrs.push(segments(&[state.stack.len(), state.locals.len(), state.caller.is_some() as usize]));
                if !self.in_process {
                    // FrameState's own Debug output would include the operands
                    let payload = format!(
                        "Snapshot {{ iseq: {:?}, insn_idx: {:?}, pc: {:?}, spilled_locals: {:?}, depth: {:?} }}",
                        state.iseq, state.insn_idx, state.pc, state.spilled_locals, state.depth,
                    );
                    attrs.push(format!("payload = {}", quote(&payload)));
                }
                fully_declared = true;
            }
            Insn::CondBranch { if_true, if_false, .. } | Insn::CondBranchTest { if_true, if_false, .. } => {
                attrs.push(segments(&[1, if_true.args.len(), if_false.args.len()]));
                fully_declared = true;
            }
            Insn::CondBranchHasType(data) => {
                attrs.push(format!("expected = {}", self.type_attr(data.expected)));
                attrs.push(segments(&[1, data.if_true.args.len(), data.if_false.args.len()]));
                fully_declared = true;
            }
            Insn::ArrayPackBuffer { elements, buffer, .. } => {
                attrs.push(segments(&[elements.len(), 1, buffer.is_some() as usize, 1]));
            }
            Insn::SendDirect(data) => {
                attrs.push(segments(&[1, data.args.len(), has_block_operand(&data.block), 1, 1]));
            }
            Insn::PushInlineFrame { block, captured, .. } => {
                attrs.push(segments(&[1, has_block_operand(block), 1, 1, captured.is_some() as usize]));
            }
            // Successors say everything there is to say
            Insn::Jump(_) | Insn::Entries { .. } => fully_declared = true,
            _ => {}
        }
        // The result type of these comes from their payload, not from the kind of instruction
        // or its operands. Recompute it rather than reading the flow-sensitive type, which is
        // Empty where type inference considers the block unreachable.
        if matches!(insn,
            Insn::Const { .. } | Insn::LoadArg { .. } | Insn::LoadSelf | Insn::LoadField { .. }
            | Insn::CCall { .. } | Insn::CCallWithFrame(_) | Insn::CCallVariadic(_)
            | Insn::InvokeBuiltin { .. } | Insn::Defined { .. } | Insn::DefinedIvar { .. }
            | Insn::ObjectAllocClass { .. }
        ) {
            let return_type = self.fun.infer_type(insn_id);
            attrs.push(format!("return_type = {}", self.type_attr(return_type)));
        }
        if !fully_declared && !self.in_process {
            // Everything else rides along as the Debug output of the instruction, minus its
            // operands so that it doesn't depend on how instructions are numbered.
            let mut payload = insn.clone();
            payload.for_each_operand_mut(|operand| *operand = InsnId(0));
            let payload = format!("{payload:?}");
            if has_payload(&payload) {
                attrs.push(format!("payload = {}", quote(&payload)));
            }
        }
        attrs
    }

    fn print_insn(&mut self, out: &mut String, insn_id: InsnId) {
        let insn_id = self.resolve(insn_id);
        let insn = &self.fun.insns[insn_id];
        let name = format!("{insn:?}");
        let name = variant_name(&name);

        let mut operands = vec![];
        insn.for_each_operand(|operand| operands.push(self.resolve(operand)));
        let successors: Vec<BlockId> = match insn {
            Insn::Jump(edge) => vec![edge.target],
            Insn::CondBranch { if_true, if_false, .. } | Insn::CondBranchTest { if_true, if_false, .. } =>
                vec![if_true.target, if_false.target],
            Insn::CondBranchHasType(data) => vec![data.if_true.target, data.if_false.target],
            Insn::Entries { targets } => targets.clone(),
            _ => vec![],
        };

        out.push_str("    ");
        if insn.has_output() {
            write!(out, "%v{} = ", insn_id.0).unwrap();
        }
        let operand_names: Vec<String> = operands.iter().map(|operand| format!("%v{}", operand.0)).collect();
        write!(out, "\"zjit.{name}\"({})", operand_names.join(", ")).unwrap();
        if !successors.is_empty() {
            let successors: Vec<String> = successors.iter().map(|block| format!("^bb{}", block.0)).collect();
            write!(out, "[{}]", successors.join(", ")).unwrap();
        }
        let attrs = self.attributes(insn_id);
        if !attrs.is_empty() {
            write!(out, " {{{}}}", attrs.join(", ")).unwrap();
        }
        let operand_types: Vec<String> = operands.iter().map(|&operand| self.value_type(operand)).collect();
        let result_type = if insn.has_output() { self.value_type(insn_id) } else { "()".into() };
        writeln!(out, " : ({}) -> {result_type}", operand_types.join(", ")).unwrap();
    }

    fn print(mut self, has_ever_inlined: bool) -> String {
        let fun = self.fun;
        let mut body = String::new();
        for block_id in fun.reverse_post_order() {
            write!(body, "  ^bb{}", block_id.0).unwrap();
            let params = &fun.blocks[block_id].params;
            if !params.is_empty() {
                let params: Vec<String> = params.iter()
                    .map(|&param| format!("%v{}: {}", param.0, self.value_type(param)))
                    .collect();
                write!(body, "({})", params.join(", ")).unwrap();
            }
            body.push_str(":\n");
            for &insn_id in &fun.blocks[block_id].insns {
                self.print_insn(&mut body, insn_id);
            }
        }

        let mut out = String::new();
        writeln!(out, "module attributes {{zjit.runtime = {}}} {{", self.runtime_facts()).unwrap();
        out.push_str("  \"zjit.func\"() ({\n");
        out.push_str(&body);
        writeln!(out, "  }}) {{name = {}, has_ever_inlined = {has_ever_inlined}}} : () -> ()",
            quote(&function_name(fun))).unwrap();
        out.push_str("}\n");
        out
    }

    /// Snapshot what the VM knows about the classes and objects that the printed types mention.
    /// Must not allocate or call into Ruby.
    fn runtime_facts(&self) -> String {
        let builtins = builtin_classes();
        if self.in_process {
            // libzjit-mlir asks the VM about objects as it goes
            let builtins: Vec<String> = builtins.iter()
                .map(|(name, class)| format!("{name} = {}", unsafe { **class }.0 as i64))
                .collect();
            return format!("{{builtins = {{{}}}}}", builtins.join(", "));
        }
        // Addresses of the objects to describe
        let mut objects: BTreeSet<usize> = BTreeSet::new();
        for (_, class) in builtins {
            objects.insert(unsafe { *class }.0);
        }
        for ty in &self.types {
            match ty.spec() {
                Specialization::Type(class) | Specialization::TypeExact(class) => {
                    objects.insert(class.0);
                }
                Specialization::Object(object) if !object.special_const_p() => {
                    objects.insert(object.0);
                    if let Some(class) = class_of(object) {
                        objects.insert(class.0);
                    }
                }
                _ => {}
            }
        }

        let is_class = |object: VALUE| {
            let builtin_type = object.builtin_type();
            builtin_type == RUBY_T_CLASS || builtin_type == RUBY_T_MODULE || builtin_type == RUBY_T_ICLASS
        };
        let classes: Vec<VALUE> = objects.iter().map(|&addr| VALUE(addr)).filter(|&object| is_class(object)).collect();

        let builtins: Vec<String> = builtins.iter()
            .map(|(name, class)| format!("{name} = {}", unsafe { **class }.0 as i64))
            .collect();
        let objects: Vec<String> = objects.iter().map(|&addr| {
            let object = VALUE(addr);
            let mut fields = vec![
                format!("addr = {}", addr as i64),
                format!("klass = {}", class_of(object).map_or(0, |class| class.0 as i64)),
                format!("is_class = {}", is_class(object)),
            ];
            if is_class(object) {
                if let Some(name) = class_name(object) {
                    fields.push(format!("name = {}", quote(&name)));
                }
                let ancestors: Vec<String> = classes.iter()
                    .filter(|&&other| object == other || unsafe { rb_class_inherited_p(object, other) } == Qtrue)
                    .map(|other| (other.0 as i64).to_string())
                    .collect();
                fields.push(format!("ancestors = [{}]", ancestors.join(", ")));
            }
            format!("{{{}}}", fields.join(", "))
        }).collect();
        format!("{{builtins = {{{}}}, objects = [{}]}}", builtins.join(", "), objects.join(", "))
    }
}

/// The class of a heap object, if it has one.
fn class_of(object: VALUE) -> Option<VALUE> {
    // Constants can be VM-internal objects such as iseqs, which use the class slot for
    // something else
    if object.builtin_type() == RUBY_T_IMEMO {
        return None;
    }
    // Prism hides some literals from the GC by clearing their class
    Some(object.class_of()).filter(|&class| class != VALUE(0))
}

/// The name of a class or module if it has one that can be read without allocating.
fn class_name(class: VALUE) -> Option<String> {
    if class.builtin_type() == RUBY_T_ICLASS || class.is_singleton_class() {
        return None;
    }
    let name = unsafe { rb_mod_name(class) };
    if name == Qnil {
        return None;
    }
    ruby_str_to_rust_string_result(name).ok()
}

/// libzjit-mlir (see zjit/mlir), loaded with `--zjit-mlir=<path>`.
struct MlirLibrary {
    optimize: unsafe extern "C" fn(text: *const u8, length: usize, vm: *const MlirVm, out: *mut *mut c_char) -> c_int,
    free: unsafe extern "C" fn(out: *mut c_char),
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

impl MlirLibrary {
    /// The library named by `--zjit-mlir`, if the option was given. Failing to load it is fatal:
    /// silently compiling with the Rust passes instead would defeat the point of the option.
    fn get() -> Option<&'static MlirLibrary> {
        static LIBRARY: std::sync::OnceLock<MlirLibrary> = std::sync::OnceLock::new();
        let path = crate::options::get_option_ref!(mlir)?;
        Some(LIBRARY.get_or_init(|| {
            const RTLD_NOW: c_int = 2;
            let handle = unsafe { dlopen(path.as_ptr(), RTLD_NOW) };
            if handle.is_null() {
                panic!("--zjit-mlir: could not load {path:?}");
            }
            let symbol = |name: &std::ffi::CStr| {
                let address = unsafe { dlsym(handle, name.as_ptr()) };
                if address.is_null() {
                    panic!("--zjit-mlir: {path:?} does not define {name:?}");
                }
                address
            };
            unsafe {
                MlirLibrary {
                    optimize: std::mem::transmute::<*mut c_void, _>(symbol(c"zjit_mlir_optimize")),
                    free: std::mem::transmute::<*mut c_void, _>(symbol(c"zjit_mlir_free")),
                }
            }
        }))
    }

    /// Run the pass pipeline on a function printed by `MlirPrinter`. See InProcess.h for the
    /// format of the result.
    fn optimize(&self, text: &str) -> Result<String, String> {
        let mut out: *mut c_char = std::ptr::null_mut();
        let status = unsafe { (self.optimize)(text.as_ptr(), text.len(), &VM, &mut out) };
        let result = unsafe { std::ffi::CStr::from_ptr(out) }.to_string_lossy().into_owned();
        unsafe { (self.free)(out) };
        if status == 0 { Ok(result) } else { Err(result) }
    }
}

/// `zjit_mlir_const` in InProcess.h.
#[repr(C)]
struct MlirConst {
    kind: u8,
    bits: i64,
    type_bits: u64,
    spec_kind: u8,
    spec_value: u64,
}

/// `zjit_mlir_vm` in InProcess.h: what libzjit-mlir asks the VM.
#[repr(C)]
struct MlirVm {
    class_of: extern "C" fn(object: u64) -> u64,
    class_relationship: extern "C" fn(class: u64, other: u64) -> c_int,
    fold: extern "C" fn(what: c_int, a: u64, b: i64, result: *mut MlirConst) -> c_int,
}

static VM: MlirVm = MlirVm { class_of: vm_class_of, class_relationship: vm_class_relationship, fold: vm_fold };

extern "C" fn vm_class_of(object: u64) -> u64 {
    class_of(VALUE(object as usize)).map_or(0, |class| class.0 as u64)
}

extern "C" fn vm_class_relationship(class: u64, other: u64) -> c_int {
    match VALUE(class as usize).is_subclass_of(VALUE(other as usize)) {
        ClassRelationship::Subclass => 0,
        ClassRelationship::Superclass => 1,
        ClassRelationship::NoRelation => 2,
    }
}

/// The folds in `Function::fold_constants` that look inside a Ruby object. `what` is a
/// `zjit_mlir_fold`.
extern "C" fn vm_fold(what: c_int, a: u64, b: i64, result: *mut MlirConst) -> c_int {
    let object = VALUE(a as usize);
    if !object.is_frozen() {
        return 0;
    }
    let constant = match what {
        0 => {
            let pointer: *const u32 = object.as_ptr();
            let shape = ShapeId(unsafe { pointer.byte_add(b as usize).read() });
            if !unsafe { rb_jit_frozen_obj_ivar_layout_stable_p(object) } {
                return 0;
            }
            Const::CShape(shape)
        }
        1 => Const::CInt64(unsafe { rb_jit_array_len(object) }),
        2 => {
            let other = VALUE(b as usize);
            if !other.is_frozen() {
                return 0;
            }
            Const::Value(unsafe { rb_yarv_str_eql_internal(object, other) })
        }
        3 => Const::Value(unsafe { rb_yarv_ary_entry_internal(object, b) }),
        4 => {
            // Leaves the value as nil when the index is out of bounds
            let mut value = Qnil;
            unsafe { rb_zjit_array_aref_with_adjusted_index(object, b, &mut value) };
            Const::Value(value)
        }
        5 => match static_symbol_hash_lookup(object, VALUE(b as usize)) {
            Some(value) => Const::Value(value),
            None => return 0,
        },
        _ => return 0,
    };
    let kind = match constant {
        Const::Value(_) => 0,
        Const::CInt64(_) => 1,
        Const::CShape(_) => 2,
        _ => unreachable!(),
    };
    let (type_bits, spec_kind, spec_value) = Type::from_const(constant).mlir_parts();
    unsafe { result.write(MlirConst { kind, bits: const_bits(constant), type_bits, spec_kind, spec_value }) };
    1
}

/// A value in the description of an optimized function.
#[derive(Clone, Copy)]
enum ValueRef {
    /// The instruction that the function already had under this id
    Insn(InsnId),
    /// A parameter of a block, by the positions of both when the function was printed
    Param(usize, usize),
    /// The result of an operation that the passes created, by its number
    New(usize),
}

impl ValueRef {
    fn parse(token: &str) -> Option<ValueRef> {
        let (sigil, rest) = token.split_at_checked(1)?;
        match sigil {
            "v" => Some(ValueRef::Insn(InsnId(rest.parse().ok()?))),
            "n" => Some(ValueRef::New(rest.parse().ok()?)),
            "p" => {
                let (block, index) = rest.split_once('.')?;
                Some(ValueRef::Param(block.parse().ok()?, index.parse().ok()?))
            }
            _ => None,
        }
    }
}

/// Which instruction an operation in the description is.
enum OpRef {
    Existing(InsnId),
    /// Created by the passes, by its number
    New(usize),
}

/// What libzjit-mlir turned a function into.
struct Description<'a> {
    /// Number of operations that the passes created, including ones that are gone again
    num_new: usize,
    blocks: Vec<BlockDescription<'a>>,
    /// Values that the passes replaced, and what with
    replacements: Vec<(ValueRef, ValueRef)>,
}

struct OpDescription<'a> {
    name: &'a str,
    def: OpRef,
    operands: Vec<ValueRef>,
    /// Target (as a position in the printed function) and number of arguments
    successors: Vec<(usize, usize)>,
    kind: Option<&'a str>,
    value: Option<i64>,
    from: Option<InsnId>,
}

struct BlockDescription<'a> {
    /// Position of the block in the printed function
    block: usize,
    params: Vec<ValueRef>,
    ops: Vec<OpDescription<'a>>,
}

fn parse_description(text: &str) -> Option<Description<'_>> {
    let mut num_new = 0;
    let mut blocks: Vec<BlockDescription> = vec![];
    let mut replacements = vec![];
    for line in text.lines() {
        let mut tokens = line.split(' ');
        match tokens.next()? {
            "N" => num_new = tokens.next()?.parse().ok()?,
            "E" => replacements.push((ValueRef::parse(tokens.next()?)?, ValueRef::parse(tokens.next()?)?)),
            "B" => {
                let block = tokens.next()?.parse().ok()?;
                let num_params: usize = tokens.next()?.parse().ok()?;
                let params = (0..num_params)
                    .map(|_| ValueRef::parse(tokens.next()?))
                    .collect::<Option<Vec<_>>>()?;
                blocks.push(BlockDescription { block, params, ops: vec![] });
            }
            "O" => {
                let name = tokens.next()?;
                let def = match ValueRef::parse(tokens.next()?)? {
                    ValueRef::Insn(insn_id) => OpRef::Existing(insn_id),
                    ValueRef::New(number) => OpRef::New(number),
                    ValueRef::Param(..) => return None,
                };
                let num_operands: usize = tokens.next()?.parse().ok()?;
                let operands = (0..num_operands)
                    .map(|_| ValueRef::parse(tokens.next()?))
                    .collect::<Option<Vec<_>>>()?;
                let num_successors: usize = tokens.next()?.parse().ok()?;
                let successors = (0..num_successors)
                    .map(|_| Some((tokens.next()?.parse().ok()?, tokens.next()?.parse().ok()?)))
                    .collect::<Option<Vec<_>>>()?;
                let mut op = OpDescription { name, def, operands, successors, kind: None, value: None, from: None };
                while let Some(key) = tokens.next() {
                    let value = tokens.next()?;
                    match key {
                        "kind" => op.kind = Some(value),
                        "value" => op.value = Some(value.parse().ok()?),
                        "from" => op.from = Some(InsnId(value.parse().ok()?)),
                        _ => return None,
                    }
                }
                blocks.last_mut()?.ops.push(op);
            }
            _ => return None,
        }
    }
    Some(Description { num_new, blocks, replacements })
}

impl Function {
    /// With `--zjit-mlir`, run the part of the pipeline that follows `convert_no_profile_sends`
    /// in libzjit-mlir instead of here. Returns whether that happened; if not, the function is
    /// untouched and the caller runs the Rust passes.
    pub fn optimize_with_mlir(&mut self, has_ever_inlined: bool) -> bool {
        let Some(library) = MlirLibrary::get() else { return false; };
        let block_order = self.reverse_post_order();
        let mut printer = MlirPrinter::new(self);
        printer.in_process = true;
        let text = printer.print(has_ever_inlined);
        let result = library.optimize(&text)
            .and_then(|description| self.import_mlir(&block_order, &description));
        match result {
            Ok(()) => {
                crate::stats::incr_counter!(mlir_pipeline_count);
                true
            }
            Err(message) => {
                crate::stats::incr_counter!(mlir_fallback_count);
                if get_option!(debug) {
                    eprintln!("ZJIT: MLIR passes not used for {}: {message}", function_name(self));
                }
                false
            }
        }
    }

    /// Make this function what libzjit-mlir says it turned it into. `block_order` is the order
    /// in which the blocks were printed. Everything is checked before anything is changed, so
    /// that on error the function is as it was.
    fn import_mlir(&mut self, block_order: &[BlockId], description: &str) -> Result<(), String> {
        let Description { num_new, blocks, replacements } = parse_description(description).ok_or("malformed description")?;

        // Check
        let value_ok = |value: &ValueRef| match *value {
            ValueRef::Insn(insn_id) => (insn_id.0 as usize) < self.insns.len(),
            ValueRef::Param(block, index) =>
                block_order.get(block).is_some_and(|&block| index < self.blocks[block].params.len()),
            ValueRef::New(number) => number < num_new,
        };
        if !replacements.iter().all(|(from, to)| value_ok(from) && value_ok(to)) {
            return Err("bad replacement".into());
        }
        for block in &blocks {
            if block.block >= block_order.len() || !block.params.iter().all(value_ok) {
                return Err("bad block".into());
            }
            for op in &block.ops {
                if !op.operands.iter().all(value_ok) || op.successors.iter().any(|&(target, _)| target >= block_order.len()) {
                    return Err(format!("bad operand or successor of {}", op.name));
                }
                let num_args: usize = op.successors.iter().map(|&(_, num_args)| num_args).sum();
                let (expected_operands, expected_successors) = match op.def {
                    OpRef::Existing(insn_id) => {
                        let insn = self.insns.get(insn_id.0 as usize).ok_or("bad instruction id")?;
                        let debug = format!("{insn:?}");
                        if variant_name(&debug) != op.name {
                            return Err(format!("{insn_id} is not a {}", op.name));
                        }
                        let mut num_operands = 0;
                        insn.for_each_operand(|_| num_operands += 1);
                        match insn {
                            Insn::Jump(_) => (num_args, 1),
                            Insn::CondBranch { .. } | Insn::CondBranchTest { .. } | Insn::CondBranchHasType(_) => (1 + num_args, 2),
                            Insn::Entries { targets } => (0, targets.len()),
                            _ => (num_operands, 0),
                        }
                    }
                    OpRef::New(number) => {
                        if number >= num_new {
                            return Err("bad new operation".into());
                        }
                        match op.name {
                            "Const" => {
                                let kind = op.kind.ok_or("Const without a kind")?;
                                let value = op.value.ok_or("Const without a value")?;
                                const_from_bits(kind, value).ok_or_else(|| format!("unexpected new {kind} Const"))?;
                                (0, 0)
                            }
                            "FixnumRShift" | "FixnumAnd" => (2, 0),
                            "Jump" => (num_args, 1),
                            "CondBranch" => (1 + num_args, 2),
                            "Unreachable" => (0, 0),
                            "SideExit" => {
                                let from = op.from.ok_or("SideExit without an origin")?;
                                if !matches!(self.insns.get(from.0 as usize), Some(Insn::GuardLess { .. } | Insn::GuardGreaterEq { .. })) {
                                    return Err("SideExit from something other than a guard".into());
                                }
                                (1, 0)
                            }
                            name => return Err(format!("unexpected new {name}")),
                        }
                    }
                };
                if op.operands.len() != expected_operands || op.successors.len() != expected_successors {
                    return Err(format!("wrong number of operands or successors for {}", op.name));
                }
            }
        }
        // Apply
        let old_params: Vec<Vec<InsnId>> = block_order.iter().map(|&block| self.blocks[block].params.clone()).collect();
        // Placeholders, also for the new operations that did not make it into the function:
        // the replacements can mention those, so they need to pass for values
        let new_values: Vec<InsnId> = (0..num_new).map(|_| self.new_insn(Insn::Const { val: Const::Value(Qnil) })).collect();
        let resolve = |value: ValueRef| match value {
            ValueRef::Insn(insn_id) => insn_id,
            ValueRef::Param(block, index) => old_params[block][index],
            ValueRef::New(number) => new_values[number],
        };
        for block in &blocks {
            let mut insns = vec![];
            for op in &block.ops {
                let operands: Vec<InsnId> = op.operands.iter().map(|&value| resolve(value)).collect();
                // Split the operands that are block arguments among the successors
                let mut next_arg = operands.len() - op.successors.iter().map(|&(_, num_args)| num_args).sum::<usize>();
                let mut edges = op.successors.iter().map(|&(target, num_args)| {
                    let args = operands[next_arg..next_arg + num_args].to_vec();
                    next_arg += num_args;
                    BranchEdge { target: block_order[target], args }
                }).collect::<Vec<_>>().into_iter();
                let mut edge = || edges.next().unwrap();

                let (insn_id, mut insn) = match op.def {
                    OpRef::Existing(insn_id) => (insn_id, self.insns[insn_id.0 as usize].clone()),
                    OpRef::New(number) => {
                        let insn = match op.name {
                            "Const" => Insn::Const { val: const_from_bits(op.kind.unwrap(), op.value.unwrap()).unwrap() },
                            "FixnumRShift" => Insn::FixnumRShift { left: operands[0], right: operands[1] },
                            "FixnumAnd" => Insn::FixnumAnd { left: operands[0], right: operands[1] },
                            "Jump" => Insn::Jump(BranchEdge { target: BlockId(0), args: vec![] }),
                            "CondBranch" => {
                                let unset = || BranchEdge { target: BlockId(0), args: vec![] };
                                Insn::CondBranch { val: operands[0], if_true: unset(), if_false: unset() }
                            }
                            "Unreachable" => Insn::Unreachable,
                            "SideExit" => {
                                let (Insn::GuardLess { reason, .. } | Insn::GuardGreaterEq { reason, .. }) = &self.insns[op.from.unwrap().0 as usize] else { unreachable!() };
                                Insn::SideExit { state: operands[0], reason: reason.clone(), recompile: None }
                            }
                            _ => unreachable!(),
                        };
                        (new_values[number], insn)
                    }
                };
                match &mut insn {
                    Insn::Jump(target) => *target = edge(),
                    Insn::CondBranch { val, if_true, if_false } | Insn::CondBranchTest { val, if_true, if_false } => {
                        *val = operands[0];
                        *if_true = edge();
                        *if_false = edge();
                    }
                    Insn::CondBranchHasType(data) => {
                        data.val = operands[0];
                        data.if_true = edge();
                        data.if_false = edge();
                    }
                    Insn::Entries { targets } => {
                        *targets = op.successors.iter().map(|&(target, _)| block_order[target]).collect();
                    }
                    insn => {
                        let mut operands = operands.iter();
                        insn.for_each_operand_mut(|operand| *operand = *operands.next().unwrap());
                    }
                }
                self.insns[insn_id.0 as usize] = insn;
                insns.push(insn_id);
            }
            let block_id = block_order[block.block];
            self.blocks[block_id].params = block.params.iter().map(|&param| resolve(param)).collect();
            self.blocks[block_id].insns = insns;
        }
        // Profiles and the like are keyed by instruction, so the instructions that went away
        // have to lead to what took their place, as they would after make_equal_to
        for &(from, to) in &replacements {
            let (from, to) = (resolve(from), resolve(to));
            self.make_equal_to(from, to);
        }
        // The passes leave types behind on their side
        self.infer_types();
        Ok(())
    }
}
