import hashlib
import json
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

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


class DisabledMemorySamplingLifecycle(unittest.TestCase):
    def test_disabled_memory_does_not_call_probe_or_invent_a_peak(self):
        child = (
            "import json; "
            "print(json.dumps({'event':'start','warmup_seconds':0,'sample_seconds':0})); "
            "print(json.dumps({'event':'sampling','elapsed_ns':0})); "
            "print(json.dumps({'environment':{'runtime':'beam'}}))"
        )
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory) / "run"
            with patch.object(measure, "memory_snapshot", side_effect=AssertionError("memory probe called")):
                manifest = measure.measurement(
                    [sys.executable, "-c", child], Path(directory) / "events.bin", destination,
                    "sparse-256", 1000, runtime="beam", warmup_seconds=0, sample_seconds=0,
                    memory_sampling=False, validator=lambda *_: {"ok": True},
                )
            memory = manifest["platform_memory"]
            self.assertFalse(memory["enabled"])
            self.assertEqual(memory["samples"], 0)
            self.assertIsNone(memory["all_samples_complete"])
            self.assertEqual(manifest["rss_tree_plus_driver_peak_bytes"], 0)
            self.assertEqual(destination.with_suffix(".memory.jsonl").read_text(), "")


class SchedstatRequestAttribution(unittest.TestCase):
    def statistics(self):
        return {
            "version": 1, "status": "ok", "runtime": "wings",
            "target_interval_ns": 10_000_000, "threads_truncated": False,
            "intervals": [[1_000, 2_000], [2_000, 3_000], [3_000, 4_000]],
            "threads": [
                {"tid": 101, "role": "wings_worker",
                 "samples": [[0, 10, 50, 2], [1, 20, 70, 3]]},
                {"tid": 100, "role": "driver", "samples": [[1, 5, 1, 1]]},
            ],
        }

    def test_maps_overlapping_intervals_without_calling_them_request_cpu_time(self):
        summary = {
            "slowest_requests": [{"sequence": 1, "sent_ns": 1_500, "observed_ns": 2_500}],
            "ordinary_requests": [{"sequence": 2, "sent_ns": 2_200, "observed_ns": 2_600}],
        }
        result = {"start_monotonic_ns": 100, "start_monotonic_offset_ns": 100,
                  "environment": {"runtime": "wings"}}
        report = measure.schedstat_vs_requests(summary, self.statistics(), result)
        self.assertTrue(report["available"] and report["complete"])
        slow = summary["slowest_requests"][0]["schedstat"]
        self.assertTrue(slow["covered"])
        self.assertEqual(slow["interval_indexes"], [0, 1])
        self.assertEqual(slow["request_interval_overlap_ns"], 1_000)
        self.assertEqual(slow["tids"], [100, 101])
        self.assertEqual(slow["whole_interval_by_role"]["wings_worker"],
                         {"cpu_ns": 30, "runqueue_wait_ns": 120, "timeslices": 5})
        self.assertEqual(slow["whole_interval_by_role"]["driver"]["runqueue_wait_ns"], 1)
        self.assertEqual(report["slowest"]["covered"], 1)
        self.assertEqual(report["slowest"]["with_worker_wait_in_overlap"], 1)
        self.assertIn("not the thread that executed", report["attribution_limit"])

    def test_uncovered_requests_and_beam_without_clock_mapping_are_explicit(self):
        summary = {"slowest_requests": [{"sent_ns": 5_000, "observed_ns": 5_100}],
                   "ordinary_requests": []}
        result = {"start_monotonic_ns": 0, "environment": {"runtime": "wings"}}
        report = measure.schedstat_vs_requests(summary, self.statistics(), result)
        self.assertFalse(summary["slowest_requests"][0]["schedstat"]["covered"])
        self.assertEqual(report["slowest"]["covered"], 0)

        beam = {"start_monotonic_ns": 0, "environment": {"runtime": "beam"}}
        unavailable = measure.schedstat_vs_requests(summary, self.statistics(), beam)
        self.assertFalse(unavailable["available"])
        self.assertIn("BEAM", unavailable["reason"])

    def test_truncated_thread_discovery_marks_association_incomplete(self):
        statistics = self.statistics()
        statistics["threads_truncated"] = True
        summary = {"slowest_requests": [], "ordinary_requests": []}
        report = measure.schedstat_vs_requests(
            summary, statistics, {"start_monotonic_ns": 0, "environment": {"runtime": "wings"}})
        self.assertFalse(report["complete"])


