// RUN: zjit-opt --zjit-fold-constants %s | FileCheck %s

// CHECK-LABEL: zjit.func "fixnum_math"
// CHECK:      %[[SUM:.*]] = "zjit.Const"() <{kind = "Value", value = 15 : i64}>
// CHECK-SAME: -> !zjit.t<Fixnum, obj = 0xf>
// CHECK-NEXT: "zjit.Return"(%[[SUM]])
zjit.func "fixnum_math" {
^bb0:
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %a = "zjit.Const"() {kind = "Value", value = 7, return_type = !zjit.t<Fixnum, obj = 0x7>} : () -> !zjit.t<Fixnum, obj = 0x7>
  %b = "zjit.Const"() {kind = "Value", value = 9, return_type = !zjit.t<Fixnum, obj = 0x9>} : () -> !zjit.t<Fixnum, obj = 0x9>
  %sum = "zjit.FixnumAdd"(%a, %b, %s) : (!zjit.t<Fixnum, obj = 0x7>, !zjit.t<Fixnum, obj = 0x9>, !zjit.state) -> !zjit.t<Fixnum>
  "zjit.Return"(%sum) : (!zjit.t<Fixnum>) -> ()
}

// Dividing by a power of two becomes a shift; x + 0 is x.
// CHECK-LABEL: zjit.func "strength_reduce"
// CHECK:      %[[X:.*]] = "zjit.LoadArg"
// CHECK:      %[[SHIFT:.*]] = "zjit.Const"() <{kind = "Value", value = 7 : i64}>
// CHECK-NEXT: %[[Q:.*]] = "zjit.FixnumRShift"(%[[X]], %[[SHIFT]])
// CHECK-NEXT: "zjit.Return"(%[[Q]])
zjit.func "strength_reduce" {
^bb0:
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %x = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum>} : () -> !zjit.t<Fixnum>
  %zero = "zjit.Const"() {kind = "Value", value = 1, return_type = !zjit.t<Fixnum, obj = 0x1>} : () -> !zjit.t<Fixnum, obj = 0x1>
  %eight = "zjit.Const"() {kind = "Value", value = 17, return_type = !zjit.t<Fixnum, obj = 0x11>} : () -> !zjit.t<Fixnum, obj = 0x11>
  %y = "zjit.FixnumAdd"(%x, %zero, %s) : (!zjit.t<Fixnum>, !zjit.t<Fixnum, obj = 0x1>, !zjit.state) -> !zjit.t<Fixnum>
  %q = "zjit.FixnumDiv"(%y, %eight, %s) : (!zjit.t<Fixnum>, !zjit.t<Fixnum, obj = 0x11>, !zjit.state) -> !zjit.t<Fixnum>
  "zjit.Return"(%q) : (!zjit.t<Fixnum>) -> ()
}

// A guard whose check the types already prove is replaced by its operand.
// CHECK-LABEL: zjit.func "redundant_guard"
// CHECK:      %[[X:.*]] = "zjit.LoadArg"
// CHECK-NEXT: "zjit.Return"(%[[X]])
zjit.func "redundant_guard" {
^bb0:
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %x = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum>} : () -> !zjit.t<Fixnum>
  %g = "zjit.GuardType"(%x, %s) {guard_type = !zjit.t<Integer>} : (!zjit.t<Fixnum>, !zjit.state) -> !zjit.t<Fixnum>
  "zjit.Return"(%g) : (!zjit.t<Fixnum>) -> ()
}

// A branch on a value known to be truthy becomes a jump, and the block that
// can no longer be reached goes away.
// CHECK-LABEL: zjit.func "constant_branch"
// CHECK:      "zjit.Jump"(%[[X:.*]])[^bb1]
// CHECK:      ^bb1(%{{.*}}: !zjit.t<Fixnum>):
// CHECK-NOT:  ^bb2
zjit.func "constant_branch" {
^bb0:
  %x = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum>} : () -> !zjit.t<Fixnum>
  "zjit.CondBranchTest"(%x, %x)[^bb1, ^bb2] {operandSegmentSizes = array<i32: 1, 1, 0>} : (!zjit.t<Fixnum>, !zjit.t<Fixnum>) -> ()
^bb1(%p: !zjit.t<Fixnum>):
  "zjit.Return"(%p) : (!zjit.t<Fixnum>) -> ()
^bb2:
  %nil = "zjit.Const"() {kind = "Value", value = 4, return_type = !zjit.t<NilClass>} : () -> !zjit.t<NilClass>
  "zjit.Return"(%nil) : (!zjit.t<NilClass>) -> ()
}

// A guard that always fails becomes a side exit, cutting off the rest of the
// block.
// CHECK-LABEL: zjit.func "failing_guard"
// CHECK:      "zjit.SideExit"(%{{.*}}) {payload = "SideExit { state: InsnId(0), reason: GuardLess, recompile: None }"}
// CHECK-NOT:  zjit.Return
zjit.func "failing_guard" {
^bb0:
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %five = "zjit.Const"() {kind = "CInt64", value = 5, return_type = !zjit.t<CInt64, int = 5>} : () -> !zjit.t<CInt64, int = 5>
  %three = "zjit.Const"() {kind = "CInt64", value = 3, return_type = !zjit.t<CInt64, int = 3>} : () -> !zjit.t<CInt64, int = 3>
  %g = "zjit.GuardLess"(%five, %three, %s) {payload = "GuardLess { left: InsnId(0), right: InsnId(0), state: InsnId(0), reason: GuardLess }"} : (!zjit.t<CInt64, int = 5>, !zjit.t<CInt64, int = 3>, !zjit.state) -> !zjit.t<CInt64, int = 5>
  "zjit.Return"(%g) : (!zjit.t<CInt64, int = 5>) -> ()
}

// Folding the length of a known array needs the array.
// RUN: not zjit-opt --zjit-fold-constants --split-input-file %S/Inputs/needs_vm.mlir 2>&1 | FileCheck %s --check-prefix=VM
// VM: fold_constants needs the live VM: length of a known array
