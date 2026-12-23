#!/usr/bin/env python3
"""Tests of kernel-order.py: python3 scripts/kernel_order_test.py (with rustc the objects are real ones)"""
import importlib.util
import os
import shutil
import subprocess
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("kernel_order", os.path.join(HERE, "kernel-order.py"))
ko = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ko)

SOURCE = """#![no_std]
pub fn cold() {}
pub mod sched { pub struct Set(pub u32);
  impl Set { #[inline(never)] pub fn add(&mut self) { self.0 += 1 } }
  #[inline(never)] pub fn wake() {} }
"""


class Order(unittest.TestCase):
    def test_path(self):
        self.assertEqual(ko.path("_RNvNtNtCs7rjaCBYDckr_4core3fmt5write"), "core::fmt::write")
        self.assertEqual(ko.path("_RNvNtCse79Qe9uWUHL_5sched6wdtdev5write"), "sched::wdtdev::write")
        self.assertEqual(ko.path("_RNvNtCse79Qe9uWUHL_5sched6wdtdev5write.llvm.123"), "sched::wdtdev::write")
        self.assertIsNone(ko.path("memcpy"))

    def test_order_does_not_depend_on_crate_hashes_or_input_order(self):
        def names(h):
            return [f"_RNvCs{h}_5sched4wake", f"_RNvNtCs{h}_2mm4slab5alloc", f"_RNvNtCs{h}_2mm4slab4free", "memcpy"]
        pats = ["mm::slab::*", "sched::wake", "mm::slab::free", "x::*"]
        a, empty = ko.order(pats, names("7rjaCBYDckr"))
        b, _ = ko.order(pats, names("e79Qe9uWUHL")[::-1])
        self.assertEqual([ko.path(n) for n in a], ["mm::slab::alloc", "mm::slab::free", "sched::wake"])
        self.assertEqual([ko.path(n) for n in a], [ko.path(n) for n in b])
        self.assertEqual(empty, ["x::*"])

    @unittest.skipUnless(shutil.which("rustc"), "no rustc")
    def test_objects(self):
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "t.rs"), "w") as f:
                f.write(SOURCE)
            o = os.path.join(d, "t.o")
            subprocess.run(["rustc", "--crate-type", "lib", "--crate-name", "t", "--emit", "obj", "-C", "symbol-mangling-version=v0",
                            "-C", "codegen-units=1", "--target", "x86_64-unknown-none", "-o", o, os.path.join(d, "t.rs")],
                           check=True, cwd=HERE)
            with open(o, "rb") as f:
                names = ko.functions(f.read())
            self.assertEqual([ko.path(n) for n in ko.order(["t::sched::*"], names)[0]], ["t::sched::Set::add", "t::sched::wake"])
            subprocess.run(["rustc", "--crate-type", "rlib", "--crate-name", "t", "-C", "symbol-mangling-version=v0", "--target", "x86_64-unknown-none",
                            "-o", os.path.join(d, "t.rlib"), os.path.join(d, "t.rs")], check=True, cwd=HERE)
            with open(os.path.join(d, "t.rlib"), "rb") as f:
                got = [n for m in ko.members(f.read()) for n in ko.functions(m)]
            self.assertEqual(sorted(got), sorted(names))


if __name__ == "__main__":
    unittest.main()
