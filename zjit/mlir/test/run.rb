#!/usr/bin/env ruby
# A minimal stand-in for llvm-lit, which Homebrew's LLVM does not ship: run
# the `// RUN:` lines of each test, with %s as the test file and %S as its
# directory. A test passes if every RUN line exits 0.
#
# Usage: run.rb BIN_DIR[:BIN_DIR...] TEST.mlir...
#
# BIN_DIRs are prepended to PATH; they should hold zjit-opt, FileCheck and not.

bin_dirs, *tests = ARGV
abort "usage: run.rb BIN_DIRS TEST.mlir..." if tests.empty?
ENV["PATH"] = "#{bin_dirs}:#{ENV["PATH"]}"

failed = 0
tests.sort.each do |test|
  path = File.expand_path(test)
  commands = File.readlines(path).filter_map { |line| line[%r{\A// RUN: (.*)}, 1] }
  abort "#{test}: no RUN lines" if commands.empty?
  ok = commands.all? do |command|
    command = command.gsub("%s", path).gsub("%S", File.dirname(path))
    system("bash", "-o", "pipefail", "-c", command)
  end
  failed += 1 unless ok
  puts "#{ok ? "PASS" : "FAIL"}: #{File.basename(test)}"
end
puts "#{tests.size - failed} passed, #{failed} failed"
exit(failed == 0 ? 0 : 1)
