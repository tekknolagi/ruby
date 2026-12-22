// RUN: zjit-opt %s | FileCheck %s

// Every form of the `!zjit.t` type round-trips, and unions print as the
// densest named pattern, as in HIR dumps.

// CHECK-LABEL: zjit.func "types"
zjit.func "types" {
^bb0:
  // CHECK: -> !zjit.t<Fixnum>
  %0 = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum>} : () -> !zjit.t<Fixnum>
  // CHECK: -> !zjit.t<NilClass|Fixnum>
  %1 = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum|NilClass>} : () -> !zjit.t<Fixnum|NilClass>
  // CHECK: -> !zjit.t<BoolExact>
  %2 = "zjit.LoadArg"() {return_type = !zjit.t<TrueClass|FalseClass>} : () -> !zjit.t<TrueClass|FalseClass>
  // CHECK: -> !zjit.t<Fixnum, obj = 0x7>
  %3 = "zjit.Const"() {kind = "Value", value = 7, return_type = !zjit.t<Fixnum, obj = 0x7>} : () -> !zjit.t<Fixnum, obj = 0x7>
  // CHECK: -> !zjit.t<CInt64, int = -5>
  %4 = "zjit.Const"() {kind = "CInt64", value = -5, return_type = !zjit.t<CInt64, int = -5>} : () -> !zjit.t<CInt64, int = -5>
  // CHECK: -> !zjit.t<CDouble, double = 0x3ff8000000000000>
  %5 = "zjit.Const"() {kind = "CDouble", value = 4609434218613702656, return_type = !zjit.t<CDouble, double = 0x3ff8000000000000>} : () -> !zjit.t<CDouble, double = 0x3ff8000000000000>
  // CHECK: -> !zjit.t<Array, class = 0x1000>
  %6 = "zjit.LoadArg"() {return_type = !zjit.t<Array, class = 0x1000>} : () -> !zjit.t<Array, class = 0x1000>
  // CHECK: -> !zjit.t<ArrayExact, class_exact = 0x1000>
  %7 = "zjit.LoadArg"() {return_type = !zjit.t<ArrayExact, class_exact = 0x1000>} : () -> !zjit.t<ArrayExact, class_exact = 0x1000>
  // CHECK: -> !zjit.t<Empty>
  %8 = "zjit.LoadArg"() {return_type = !zjit.t<Empty>} : () -> !zjit.t<Empty>
  // CHECK: -> !zjit.state
  %9 = "zjit.Snapshot"(%0) {operandSegmentSizes = array<i32: 1, 0, 0>} : (!zjit.t<Fixnum>) -> !zjit.state
  "zjit.Return"(%0) : (!zjit.t<Fixnum>) -> ()
}
