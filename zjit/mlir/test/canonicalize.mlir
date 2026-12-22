// RUN: zjit-opt --zjit-canonicalize %s | FileCheck %s

// Uses dominated by a guard use the guarded (narrower) value: the add in the
// same block, and the branch arg, which narrows the next block's param. The
// second guard of %x now guards the first guard's result.
// CHECK-LABEL: zjit.func "forward_guard"
// CHECK:      %[[X:.*]] = "zjit.LoadArg"
// CHECK:      %[[G:.*]] = "zjit.GuardType"(%[[X]],
// CHECK:      "zjit.FixnumAdd"(%[[G]], %[[G]],
// CHECK:      "zjit.Jump"(%[[G]])[^bb1]
// CHECK:      ^bb1(%[[P:.*]]: !zjit.t<Fixnum>):
// CHECK:      "zjit.GuardType"(%[[G]],
zjit.func "forward_guard" {
^bb0:
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %x = "zjit.LoadArg"() {return_type = !zjit.t<BasicObject>} : () -> !zjit.t<BasicObject>
  %g = "zjit.GuardType"(%x, %s) {guard_type = !zjit.t<Fixnum>} : (!zjit.t<BasicObject>, !zjit.state) -> !zjit.t<Fixnum>
  %sum = "zjit.FixnumAdd"(%g, %x, %s) : (!zjit.t<Fixnum>, !zjit.t<BasicObject>, !zjit.state) -> !zjit.t<Fixnum>
  "zjit.Jump"(%x)[^bb1] : (!zjit.t<BasicObject>) -> ()
^bb1(%p: !zjit.t<BasicObject>):
  %g2 = "zjit.GuardType"(%x, %s) {guard_type = !zjit.t<Fixnum>} : (!zjit.t<BasicObject>, !zjit.state) -> !zjit.t<Fixnum>
  "zjit.Return"(%g2) : (!zjit.t<Fixnum>) -> ()
}
