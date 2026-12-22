// RUN: zjit-opt --zjit-clean-cfg %s | FileCheck %s --check-prefix=CFG
// RUN: zjit-opt --zjit-remove-redundant-patch-points %s | FileCheck %s --check-prefix=PP
// RUN: zjit-opt --zjit-remove-duplicate-check-interrupts %s | FileCheck %s --check-prefix=CI
// RUN: zjit-opt --zjit-eliminate-dead-code %s | FileCheck %s --check-prefix=DCE
// RUN: zjit-opt --zjit-eliminate-empty-inline-frames %s | FileCheck %s --check-prefix=FRAMES

// A chain of blocks with single predecessors collapses into one block, with
// the block param replaced by the value passed to it.
// CFG-LABEL: zjit.func "chain"
// CFG:      %[[X:.*]] = "zjit.LoadArg"
// CFG-NOT:  zjit.Jump
// CFG:      "zjit.Return"(%[[X]])
// CFG-NOT:  ^bb
zjit.func "chain" {
^bb0:
  %x = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum>} : () -> !zjit.t<Fixnum>
  "zjit.Jump"(%x)[^bb1] : (!zjit.t<Fixnum>) -> ()
^bb1(%p: !zjit.t<Fixnum>):
  "zjit.Jump"()[^bb2] : () -> ()
^bb2:
  "zjit.Return"(%p) : (!zjit.t<Fixnum>) -> ()
}

// PP-LABEL: zjit.func "checks"
// The second NoTracePoint is redundant; the one after the call is not, since
// the call may have invalidated the assumption.
// PP:      "zjit.PatchPoint"(%{{.*}}) <{invariant = "NoTracePoint"}>
// PP-NEXT: "zjit.PatchPoint"(%{{.*}}) <{invariant = "StableConstantNames"}>
// PP-NEXT: "zjit.CheckInterrupts"
// PP-NEXT: "zjit.CheckInterrupts"
// PP-NEXT: "zjit.Send"
// PP-NEXT: "zjit.PatchPoint"(%{{.*}}) <{invariant = "NoTracePoint"}>
// PP-NEXT: "zjit.CheckInterrupts"

// CI-LABEL: zjit.func "checks"
// Only the last check before the call and the last check in the block stay.
// CI:      "zjit.PatchPoint"
// CI-NEXT: "zjit.PatchPoint"
// CI-NEXT: "zjit.PatchPoint"
// CI-NEXT: "zjit.CheckInterrupts"
// CI-NEXT: "zjit.Send"
// CI-NEXT: "zjit.PatchPoint"
// CI-NEXT: "zjit.CheckInterrupts"
// CI-NEXT: "zjit.Return"
zjit.func "checks" {
^bb0:
  %o = "zjit.LoadArg"() {return_type = !zjit.t<BasicObject>} : () -> !zjit.t<BasicObject>
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  "zjit.PatchPoint"(%s) {invariant = "NoTracePoint"} : (!zjit.state) -> ()
  "zjit.PatchPoint"(%s) {invariant = "StableConstantNames"} : (!zjit.state) -> ()
  "zjit.PatchPoint"(%s) {invariant = "NoTracePoint"} : (!zjit.state) -> ()
  "zjit.CheckInterrupts"(%s) : (!zjit.state) -> ()
  "zjit.CheckInterrupts"(%s) : (!zjit.state) -> ()
  %r = "zjit.Send"(%o, %s) : (!zjit.t<BasicObject>, !zjit.state) -> !zjit.t<BasicObject>
  "zjit.PatchPoint"(%s) {invariant = "NoTracePoint"} : (!zjit.state) -> ()
  "zjit.CheckInterrupts"(%s) : (!zjit.state) -> ()
  "zjit.Return"(%r) : (!zjit.t<BasicObject>) -> ()
}

// The unused add, its constant and the unused array allocation go, along
// with the snapshot only they referred to. The unused call stays: it may
// have side effects.
// DCE-LABEL: zjit.func "dead"
// DCE:      %[[X:.*]] = "zjit.LoadArg"
// DCE-NEXT: %[[S:.*]] = "zjit.Snapshot"
// DCE-NEXT: "zjit.Send"(%[[X]], %[[S]])
// DCE-NEXT: "zjit.Return"(%[[X]])
zjit.func "dead" {
^bb0:
  %x = "zjit.LoadArg"() {return_type = !zjit.t<Fixnum>} : () -> !zjit.t<Fixnum>
  %s1 = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %one = "zjit.Const"() {kind = "Value", value = 3, return_type = !zjit.t<Fixnum, obj = 0x3>} : () -> !zjit.t<Fixnum, obj = 0x3>
  %sum = "zjit.FixnumAdd"(%x, %one, %s1) : (!zjit.t<Fixnum>, !zjit.t<Fixnum, obj = 0x3>, !zjit.state) -> !zjit.t<Fixnum>
  %ary = "zjit.NewArray"(%sum, %s1) : (!zjit.t<Fixnum>, !zjit.state) -> !zjit.t<ArrayExact>
  %s2 = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  %r = "zjit.Send"(%x, %s2) : (!zjit.t<Fixnum>, !zjit.state) -> !zjit.t<BasicObject>
  "zjit.Return"(%x) : (!zjit.t<Fixnum>) -> ()
}

// The inner frame's body folded away to a constant, so pushing and popping
// it is pure overhead. The outer frame contains a call, which can observe
// the frame, so it stays.
// FRAMES-LABEL: zjit.func "frames"
// FRAMES:      "zjit.PushInlineFrame"
// FRAMES-NEXT: "zjit.Send"
// FRAMES-NEXT: "zjit.Const"
// FRAMES-NEXT: "zjit.PopInlineFrame"
// FRAMES-NEXT: "zjit.Return"
zjit.func "frames" {
^bb0:
  %o = "zjit.LoadArg"() {return_type = !zjit.t<BasicObject>} : () -> !zjit.t<BasicObject>
  %s = "zjit.Snapshot"() {operandSegmentSizes = array<i32: 0, 0, 0>} : () -> !zjit.state
  "zjit.PushInlineFrame"(%o, %s, %s) {operandSegmentSizes = array<i32: 1, 0, 1, 1, 0>} : (!zjit.t<BasicObject>, !zjit.state, !zjit.state) -> ()
  %r = "zjit.Send"(%o, %s) : (!zjit.t<BasicObject>, !zjit.state) -> !zjit.t<BasicObject>
  "zjit.PushInlineFrame"(%o, %s, %s) {operandSegmentSizes = array<i32: 1, 0, 1, 1, 0>} : (!zjit.t<BasicObject>, !zjit.state, !zjit.state) -> ()
  %c = "zjit.Const"() {kind = "Value", value = 3, return_type = !zjit.t<Fixnum, obj = 0x3>} : () -> !zjit.t<Fixnum, obj = 0x3>
  "zjit.PopInlineFrame"(%s) : (!zjit.state) -> ()
  "zjit.PopInlineFrame"(%s) : (!zjit.state) -> ()
  "zjit.Return"(%c) : (!zjit.t<Fixnum, obj = 0x3>) -> ()
}
