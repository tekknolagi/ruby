//===- Lattice.h - ZJIT type and effect lattices ----------------*- C++ -*-===//
//
// C++ port of zjit/src/hir_type/mod.rs (`Type`) and zjit/src/hir_effect/mod.rs
// (`AbstractHeap`, `Effect`). Bit assignments are generated from the same
// `.inc.rs` files that ZJIT uses (see gen_lattice.rb).
//
//===----------------------------------------------------------------------===//

#ifndef ZJIT_LATTICE_H
#define ZJIT_LATTICE_H

#include "llvm/ADT/Hashing.h"
#include "llvm/ADT/StringRef.h"
#include "llvm/Support/raw_ostream.h"
#include <cstdint>
#include <optional>

namespace zjit {

#define ZJIT_LATTICE_CONSTANTS
#include "ZJITLattice.inc"
#undef ZJIT_LATTICE_CONSTANTS

class Runtime;

//===----------------------------------------------------------------------===//
// VALUE: a CRuby tagged pointer (64-bit layout with flonums).
//===----------------------------------------------------------------------===//

using VALUE = uint64_t;
inline constexpr VALUE Qfalse = 0x00;
inline constexpr VALUE Qnil = 0x04;
inline constexpr VALUE Qtrue = 0x14;
inline constexpr VALUE Qundef = 0x24;
inline constexpr int64_t FixnumMax = INT64_MAX >> 1;
inline constexpr int64_t FixnumMin = INT64_MIN >> 1;

inline bool isFixnum(VALUE v) { return v & 1; }
inline bool isFlonum(VALUE v) { return (v & 3) == 2; }
inline bool isStaticSym(VALUE v) { return (v & 0xff) == 0x0c; }
inline bool isSpecialConst(VALUE v) {
  return isFixnum(v) || isFlonum(v) || isStaticSym(v) || v == Qfalse ||
         v == Qnil || v == Qtrue || v == Qundef;
}
inline int64_t fixnumToInt(VALUE v) { return static_cast<int64_t>(v) >> 1; }
inline VALUE intToFixnum(int64_t i) {
  return (static_cast<uint64_t>(i) << 1) | 1;
}

//===----------------------------------------------------------------------===//
// Ty: the HIR type lattice element (bitset plus specialization).
//===----------------------------------------------------------------------===//

/// Mirrors `Specialization` in hir_type/mod.rs.
enum class Spec : uint8_t {
  Any,       // nothing known
  Type,      // instance of the class in `val` or a subclass
  TypeExact, // instance of exactly the class in `val`
  Object,    // exactly the Ruby object in `val`
  Int,       // exactly the C integer in `val`
  Double,    // exactly the C double whose bits are in `val`
  Empty,     // the Empty type
};

enum class ClassRelationship { Subclass, Superclass, NoRelation };

class Ty {
public:
  constexpr Ty() : Ty(0, Spec::Empty, 0) {}
  constexpr Ty(uint64_t bits, Spec spec, uint64_t val)
      : bits(bits), spec(spec), val(val) {}

  /// `Type::from_bits`
  static constexpr Ty fromBits(uint64_t bits) {
    return Ty(bits, bits == 0 ? Spec::Empty : Spec::Any, 0);
  }
  /// `Type::from_value`, restricted to immediates: constructing a type from a
  /// heap object needs the live VM (class lookup), which this tool lacks.
  static Ty fromImmediate(VALUE v);
  static Ty fixnum(int64_t i) {
    return Ty(bits::Fixnum, Spec::Object, intToFixnum(i));
  }
  static Ty fromCInt(Ty ty, int64_t v) {
    return Ty(ty.bits, Spec::Int, static_cast<uint64_t>(v));
  }
  static Ty fromCBool(bool b) { return Ty(bits::CBool, Spec::Int, b); }
  /// `Type::from_class_inexact`
  static Ty fromClassInexact(const Runtime &rt, VALUE klass);

  uint64_t typeBits() const { return bits; }
  Spec specKind() const { return spec; }
  uint64_t specValue() const { return val; }

  bool bitEqual(Ty other) const {
    return bits == other.bits && spec == other.spec && val == other.val;
  }
  bool isEmpty() const { return bits == 0; }

  bool isSubtype(const Runtime &rt, Ty other) const;
  Ty unionWith(const Runtime &rt, Ty other) const;
  Ty intersection(const Runtime &rt, Ty other) const;
  bool couldBe(const Runtime &rt, Ty other) const {
    return !intersection(rt, other).isEmpty();
  }

  /// Subtype check against an unspecialized bit pattern. Needs no runtime.
  bool isSubtypeOfBits(uint64_t otherBits) const {
    return (bits & otherBits) == bits;
  }
  bool couldBeBits(uint64_t otherBits) const { return bits & otherBits; }

