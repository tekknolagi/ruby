//===- ZJITDialect.cpp - ZJIT HIR as an MLIR dialect ----------------------===//

#include "ZJIT/ZJITDialect.h"
#include "mlir/IR/Builders.h"
#include "mlir/IR/DialectImplementation.h"

using namespace mlir;
using namespace zjit;

#include "ZJITDialect.cpp.inc"
#include "ZJITOpInterfaces.cpp.inc"

//===----------------------------------------------------------------------===//
// Types
//===----------------------------------------------------------------------===//

namespace zjit {
namespace detail {
struct ValTypeStorage : public TypeStorage {
  using KeyTy = Ty;

  explicit ValTypeStorage(Ty ty) : ty(ty) {}

  bool operator==(const KeyTy &key) const { return ty.bitEqual(key); }
  static llvm::hash_code hashKey(const KeyTy &key) { return hash_value(key); }
  static ValTypeStorage *construct(TypeStorageAllocator &allocator,
                                   const KeyTy &key) {
    return new (allocator.allocate<ValTypeStorage>()) ValTypeStorage(key);
  }

  Ty ty;
};
} // namespace detail
} // namespace zjit

ValType ValType::get(MLIRContext *context, Ty ty) {
  return Base::get(context, ty);
}

Ty ValType::getTy() const { return getImpl()->ty; }

/// type ::= `state` | `t` `<` bits (`,` spec)? `>`
/// bits ::= name (`|` name)*
/// spec ::= (`class` | `class_exact` | `obj` | `int` | `double`) `=` integer
Type ZJITDialect::parseType(DialectAsmParser &parser) const {
  StringRef keyword;
  SMLoc loc = parser.getCurrentLocation();
  if (parser.parseKeyword(&keyword))
    return Type();
  if (keyword == "state")
    return StateType::get(getContext());
  if (keyword != "t") {
    parser.emitError(loc, "unknown zjit type: ") << keyword;
    return Type();
  }
  if (parser.parseLess())
    return Type();

  uint64_t bits = 0;
  do {
    StringRef name;
    SMLoc nameLoc = parser.getCurrentLocation();
    if (parser.parseKeyword(&name))
      return Type();
    std::optional<uint64_t> pattern = Ty::bitsFromName(name);
    if (!pattern) {
      parser.emitError(nameLoc, "unknown zjit type pattern: ") << name;
      return Type();
    }
    bits |= *pattern;
  } while (succeeded(parser.parseOptionalVerticalBar()));

  Spec spec = bits == 0 ? Spec::Empty : Spec::Any;
  uint64_t val = 0;
  if (succeeded(parser.parseOptionalComma())) {
    StringRef key;
    SMLoc keyLoc = parser.getCurrentLocation();
    if (parser.parseKeyword(&key) || parser.parseEqual())
      return Type();
    if (key == "int") {
      int64_t signedVal;
      if (parser.parseInteger(signedVal))
        return Type();
      val = static_cast<uint64_t>(signedVal);
      spec = Spec::Int;
    } else {
      if (parser.parseInteger(val))
        return Type();
      if (key == "class")
        spec = Spec::Type;
      else if (key == "class_exact")
        spec = Spec::TypeExact;
      else if (key == "obj")
        spec = Spec::Object;
      else if (key == "double")
        spec = Spec::Double;
      else {
        parser.emitError(keyLoc, "unknown zjit type specialization: ") << key;
        return Type();
      }
    }
  }
  if (parser.parseGreater())
    return Type();
  return ValType::get(getContext(), Ty(bits, spec, val));
}

void ZJITDialect::printType(Type type, DialectAsmPrinter &printer) const {
  if (llvm::isa<StateType>(type)) {
    printer << "state";
    return;
  }
  printer << "t<";
  llvm::cast<ValType>(type).getTy().print(printer.getStream());
  printer << ">";
}

//===----------------------------------------------------------------------===//
// Dialect
//===----------------------------------------------------------------------===//

void ZJITDialect::initialize() {
  addTypes<ValType, StateType>();
  addOperations<
#define GET_OP_LIST
#include "ZJITOps.cpp.inc"
      >();
}

#define GET_OP_CLASSES
#include "ZJITOps.cpp.inc"
