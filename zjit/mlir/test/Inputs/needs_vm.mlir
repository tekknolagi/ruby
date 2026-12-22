zjit.func "frozen_array_length" {
^bb0:
  %a = "zjit.Const"() {kind = "Value", value = 4096, return_type = !zjit.t<ArrayExact, obj = 0x1000>} : () -> !zjit.t<ArrayExact, obj = 0x1000>
  %n = "zjit.ArrayLength"(%a) : (!zjit.t<ArrayExact, obj = 0x1000>) -> !zjit.t<CInt64>
  "zjit.Return"(%n) : (!zjit.t<CInt64>) -> ()
}
