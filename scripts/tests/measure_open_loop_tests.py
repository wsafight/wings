import unittest

import measure_open_loop as measure


def reading(periods, throttled, throttled_usec):
    return {"statistics": {"usage_usec": 1, "nr_periods": periods,
                           "nr_throttled": throttled, "throttled_usec": throttled_usec}}


class ThrottleDelta(unittest.TestCase):
    def test_reports_the_change_over_the_measurement_job(self):
        manifest = {"cpu_quota": {"initial": reading(29, 0, 0), "final": reading(4172, 45, 60834)}}
        self.assertEqual(measure.throttle_delta(manifest),
                         {"periods": 4143, "throttled_periods": 45, "throttled_us": 60834})

    def test_counts_only_what_happened_after_the_first_reading(self):
        manifest = {"cpu_quota": {"initial": reading(100, 7, 900), "final": reading(150, 9, 1400)}}
        self.assertEqual(measure.throttle_delta(manifest),
                         {"periods": 50, "throttled_periods": 2, "throttled_us": 500})

    def test_is_none_without_a_cgroup_reading(self):
        self.assertIsNone(measure.throttle_delta({}))
        self.assertIsNone(measure.throttle_delta({"cpu_quota": {"initial": reading(1, 0, 0)}}))
        self.assertIsNone(measure.throttle_delta({"cpu_quota": {"final": reading(1, 0, 0)}}))


if __name__ == "__main__":
    unittest.main()
