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


class TraceFlushAttribution(unittest.TestCase):
    def test_maps_write_intervals_to_request_lifetimes(self):
        requests = [
            {"sent_ns": 100, "observed_ns": 300},
            {"sent_ns": 400, "observed_ns": 500},
            {"sent_ns": 700, "observed_ns": 800},
        ]
        measure.annotate_trace_flushes(requests, [(150, 100), (900, 10)])
        self.assertEqual(requests[0]["trace_flush_overlap_count"], 1)
        self.assertEqual(requests[0]["trace_flush_overlap_ns"], 100)
        self.assertEqual(requests[1]["trace_flush_overlap_count"], 0)
        self.assertEqual(requests[2]["trace_flush_overlap_count"], 0)

    def test_compares_slow_and_ordinary_requests(self):
        requests = [
            {"trace_flush_overlap_count": 1, "trace_flush_overlap_ns": 20},
            {"trace_flush_overlap_count": 0, "trace_flush_overlap_ns": 0},
        ]
        manifest = {
            "result": {"trace_recorder": {
                "flushes_truncated": False, "flush_count": 3,
                "flush_ns": 30, "max_flush_ns": 20,
            }},
            "summary": {"slowest_requests": requests, "ordinary_requests": requests[:1]},
        }
        report = measure.slowest_vs_trace_flush(manifest)
        self.assertTrue(report["complete"])
        self.assertEqual(report["slowest"], {"requests": 2, "overlapping": 1, "share": 0.5,
                                              "max_overlap_ns": 20})
        self.assertEqual(report["ordinary"]["requests"], 1)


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
        report = measure.slowest_vs_throttle(manifest)
        self.assertEqual(report["coarse"][0]["around"]["throttled_periods"], 3)
        self.assertIsNone(report["fine"])
        # An engine that reports no start (BEAM) cannot be lined up.
        del manifest["result"]["start_monotonic_ns"]
        self.assertIsNone(measure.slowest_vs_throttle(manifest))

    def test_compares_slow_replies_with_ordinary_ones_on_a_fine_trace(self):
        # Ten-millisecond readings: throttling only in the 30 to 40 ms interval.
        fine = [(i * 10_000_000, 0 if i <= 3 else 2, 0 if i <= 3 else 400) for i in range(10)]
        manifest = {"cpu_quota": {"fine_trace": fine},
                    "result": {"start_monotonic_ns": 0},
                    "summary": {"slowest_replies": [{"service_ns": 9, "observed_ns": 35_000_000},
                                                    {"service_ns": 8, "observed_ns": 36_000_000}],
                                "ordinary_reply_times": [5_000_000, 15_000_000, 25_000_000, 35_500_000]}}
        fine_report = measure.slowest_vs_throttle(manifest)["fine"]
        self.assertEqual(fine_report["readings"], 10)
        self.assertEqual(fine_report["slowest"], {"instants": 2, "in_throttled_interval": 2, "share": 1.0})
        self.assertEqual(fine_report["ordinary"], {"instants": 4, "in_throttled_interval": 1, "share": 0.25})

    def test_throttled_share_ignores_instants_outside_the_readings(self):
        trace = [(100, 0, 0), (200, 1, 10)]
        self.assertEqual(measure.throttled_share(trace, [150, 999]),
                         {"instants": 1, "in_throttled_interval": 1, "share": 1.0})
        self.assertIsNone(measure.throttled_share(trace, [5, 999]))


if __name__ == "__main__":
    unittest.main()
