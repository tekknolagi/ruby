#!/usr/bin/env ruby
# Check the C++ pass ports against ZJIT itself.
#
# `--zjit-dump-mlir=DIR` makes ZJIT write each function twice per pipeline
# iteration: NAME.in.mlir just before the VM-independent passes run and
# NAME.out.mlir after them. This script runs `zjit-opt --zjit-pipeline` on
# every .in.mlir and compares the result with the .out.mlir, after printing
# both through zjit-opt so that value and block names are numbered alike.
# The snapshot of VM facts on the module is not compared: it lists the objects
# that the types in a dump mention, which the passes change.
#
# Usage: differential.rb [-v] path/to/zjit-opt DIR
#
#   match     the port produced exactly what ZJIT produced
#   needs-vm  ZJIT folded something by inspecting a live Ruby object, which
#             an out-of-process tool cannot do; not compared
#   MISMATCH  the port produced different IR (the diff is shown with -v)
#   ERROR     zjit-opt rejected or crashed on a file

require "open3"
require "tempfile"

verbose = ARGV.delete("-v")
zjit_opt, dir = ARGV
abort "usage: differential.rb [-v] path/to/zjit-opt DIR" unless zjit_opt && dir

# The printed module without its `zjit.runtime` attribute.
def functions(mlir) = mlir.sub(/\Amodule attributes .*\n/, "module {\n")

counts = Hash.new(0)
Dir[File.join(dir, "*.in.mlir")].sort.each do |input|
  expected_path = input.sub(/\.in\.mlir\z/, ".out.mlir")
  name = File.basename(input, ".in.mlir")
  actual, err, status = Open3.capture3(zjit_opt, "--zjit-pipeline", input)
  result =
    if !status.success?
      err.include?("needs the live VM") ? "needs-vm" : "ERROR"
    else
      expected, err, status = Open3.capture3(zjit_opt, expected_path)
      if !status.success?
        "ERROR"
      elsif (actual = functions(actual)) == (expected = functions(expected))
        "match"
      else
        "MISMATCH"
      end
    end
  counts[result] += 1
  next if result == "match" && !verbose
  puts "#{result}  #{name}"
  next unless verbose
  case result
  when "ERROR"
    puts err.lines.first(5).map { |line| "    #{line[0, 300]}" }
  when "MISMATCH"
    Tempfile.create("expected") do |e|
      Tempfile.create("actual") do |a|
        e.write(expected); e.flush
        a.write(actual); a.flush
        diff, = Open3.capture2("diff", "-U1", "--label", "zjit", "--label", "zjit-opt", e.path, a.path)
        puts diff.lines.first(40).map { |line| "    #{line[0, 240]}" }
      end
    end
  end
end

puts counts.sort.map { |result, count| "#{count} #{result}" }.join(", ")
exit(counts["MISMATCH"] + counts["ERROR"] == 0 ? 0 : 1)
