// RUN: zjit-opt --zjit-remove-trivial-block-params %s | FileCheck %s

// %p only ever receives %x (the back edge passes %p to itself), so it is
// replaced by %x. %q receives two different values and stays.
// CHECK-LABEL: zjit.func "trivial"
// CHECK:      %[[X:.*]] = "zjit.LoadArg"
// CHECK:      %[[Y:.*]] = "zjit.LoadArg"
// CHECK:      "zjit.Jump"(%[[Y]])[^bb1]
// CHECK:      ^bb1(%[[Q:.*]]: !zjit.t<Fixnum>):
// CHECK:      %[[SUM:.*]] = "zjit.FixnumAdd"(%[[X]], %[[Q]],
// CHECK:      "zjit.Jump"(%[[SUM]])[^bb1]
zjit.func "trivial" {
^bb0:
  %x = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum>} : () -> !zjit.t<Fixnum>
  %y = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum>} : () -> !zjit.t<Fixnum>
  "zjit.Jump"(%x, %y)[^bb1] : (!zjit.t<Fixnum>, !zjit.t<Fixnum>) -> ()
^bb1(%p: !zjit.t<Fixnum>, %q: !zjit.t<Fixnum>):
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %sum = "zjit.FixnumAdd"(%p, %q, %s) : (!zjit.t<Fixnum>, !zjit.t<Fixnum>, !zjit.state) -> !zjit.t<Fixnum>
  "zjit.Jump"(%p, %sum)[^bb1] : (!zjit.t<Fixnum>, !zjit.t<Fixnum>) -> ()
}

// Two different nil constants flow into %p, but its type says it is nil
// either way, so it becomes a constant.
// CHECK-LABEL: zjit.func "known_object"
// CHECK:      "zjit.CondBranch"(%{{[0-9]+}})[^bb1, ^bb1]
// CHECK:      ^bb1:
// CHECK-NEXT: %[[NIL:.*]] = "zjit.Const"() <{kind = "Value", value = 4 : i64}>
// CHECK-NEXT: "zjit.Return"(%[[NIL]])
zjit.func "known_object" {
^bb0:
  %c = "zjit.LoadArg"() {return_type = !zjit.t<CBool>} : () -> !zjit.t<CBool>
  %a = "zjit.Const"() {kind = "Value", value = 4, return_type = !zjit.t<NilClass>} : () -> !zjit.t<NilClass>
  %b = "zjit.Const"() {kind = "Value", value = 4, return_type = !zjit.t<NilClass>} : () -> !zjit.t<NilClass>
  "zjit.CondBranch"(%c, %a, %b)[^bb1, ^bb1] {operandSegmentSizes = array<i32: 1, 1, 1>} : (!zjit.t<CBool>, !zjit.t<NilClass>, !zjit.t<NilClass>) -> ()
^bb1(%p: !zjit.t<NilClass>):
  "zjit.Return"(%p) : (!zjit.t<NilClass>) -> ()
}