  bool isKnownTruthy() const {
    return !couldBeBits(bits::NilClass) && !couldBeBits(bits::FalseClass);
  }
  bool isKnownFalsy() const {
    return isSubtypeOfBits(bits::NilClass) || isSubtypeOfBits(bits::FalseClass);
  }

  std::optional<VALUE> rubyObject() const;
  bool rubyObjectKnown() const { return spec == Spec::Object; }
  std::optional<int64_t> fixnumValue() const;
  std::optional<int64_t> cint64Value() const;
  bool knownNonnegative() const;
  Ty unspecialized() const { return Ty(bits, Spec::Any, 0); }

  bool typeKnown() const {
    return spec == Spec::TypeExact || spec == Spec::Type || spec == Spec::Object;
  }
  bool exactClassKnown() const {
    return spec == Spec::TypeExact || spec == Spec::Object;
  }
  std::optional<VALUE> exactRubyClass(const Runtime &rt) const;
  std::optional<VALUE> inexactRubyClass(const Runtime &rt) const;

  void print(llvm::raw_ostream &os) const;
  /// Parse the bit-pattern part of a type (`Fixnum|NilClass`).
  static std::optional<uint64_t> bitsFromName(llvm::StringRef name);

  friend llvm::hash_code hash_value(Ty ty) {
    return llvm::hash_combine(ty.bits, static_cast<uint8_t>(ty.spec), ty.val);
  }
  bool operator==(Ty other) const { return bitEqual(other); }

private:
  bool specIsSubtypeOf(const Runtime &rt, Ty other) const;

  uint64_t bits;
  Spec spec;
  uint64_t val;
};

namespace types {
#define ZJIT_TYPE_PATTERN(name) inline constexpr Ty name = Ty::fromBits(bits::name);
#include "ZJITLattice.inc"
#undef ZJIT_TYPE_PATTERN
} // namespace types

//===----------------------------------------------------------------------===//
// AbstractHeap / Effect
//===----------------------------------------------------------------------===//

class AbstractHeap {
public:
  constexpr AbstractHeap() : bits(0) {}
  constexpr explicit AbstractHeap(uint16_t bits) : bits(bits) {}

  constexpr AbstractHeap unionWith(AbstractHeap other) const {
    return AbstractHeap(bits | other.bits);
  }
  constexpr AbstractHeap intersect(AbstractHeap other) const {
    return AbstractHeap(bits & other.bits);
  }
  constexpr bool includes(AbstractHeap other) const {
    return (bits | other.bits) == bits;
  }
  constexpr bool overlaps(AbstractHeap other) const {
    return bits & other.bits;
  }
  void print(llvm::raw_ostream &os) const;

private:
  uint16_t bits;
};

namespace heaps {
#define ZJIT_HEAP_PATTERN(name)                                                \
  inline constexpr AbstractHeap name = AbstractHeap(heapbits::name);
#include "ZJITLattice.inc"
#undef ZJIT_HEAP_PATTERN
} // namespace heaps

class Effect {
public:
  constexpr Effect(AbstractHeap read, AbstractHeap write)
      : read(read), write(write) {}

  static constexpr Effect readWrite(AbstractHeap read, AbstractHeap write) {
    return Effect(read, write);
  }
  /// Same heap for reads and writes.
  static constexpr Effect promote(AbstractHeap heap) {
    return Effect(heap, heap);
  }
  /// Writes `heap`, reads Any (matches `Effect::write` in Rust).
  static constexpr Effect writes(AbstractHeap heap) {
    return Effect(heaps::Any, heap);
  }
  /// Reads `heap`, writes Any (matches `Effect::read` in Rust).
  static constexpr Effect reads(AbstractHeap heap) {
    return Effect(heap, heaps::Any);
  }

  constexpr AbstractHeap readBits() const { return read; }
  constexpr AbstractHeap writeBits() const { return write; }
  constexpr Effect unionWith(Effect other) const {
    return Effect(read.unionWith(other.read), write.unionWith(other.write));
  }
  constexpr bool includes(Effect other) const {
    return read.includes(other.read) && write.includes(other.write);
  }
  void print(llvm::raw_ostream &os) const;

private:
  AbstractHeap read;
  AbstractHeap write;
};

namespace effects {
inline constexpr Effect Empty = Effect::promote(heaps::Empty);
inline constexpr Effect Any = Effect::promote(heaps::Any);
/// The `allocates` constant in `Insn::effects_of`.
inline constexpr Effect Allocates = Effect::readWrite(
    heaps::PC.unionWith(heaps::Allocator), heaps::Allocator);
/// Guards: pass/fail depends only on SSA operands; the side exit is Control.
inline constexpr Effect Guard =
    Effect::readWrite(heaps::Empty, heaps::Control);
} // namespace effects

} // namespace zjit

#endif // ZJIT_LATTICE_H
