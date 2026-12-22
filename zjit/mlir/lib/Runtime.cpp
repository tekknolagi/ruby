//===- Runtime.cpp - Facts about the Ruby VM ------------------------------===//

#include "ZJIT/Runtime.h"
#include "llvm/Support/ErrorHandling.h"
#include "llvm/Support/Format.h"
#include "mlir/IR/BuiltinAttributes.h"

using namespace mlir;
using namespace zjit;

static std::optional<VALUE> integerField(DictionaryAttr dict, StringRef name) {
  if (auto attr = dict.getAs<IntegerAttr>(name))
    return attr.getValue().getZExtValue();
  return std::nullopt;
}

bool Runtime::load(ModuleOp module) {
  Attribute attr = module->getAttr("zjit.runtime");
  if (!attr)
    return true;
  auto bad = [&](const Twine &what) {
    module->emitError("malformed zjit.runtime attribute: ") << what;
    return false;
  };
  auto dict = llvm::dyn_cast<DictionaryAttr>(attr);
  if (!dict)
    return bad("expected a dictionary");

  if (auto builtinsAttr = dict.getAs<DictionaryAttr>("builtins")) {
    for (NamedAttribute entry : builtinsAttr) {
      auto addr = llvm::dyn_cast<IntegerAttr>(entry.getValue());
      if (!addr)
        return bad("builtin addresses must be integers");
      setBuiltin(entry.getName().strref(), addr.getValue().getZExtValue());
    }
  }

  if (auto objectsAttr = dict.getAs<ArrayAttr>("objects")) {
    for (Attribute element : objectsAttr) {
      auto objectDict = llvm::dyn_cast<DictionaryAttr>(element);
      if (!objectDict)
        return bad("objects must be dictionaries");
      std::optional<VALUE> addr = integerField(objectDict, "addr");
      std::optional<VALUE> klass = integerField(objectDict, "klass");
      if (!addr || !klass)
        return bad("objects need `addr` and `klass`");
      Object object;
      object.klass = *klass;
      if (auto isClass = objectDict.getAs<BoolAttr>("is_class"))
        object.isClass = isClass.getValue();
      if (auto name = objectDict.getAs<StringAttr>("name"))
        object.name = name.getValue().str();
      if (auto ancestors = objectDict.getAs<ArrayAttr>("ancestors")) {
        for (Attribute ancestor : ancestors) {
          auto ancestorAddr = llvm::dyn_cast<IntegerAttr>(ancestor);
          if (!ancestorAddr)
            return bad("ancestors must be integers");
          object.ancestors.push_back(ancestorAddr.getValue().getZExtValue());
        }
      }
      addObject(*addr, std::move(object));
    }
  }
  return true;
}

VALUE Runtime::builtin(StringRef cName) const {
  auto it = builtins.find(cName);
  if (it == builtins.end())
    llvm::report_fatal_error("zjit.runtime has no builtin class " + cName);
  return it->second;
}

const Runtime::Object *Runtime::lookup(VALUE addr) const {
  auto it = objects.find(addr);
  return it == objects.end() ? nullptr : &it->second;
}

void Runtime::missing(VALUE addr) const {
  std::string message;
  llvm::raw_string_ostream os(message);
  os << "zjit.runtime has no facts about object " << llvm::format_hex(addr, 1);
  llvm::report_fatal_error(StringRef(message));
}

VALUE Runtime::classOf(VALUE object) const {
  if (isFixnum(object))
    return builtin("rb_cInteger");
  if (isFlonum(object))
    return builtin("rb_cFloat");
  if (isStaticSym(object))
    return builtin("rb_cSymbol");
  if (object == Qnil)
    return builtin("rb_cNilClass");
  if (object == Qtrue)
    return builtin("rb_cTrueClass");
  if (object == Qfalse)
    return builtin("rb_cFalseClass");
  if (const Object *known = lookup(object))
    return known->klass;
  if (vm)
    return vm->class_of(object);
  missing(object);
}

ClassRelationship Runtime::classRelationship(VALUE self, VALUE other) const {
  if (self == other)
    return ClassRelationship::Subclass;
  const Object *selfObject = lookup(self);
  const Object *otherObject = lookup(other);
  if (selfObject && otherObject) {
    if (llvm::is_contained(selfObject->ancestors, other))
      return ClassRelationship::Subclass;
    if (llvm::is_contained(otherObject->ancestors, self))
      return ClassRelationship::Superclass;
    return ClassRelationship::NoRelation;
  }
  if (!vm)
    missing(selfObject ? other : self);
  switch (vm->class_relationship(self, other)) {
  case 0:
    return ClassRelationship::Subclass;
  case 1:
    return ClassRelationship::Superclass;
  default:
    return ClassRelationship::NoRelation;
  }
}
