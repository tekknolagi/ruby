//===- Lattice.cpp - ZJIT type and effect lattices ------------------------===//
//
// Port of zjit/src/hir_type/mod.rs and zjit/src/hir_effect/mod.rs.
//
//===----------------------------------------------------------------------===//

#include "ZJIT/Lattice.h"
#include "ZJIT/Runtime.h"
#include "llvm/Support/ErrorHandling.h"
#include "llvm/Support/Format.h"

using namespace zjit;

namespace {
struct Pattern {
  llvm::StringRef name;
  uint64_t bits;
};

// Sorted by decreasing bit value, so printing picks the densest name first.
const Pattern typePatterns[] = {
#define ZJIT_TYPE_PATTERN(name) {#name, bits::name},
#include "ZJITLattice.inc"
#undef ZJIT_TYPE_PATTERN
};

const Pattern heapPatterns[] = {
#define ZJIT_HEAP_PATTERN(name) {#name, heapbits::name},
#include "ZJITLattice.inc"
#undef ZJIT_HEAP_PATTERN
};

struct ClassPattern {
  uint64_t bits;
  llvm::StringRef cName;
};

const ClassPattern exactClasses[] = {
#define ZJIT_EXACT_CLASS(bitsName, cName) {bits::bitsName, #cName},
#include "ZJITLattice.inc"
#undef ZJIT_EXACT_CLASS
};

const ClassPattern subclassClasses[] = {
#define ZJIT_SUBCLASS_CLASS(bitsName, cName) {bits::bitsName, #cName},
#include "ZJITLattice.inc"
#undef ZJIT_SUBCLASS_CLASS
};

const ClassPattern inexactClasses[] = {
#define ZJIT_INEXACT_CLASS(bitsName, cName) {bits::bitsName, #cName},
#include "ZJITLattice.inc"
#undef ZJIT_INEXACT_CLASS
};

/// `Type::is_builtin`
bool isBuiltinClass(const Runtime &rt, VALUE klass) {
  for (const ClassPattern &pattern : exactClasses)
    if (rt.builtin(pattern.cName) == klass)
      return true;
  return false;
}

/// `Type::bits_from_subclass`
std::optional<uint64_t> bitsFromSubclass(const Runtime &rt, VALUE klass) {
  for (const ClassPattern &pattern : subclassClasses)
    if (rt.classRelationship(klass, rt.builtin(pattern.cName)) ==
        ClassRelationship::Subclass)
      // Can't be an immediate if it's a subclass.
      return pattern.bits & ~bits::Immediate;
  return std::nullopt;
}
} // namespace

//===----------------------------------------------------------------------===//
// Ty
//===----------------------------------------------------------------------===//

Ty Ty::fromImmediate(VALUE v) {
  if (isFixnum(v))
    return Ty(bits::Fixnum, Spec::Object, v);
  if (isFlonum(v))
    return Ty(bits::Flonum, Spec::Object, v);
  if (isStaticSym(v))
    return Ty(bits::StaticSymbol, Spec::Object, v);
  // Singleton objects are fully described by their bits; don't specialize.
  if (v == Qnil)
    return types::NilClass;
  if (v == Qtrue)
    return types::TrueClass;
  if (v == Qfalse)
    return types::FalseClass;
  llvm::report_fatal_error("Ty::fromImmediate called with a heap object");
}

Ty Ty::fromClassInexact(const Runtime &rt, VALUE klass) {
  for (const ClassPattern &pattern : inexactClasses)
    if (rt.builtin(pattern.cName) == klass)
      return Ty::fromBits(pattern.bits);
  if (std::optional<uint64_t> bits = bitsFromSubclass(rt, klass))
    return Ty(*bits, Spec::Type, klass);
  llvm::report_fatal_error("class is not a subclass of BasicObject");
}

std::optional<VALUE> Ty::rubyObject() const {
  // Empty is a subtype of everything but never has a value.
  if (isEmpty())
    return std::nullopt;
  if (isSubtypeOfBits(bits::NilClass))
    return Qnil;
  if (isSubtypeOfBits(bits::TrueClass))
    return Qtrue;
  if (isSubtypeOfBits(bits::FalseClass))
    return Qfalse;
  if (spec == Spec::Object)
    return val;
  return std::nullopt;
}

std::optional<int64_t> Ty::fixnumValue() const {
  if (!isSubtypeOfBits(bits::Fixnum))
    return std::nullopt;
  if (std::optional<VALUE> object = rubyObject())
    return fixnumToInt(*object);
  return std::nullopt;
}

std::optional<int64_t> Ty::cint64Value() const {
  if (isSubtypeOfBits(bits::CInt64) && spec == Spec::Int)
    return static_cast<int64_t>(val);
  return std::nullopt;
}

bool Ty::knownNonnegative() const {
  assert(isSubtypeOfBits(bits::CSigned) &&
         "knownNonnegative() only makes sense for signed integer types");
  return spec == Spec::Int && static_cast<int64_t>(val) >= 0;
}

std::optional<VALUE> Ty::exactRubyClass(const Runtime &rt) const {
  if (spec == Spec::Object)
    return rt.classOf(val);
  if (spec == Spec::TypeExact)
    return val;
  return std::nullopt;
}

std::optional<VALUE> Ty::inexactRubyClass(const Runtime &rt) const {
  if (spec == Spec::Object)
    return rt.classOf(val);
  if (spec == Spec::TypeExact || spec == Spec::Type)
    return val;
  return std::nullopt;
}

