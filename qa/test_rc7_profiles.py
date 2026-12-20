import unittest
from rc7_profiles import car_metrics, MODES, OPTIONS, flags, validate


class Profiles(unittest.TestCase):
    trace = ("[ 0.1] sync_frame: per-frame vehicle trace enabled\n"
             "[ 4.0] sync_frame summary secs[car/near/spawn=1.5] events[]\n")

    def test_isolation(self):
        for mode in MODES:
            expected = 4 if mode == "conjunto" else int(mode in OPTIONS)
            self.assertEqual(sum(v for k, v in flags(mode).items() if "TRACE" not in k), expected)
        with self.assertRaises(ValueError):
            flags("typo")

    def test_exact_profile(self):
        msg = "[ 0.1] sync_rc8: example enabled (LARP_COOP_SYNC_SEAT_ONCE=1, experimental)\n"
        validate("asientos", msg + self.trace)
        for mode in ("base", "pose", "conjunto"):
            with self.assertRaises(ValueError):
                validate(mode, msg + self.trace)
        with self.assertRaises(ValueError):
            validate("asientos", msg + msg + self.trace)

    def test_trace_required(self):
        validate("base", self.trace)
        validate("sintraza", "")
        for mode, log in [("base", ""), ("sintraza", self.trace),
                          ("base", self.trace.replace("car/near/spawn=1.5", ""))]:
            with self.assertRaises(ValueError):
                validate(mode, log)

    def test_normalize_only_cars(self):
        values = car_metrics("secs[car/near/spawn=30.0 car/mid/steady=90.0 boat/far/steady=120.0] "
                             "events[sink/car/near/spawn=1 sink/boat/far/steady=200 jump/car/mid/steady=4]")
        self.assertEqual(values["Vertical gap per car-minute"], 0.5)
        self.assertEqual(values["Jump per car-minute"], 2)
        self.assertEqual(values["Freeze per car-minute"], 0)
        for summary in ("secs[car/near/spawn=60.0]", "secs[boat/far/steady=120.0] events[]"):
            with self.assertRaises(ValueError):
                car_metrics(summary)