class RequestTraceArtifact(unittest.TestCase):
    def snapshot(self):
        phases = ["admission", "mailbox_publish", "ready_enqueue",
                  "envelope_pop", "slice_begin", "slice_end", "reply_publish", "observed"]
        return {
            "version": 1, "clock": "test", "label_argument": 0, "sample_stride": 0,
            "targets": [17], "event_capacity_per_request": 24, "requests_truncated": False,
            "requests": [{
                "trace_id": 1, "label": 17, "slot": 3, "generation": 9,
                "events_dropped": False,
                "events": [{"phase": phase, "at_ns": 1000 + index * 10,
                            "tid": 100 if index < 3 else 101, "worker": None, "detail": 0}
                           for index, phase in enumerate(phases)],
            }],
        }

    def test_phase_rows_and_request_association_are_hashed(self):
        result = {"start_monotonic_ns": 1000, "request_trace": self.snapshot()}
        summary = {"slowest_requests": [{"sequence": 17}], "ordinary_requests": []}
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory) / "run"
            report = measure.write_request_trace(destination, result, summary)
            encoded = (Path(directory) / report["path"]).read_bytes()
            self.assertEqual(hashlib.sha256(encoded).hexdigest(), report["sha256"])
            row = report["requests"][0]
            self.assertTrue(row["complete"])
            self.assertEqual(row["first_offset_ns"]["admission"], 0)
            self.assertEqual(row["last_offset_ns"]["observed"], 70)
            self.assertEqual(row["durations_ns"]["reply_to_observed_ns"], 10)
            self.assertEqual(row["tids"], [100, 101])
            associated = summary["slowest_requests"][0]["request_trace"]
            self.assertEqual(associated["durations_ns"]["first_slice_ns"], 10)
            self.assertEqual(summary["request_trace_attribution"]["matched_retained_requests"], 1)

    def test_multiple_slices_use_explicit_first_and_last_endpoints(self):
        snapshot = self.snapshot()
        offsets = [
            ("admission", 0), ("mailbox_publish", 1), ("ready_enqueue", 2),
            ("envelope_pop", 3), ("slice_begin", 10), ("slice_end", 20),
            ("slice_begin", 30), ("slice_end", 40),
            ("reply_publish", 50), ("observed", 60),
        ]
        snapshot["requests"][0]["events"] = [
            {"phase": phase, "at_ns": 1000 + offset,
             "tid": 100, "worker": 0, "detail": 0}
            for phase, offset in offsets
        ]
        row = measure.request_trace_rows(snapshot, 1000)[0]
        durations = row["durations_ns"]
        self.assertTrue(row["complete"])
        self.assertEqual(durations["mailbox_to_envelope_pop_ns"], 2)
        self.assertEqual(durations["envelope_pop_to_first_slice_begin_ns"], 7)
        self.assertEqual(durations["first_slice_ns"], 10)
        self.assertEqual(durations["last_slice_end_to_reply_ns"], 10)
        self.assertEqual(durations["reply_to_observed_ns"], 10)

    def test_nonmonotonic_events_are_rejected(self):
        snapshot = self.snapshot()
        events = snapshot["requests"][0]["events"]
        events[2]["at_ns"] = events[1]["at_ns"] - 1
        with self.assertRaises(ValueError):
            measure.request_trace_rows(snapshot, 1000)

    def test_invalid_identity_or_clock_origin_is_rejected(self):
        result = {"start_monotonic_ns": 2000, "request_trace": self.snapshot()}
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaises(ValueError):
                measure.write_request_trace(Path(directory) / "run", result, {})


class SchedstatShutdown(unittest.TestCase):
    def test_join_timeout_does_not_iterate_state_owned_by_an_active_sampler(self):
        trace = measure.measure_cpu.ThreadSchedstat(100, proc_root=Path("/unused"))

        class AliveThread:
            def join(self, timeout):
                self.timeout = timeout

            def is_alive(self):
                return True

        sampler = measure.ThreadSchedstatSampler.__new__(measure.ThreadSchedstatSampler)
        sampler.stop = threading.Event()
        sampler.thread = AliveThread()
        sampler.trace = trace
        trace._lock.acquire()
        try:
            statistics = sampler.close()
        finally:
            trace._lock.release()
        self.assertEqual(statistics["status"], "error")
        self.assertIn("did not stop", statistics["error"])
        self.assertEqual(statistics["threads"], [])


class SchedstatArtifact(unittest.TestCase):
    def test_full_rows_are_hashed_while_report_keeps_only_totals(self):
        statistics = {
            "version": 1, "status": "ok", "error": None, "runtime": "wings",
            "scope": "test", "clock": "test", "target_interval_ns": 10,
            "interval_count": 1, "sample_rows": 1, "thread_limit": 64,
            "threads_truncated": False, "task_root_missing_after_exit": False,
            "intervals": [[0, 10]],
            "threads": [{"tid": 7, "comm": "wings-worker-0", "role": "wings_worker",
                         "active": True, "cpu_ns": 5, "runqueue_wait_ns": 2,
                         "timeslices": 1, "samples": [[0, 5, 2, 1]]}],
        }
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory) / "run"
            report = measure.write_thread_schedstat(destination, statistics)
            encoded = (Path(directory) / report["path"]).read_bytes()
            self.assertEqual(hashlib.sha256(encoded).hexdigest(), report["sha256"])
            self.assertEqual(json.loads(encoded)["threads"][0]["samples"], [[0, 5, 2, 1]])
            self.assertNotIn("samples", report["threads"][0])
            self.assertEqual(report["threads"][0]["tid"], 7)


if __name__ == "__main__":
    unittest.main()
