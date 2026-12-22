//===- Runtime.h - Facts about the Ruby VM ----------------------*- C++ -*-===//
//
// ZJIT's type lattice consults the live VM: `class_of`, `rb_class_inherited_p`,
// the addresses of builtin classes. `zjit-opt` runs out of process, so the
// exporter snapshots the facts each function's types depend on into a module
// attribute (`zjit.runtime`) and this class answers queries from that snapshot.
// Inside ZJIT (see InProcess.h) it asks the VM about whatever the snapshot
// does not cover.
//
// Without a VM, a query about an object the snapshot does not cover is a fatal
// error rather than a guess: a wrong answer would silently miscompile.
//
//===----------------------------------------------------------------------===//

#ifndef ZJIT_RUNTIME_H
#define ZJIT_RUNTIME_H

#include "ZJIT/InProcess.h"
#include "ZJIT/Lattice.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/SmallVector.h"
#include "llvm/ADT/StringMap.h"
#include "mlir/IR/BuiltinOps.h"
#include <string>

namespace zjit {

class Runtime {
public:
  struct Object {
    /// `class_of(obj)`.
    VALUE klass = 0;
    /// For classes: every class in the snapshot that this class is `<=` to
    /// (including itself).
    llvm::SmallVector<VALUE, 4> ancestors;
    bool isClass = false;
    std::string name;
  };

  /// Load the `zjit.runtime` attribute of `module`. Emits a diagnostic and
  /// returns false if it is malformed. A module without the attribute yields an
  /// empty runtime, which is enough for IR that only mentions immediates.
  bool load(mlir::ModuleOp module);

  /// The live VM, when running inside ZJIT.
  void setVM(const zjit_mlir_vm *vm) { this->vm = vm; }
  const zjit_mlir_vm *getVM() const { return vm; }

  void addObject(VALUE addr, Object object) { objects[addr] = std::move(object); }
  void setBuiltin(llvm::StringRef cName, VALUE klass) { builtins[cName] = klass; }

  /// The class object for a `rb_cFoo` C global.
  VALUE builtin(llvm::StringRef cName) const;
  /// `VALUE::class_of`.
  VALUE classOf(VALUE object) const;
  /// `VALUE::is_subclass_of`: how class `self` relates to class `other`.
  ClassRelationship classRelationship(VALUE self, VALUE other) const;

private:
  const Object *lookup(VALUE addr) const;
  [[noreturn]] void missing(VALUE addr) const;

  const zjit_mlir_vm *vm = nullptr;

  llvm::DenseMap<VALUE, Object> objects;
  llvm::StringMap<VALUE> builtins;
};

} // namespace zjit

#endif // ZJIT_RUNTIME_H
