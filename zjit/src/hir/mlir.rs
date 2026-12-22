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
    /// Every type printed so far, to know which VM facts to snapshot.
    types: Vec<Type>,
}

impl<'a> MlirPrinter<'a> {
    fn new(fun: &'a Function) -> Self {
        MlirPrinter { fun, types: vec![] }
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
                // FrameState's own Debug output would include the operands
                let payload = format!(
                    "Snapshot {{ iseq: {:?}, insn_idx: {:?}, pc: {:?}, spilled_locals: {:?}, depth: {:?} }}",
                    state.iseq, state.insn_idx, state.pc, state.spilled_locals, state.depth,
                );
                attrs.push(format!("payload = {}", quote(&payload)));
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
        if !fully_declared {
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
