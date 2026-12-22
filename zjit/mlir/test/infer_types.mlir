// RUN: zjit-opt --zjit-infer-types %s | FileCheck %s

// Types are recomputed from scratch: the stale BasicObject annotations below
// are replaced by what flows in.

// A block param is the union of its incoming args. Around the loop, the
// specialization of the constant is lost but Fixnum is kept.
// CHECK-LABEL: zjit.func "loop"
// CHECK:      ^bb1(%[[I:.*]]: !zjit.t<Fixnum>):
// CHECK:      "zjit.FixnumAdd"(%[[I]],
zjit.func "loop" {
^bb0:
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %one = "zjit.Const"() {kind = "Value", value = 3, return_type = !zjit.t<Fixnum, obj = 0x3>} : () -> !zjit.t<Fixnum, obj = 0x3>
  "zjit.Jump"(%one)[^bb1] : (!zjit.t<Fixnum, obj = 0x3>) -> ()
^bb1(%i: !zjit.t<BasicObject>):
  %next = "zjit.FixnumAdd"(%i, %one, %s) : (!zjit.t<BasicObject>, !zjit.t<Fixnum, obj = 0x3>, !zjit.state) -> !zjit.t<BasicObject>
  "zjit.Jump"(%next)[^bb1] : (!zjit.t<BasicObject>) -> ()
}

// Inference follows only the branches the types allow. nil is falsy, so the
// true block is never reached and everything in it is Empty; the false
// block's param is just NilClass.
// CHECK-LABEL: zjit.func "branch"
// CHECK:      %[[T:.*]] = "zjit.Test"(%{{.*}}) : (!zjit.t<NilClass>) -> !zjit.t<CBool, int = 0>
// CHECK:      ^bb1(%{{.*}}: !zjit.t<Empty>):
// CHECK:      ^bb2(%{{.*}}: !zjit.t<NilClass>):
zjit.func "branch" {
^bb0:
  %nil = "zjit.Const"() {kind = "Value", value = 4, return_type = !zjit.t<NilClass>} : () -> !zjit.t<NilClass>
  %t = "zjit.Test"(%nil) : (!zjit.t<NilClass>) -> !zjit.t<CBool>
  "zjit.CondBranch"(%t, %nil, %nil)[^bb1, ^bb2] {operandSegmentSizes = array<i32: 1, 1, 1>} : (!zjit.t<CBool>, !zjit.t<NilClass>, !zjit.t<NilClass>) -> ()
^bb1(%a: !zjit.t<BasicObject>):
  "zjit.Return"(%a) : (!zjit.t<BasicObject>) -> ()
^bb2(%b: !zjit.t<BasicObject>):
  "zjit.Return"(%b) : (!zjit.t<BasicObject>) -> ()
}

// A guard's result is the intersection of its operand's type and the guarded
// type.
// CHECK-LABEL: zjit.func "guard"
// CHECK:      "zjit.GuardType"
// CHECK-SAME: -> !zjit.t<Fixnum>
zjit.func "guard" {
^bb0:
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %x = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum|NilClass>} : () -> !zjit.t<Fixnum|NilClass>
  %g = "zjit.GuardType"(%x, %s) {guard_type = !zjit.t<Integer>} : (!zjit.t<Fixnum|NilClass>, !zjit.state) -> !zjit.t<BasicObject>
  "zjit.Return"(%g) : (!zjit.t<BasicObject>) -> ()
}
