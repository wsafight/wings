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


class SlowestVersusThrottle(unittest.TestCase):
    def test_keeps_only_the_largest_service_times(self):
        slowest = []
        for service in (5, 9, 1, 7, 3, 8, 2, 6, 4, 10, 11, 0, 12):
            measure.keep_slowest(slowest, service, service * 100)
        self.assertEqual(len(slowest), measure.SLOWEST_KEPT)
        self.assertEqual(sorted(slowest)[0], (3, 300))
        self.assertEqual(max(slowest), (12, 1200))

    def test_finds_the_reading_interval_around_an_instant(self):
        trace = [(1_000, 0, 0), (2_000, 0, 0), (3_000, 4, 900), (4_000, 4, 900)]
        self.assertEqual(measure.throttle_during(trace, 2_500),
                         {"interval_ms": 0.001, "throttled_periods": 4, "throttled_us": 900})
        self.assertEqual(measure.throttle_during(trace, 1_500)["throttled_periods"], 0)
        self.assertIsNone(measure.throttle_during(trace, 500))
        self.assertIsNone(measure.throttle_during(trace, 5_000))
        self.assertIsNone(measure.throttle_during([], 1))

    def test_offsets_are_added_to_the_workload_start_before_matching(self):
        manifest = {"cpu_quota": {"trace": [(10_000, 0, 0), (20_000, 3, 500)]},
                    "result": {"start_monotonic_ns": 10_000},
                    "summary": {"slowest_replies": [{"service_ns": 800, "observed_ns": 4_000}]}}
        rows = measure.slowest_vs_throttle(manifest)
        self.assertEqual(rows[0]["around"]["throttled_periods"], 3)
        # An engine that reports no start (BEAM) cannot be lined up.
        del manifest["result"]["start_monotonic_ns"]
        self.assertIsNone(measure.slowest_vs_throttle(manifest))


if __name__ == "__main__":
    unittest.main()
