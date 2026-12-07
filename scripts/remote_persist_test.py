import importlib.util, os, unittest
spec = importlib.util.spec_from_file_location("remote", os.path.join(os.path.dirname(__file__), "remote.py"))
remote = importlib.util.module_from_spec(spec); spec.loader.exec_module(remote)

class StripTrial(unittest.TestCase):
    def test_strip(self):
        got = remote.strip_trial_args("console=ttyAMA10 leandros.tryboot=1 tryboot.deadline=20 a=b")
        self.assertEqual(got, "console=ttyAMA10 a=b")
        self.assertEqual(remote.strip_trial_args("a=b leandros.tryboot=1"), "a=b")
        self.assertEqual(remote.strip_trial_args("a=b"), "a=b")
        self.assertEqual(remote.strip_trial_args("a=b tryboot.arm=600 c=d"), "a=b c=d")


class Persist(unittest.TestCase):
    def trial(self, base, extra, persist=""):
        t = base + extra.split()
        if persist:
            t += persist.split() + [remote.persist_token(persist)]
        return t

    def test_token_roundtrip(self):
        for a in ("a=b", "a=b c=d", "x.y=1,2 z"):
            self.assertEqual(remote.persist_args([remote.persist_token(a)]), a.split())
        self.assertEqual(remote.persist_token(""), "")
        self.assertEqual(remote.persist_args(["foo=1"]), [])

    def test_trial_knobs_dropped(self):
        old = ["net.ifnames=0", "console=ttyS0"]
        t = self.trial(old, "iwlwifi.igtk=1 i915.extpipe=1 netwatch=180 f2fs.rf=0")
        self.assertEqual(remote.merge_good_cmdline(old, t), old)

    def test_persist_kept(self):
        old = ["net.ifnames=0"]
        t = self.trial(old, "iwlwifi.igtk=1 netwatch=180", "a=b c=d")
        got = remote.merge_good_cmdline(old, t)
        self.assertEqual(got, ["net.ifnames=0", "a=b", "c=d"])
        self.assertFalse(any(x.startswith(remote.PERSIST_KEY) for x in got))

    def test_persist_replaces_same_key(self):
        old = ["a=old", "z=1"]
        got = remote.merge_good_cmdline(old, self.trial(old, "", "a=new"))
        self.assertEqual(sorted(got), ["a=new", "z=1"])

    def test_previous_args_survive_when_trial_replaced_cmdline(self):
        old = ["keep=1"]
        self.assertEqual(remote.merge_good_cmdline(old, ["other=2"]), old)

    def test_empty(self):
        self.assertEqual(remote.merge_good_cmdline([], []), [])

if __name__ == "__main__":
    unittest.main()