bool Ty::specIsSubtypeOf(const Runtime &rt, Ty other) const {
  // Empty is a subtype of everything; Any is a supertype of everything.
  if (spec == Spec::Empty || other.spec == Spec::Any)
    return true;
  // Other is not Any from the previous case, so Any is definitely not a subtype.
  if (spec == Spec::Any || other.spec == Spec::Empty)
    return false;
  // Int and double specialization requires exact equality.
  if (spec == Spec::Int || other.spec == Spec::Int || spec == Spec::Double ||
      other.spec == Spec::Double)
    return bitEqual(other);
  // Check other's specialization in decreasing order of specificity.
  switch (other.spec) {
  case Spec::Object:
    return rubyObjectKnown() && rubyObject() == other.rubyObject();
  case Spec::TypeExact:
    return exactClassKnown() &&
           inexactRubyClass(rt) == other.inexactRubyClass(rt);
  case Spec::Type:
    return rt.classRelationship(*inexactRubyClass(rt), other.val) ==
           ClassRelationship::Subclass;
  default:
    llvm_unreachable("handled above");
  }
}

bool Ty::isSubtype(const Runtime &rt, Ty other) const {
  return isSubtypeOfBits(other.bits) && specIsSubtypeOf(rt, other);
}

Ty Ty::unionWith(const Runtime &rt, Ty other) const {
  // Easy cases first.
  if (isSubtype(rt, other))
    return other;
  if (other.isSubtype(rt, *this))
    return *this;
  uint64_t unionBits = bits | other.bits;
  Ty result = Ty::fromBits(unionBits);
  // If one type isn't type specialized, we can't return a specialized type.
  if (!typeKnown() || !other.typeKnown())
    return result;
  VALUE selfClass = *inexactRubyClass(rt);
  VALUE otherClass = *other.inexactRubyClass(rt);
  // Pick one of self/other as the least upper bound. Not the most specific
  // bound, but fast to compute.
  VALUE superClass;
  switch (rt.classRelationship(selfClass, otherClass)) {
  case ClassRelationship::Subclass:
    superClass = otherClass;
    break;
  case ClassRelationship::Superclass:
    superClass = selfClass;
    break;
  case ClassRelationship::NoRelation:
    return result;
  }
  // Built-in types are represented perfectly by type bits; don't specialize.
  if (isBuiltinClass(rt, superClass))
    return result;
  // The union can be exact only if both exact specializations are identical.
  std::optional<VALUE> selfExact = exactRubyClass(rt);
  std::optional<VALUE> otherExact = other.exactRubyClass(rt);
  if (selfExact && otherExact && *selfExact == *otherExact)
    return Ty(unionBits, Spec::TypeExact, *selfExact);
  return Ty(unionBits, Spec::Type, superClass);
}

Ty Ty::intersection(const Runtime &rt, Ty other) const {
  uint64_t meetBits = bits & other.bits;
  if (meetBits == 0)
    return types::Empty;
  if (specIsSubtypeOf(rt, other))
    return Ty(meetBits, spec, val);
  if (other.specIsSubtypeOf(rt, *this))
    return Ty(meetBits, other.spec, other.val);
  return types::Empty;
}

std::optional<uint64_t> Ty::bitsFromName(llvm::StringRef name) {
  for (const Pattern &pattern : typePatterns)
    if (pattern.name == name)
      return pattern.bits;
  return std::nullopt;
}

void Ty::print(llvm::raw_ostream &os) const {
  // Print the densest union of named patterns, exactly as Rust does.
  bool exact = false;
  for (const Pattern &pattern : typePatterns) {
    if (bits == pattern.bits) {
      os << pattern.name;
      exact = true;
      break;
    }
  }
  if (!exact) {
    uint64_t remaining = bits;
    llvm::StringRef sep = "";
    for (const Pattern &pattern : typePatterns) {
      if (remaining == 0)
        break;
      if ((remaining & pattern.bits) == pattern.bits) {
        os << sep << pattern.name;
        sep = "|";
        remaining &= ~pattern.bits;
      }
    }
  }
  switch (spec) {
  case Spec::Any:
  case Spec::Empty:
    break;
  case Spec::Type:
    os << ", class = " << llvm::format_hex(val, 1);
    break;
  case Spec::TypeExact:
    os << ", class_exact = " << llvm::format_hex(val, 1);
    break;
  case Spec::Object:
    os << ", obj = " << llvm::format_hex(val, 1);
    break;
  case Spec::Int:
    os << ", int = " << static_cast<int64_t>(val);
    break;
  case Spec::Double:
    os << ", double = " << llvm::format_hex(val, 1);
    break;
  }
}

//===----------------------------------------------------------------------===//
// AbstractHeap / Effect
//===----------------------------------------------------------------------===//

void AbstractHeap::print(llvm::raw_ostream &os) const {
  uint16_t remaining = bits;
  llvm::StringRef sep = "";
  for (const Pattern &pattern : heapPatterns) {
    if ((remaining & pattern.bits) == pattern.bits) {
      os << sep << pattern.name;
      sep = "|";
      remaining &= ~pattern.bits;
    }
    if (remaining == 0 && !sep.empty())
      break;
  }
}

void Effect::print(llvm::raw_ostream &os) const {
  read.print(os);
  os << ", ";
  write.print(os);
}
