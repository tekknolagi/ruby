// RUN: zjit-opt --zjit-optimize-load-store %s | FileCheck %s

// CHECK-LABEL: zjit.func "forwarding"
// CHECK:      %[[O:.*]] = "zjit.LoadArg"
// CHECK:      %[[V:.*]] = "zjit.LoadArg"
// CHECK-NEXT: "zjit.StoreField"(%[[O]], %[[V]])
// A load after a store sees the stored value, and storing it again is a no-op.
// CHECK-NEXT: %[[S:.*]] = "zjit.Snapshot"(%[[V]])
// A call may write anything, so the field has to be loaded again...
// CHECK-NEXT: "zjit.Send"
// CHECK-NEXT: %[[L:.*]] = "zjit.LoadField"(%[[O]])
// ...but only once.
// CHECK-NEXT: "zjit.Snapshot"(%[[L]], %[[L]])
// CHECK-NEXT: "zjit.Return"
zjit.func "forwarding" {
^bb0:
  %o = "zjit.LoadArg"() {return_type = !zjit.t<HeapBasicObject>} : () -> !zjit.t<HeapBasicObject>
  %v = "zjit.LoadArg"() {return_type = !zjit.t<BasicObject>} : () -> !zjit.t<BasicObject>
  "zjit.StoreField"(%o, %v) {offset = 16 : i32} : (!zjit.t<HeapBasicObject>, !zjit.t<BasicObject>) -> ()
  %l1 = "zjit.LoadField"(%o) {offset = 16 : i32, return_type = !zjit.t<BasicObject>} : (!zjit.t<HeapBasicObject>) -> !zjit.t<BasicObject>
  "zjit.StoreField"(%o, %l1) {offset = 16 : i32} : (!zjit.t<HeapBasicObject>, !zjit.t<BasicObject>) -> ()
  %s = "zjit.Snapshot"(%l1) {operandSegmentSizes = array<i32: 1, 0, 0>} : (!zjit.t<BasicObject>) -> !zjit.state
  %r = "zjit.Send"(%o, %s) : (!zjit.t<HeapBasicObject>, !zjit.state) -> !zjit.t<BasicObject>
  %l2 = "zjit.LoadField"(%o) {offset = 16 : i32, return_type = !zjit.t<BasicObject>} : (!zjit.t<HeapBasicObject>) -> !zjit.t<BasicObject>
  %l3 = "zjit.LoadField"(%o) {offset = 16 : i32, return_type = !zjit.t<BasicObject>} : (!zjit.t<HeapBasicObject>) -> !zjit.t<BasicObject>
  %s2 = "zjit.Snapshot"(%l2, %l3) {operandSegmentSizes = array<i32: 2, 0, 0>} : (!zjit.t<BasicObject>, !zjit.t<BasicObject>) -> !zjit.state
  "zjit.Return"(%r) : (!zjit.t<BasicObject>) -> ()
}
