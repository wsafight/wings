import shutil
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import measure_cpu


class FakeProc:
    def __init__(self, root, pid=100):
        self.root = Path(root)
        self.pid = pid
        self.task = self.root / str(pid) / "task"
        self.task.mkdir(parents=True)

    def thread(self, tid, comm, values=(0, 0, 0)):
        directory = self.task / str(tid)
        directory.mkdir()
        (directory / "comm").write_text(comm + "\n")
        self.values(tid, values)

    def values(self, tid, values):
        (self.task / str(tid) / "schedstat").write_text(" ".join(map(str, values)) + "\n")

    def remove(self, tid):
        shutil.rmtree(self.task / str(tid))


class ThreadSchedstatTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="wings-schedstat-")
        self.proc = FakeProc(self.temporary.name)
        self.now = 1_000_000_000
        self.trace = None

    def tearDown(self):
        self.temporary.cleanup()

    def sampler(self, runtime="wings"):
        self.trace = measure_cpu.ThreadSchedstat(
            self.proc.pid, proc_root=self.proc.root, clock=lambda: self.now, runtime=runtime)
        self.trace.sample()
        return self.trace

    def advance(self, ns=10_000_000):
        self.now += ns
        self.trace.sample()

    def test_discovers_roles_and_reports_nonzero_interval_deltas(self):
        self.proc.thread(100, "beam_open_loop")
        self.proc.thread(101, "wings-worker-0")
        self.proc.thread(102, "wings-worker-1")
        self.proc.thread(103, "wings-deadline-")
        trace = self.sampler()
        self.assertEqual(trace.statistics()["status"], "ok")
        self.assertEqual(trace.threads[100]["role"], "driver")
        self.assertEqual(trace.threads[101]["role"], "wings_worker")
        self.assertEqual(trace.threads[103]["role"], "wings_timer")

        self.proc.values(101, (100, 200, 3))
        self.advance()
        self.proc.values(101, (160, 280, 5))
        self.advance()
        statistics = trace.statistics()
        thread = next(row for row in statistics["threads"] if row["tid"] == 101)
        self.assertEqual(thread["samples"], [[1, 60, 80, 2]])
        self.assertEqual(thread["cpu_ns"], 60)
        self.assertEqual(thread["runqueue_wait_ns"], 80)
        self.assertEqual(thread["timeslices"], 2)
        self.assertEqual(statistics["intervals"][1], [1_010_000_000, 1_020_000_000])
        self.assertEqual(statistics["sample_rows"], 1)

    def test_interval_clock_is_read_after_per_tid_schedstat_reads(self):
        self.proc.thread(100, "driver")
        trace = self.sampler()
        original_read = measure_cpu.read

        def advancing_read(path, maximum=65536):
            text = original_read(path, maximum)
            if str(path).endswith("schedstat"):
                self.now += 7
            return text

        self.now = 2_000_000_000
        with patch.object(measure_cpu, "read", side_effect=advancing_read):
            trace.sample()
        statistics = trace.statistics()
        self.assertEqual(statistics["status"], "ok")
        self.assertEqual(statistics["intervals"], [[1_000_000_000, 2_000_000_007]])

    def test_statistics_during_an_active_sample_returns_a_bounded_error(self):
        self.proc.thread(100, "driver")
        trace = self.sampler()
        trace._lock.acquire()
        try:
            statistics = trace.statistics()
        finally:
            trace._lock.release()
        self.assertEqual(statistics["status"], "error")
        self.assertIn("active", statistics["error"])
        self.assertEqual(statistics["threads"], [])
        self.assertEqual(statistics["intervals"], [])

    def test_marks_a_disappeared_tid_inactive_without_regression(self):
        self.proc.thread(100, "driver")
        self.proc.thread(101, "wings-worker-0")
        trace = self.sampler()
        self.proc.values(101, (10, 20, 1))
        self.advance()
        self.proc.remove(101)
        self.advance()
        statistics = trace.statistics()
        self.assertEqual(statistics["status"], "ok")
        thread = next(row for row in statistics["threads"] if row["tid"] == 101)
        self.assertFalse(thread["active"])
        self.assertEqual(thread["samples"], [])

    def test_missing_task_root_after_child_exit_is_not_a_sampling_error(self):
        self.proc.thread(100, "driver")
        trace = self.sampler()
        shutil.rmtree(self.proc.task.parent)
        trace.tick = 0
        self.advance()
        statistics = trace.statistics()
        self.assertEqual(statistics["status"], "ok")
        self.assertTrue(statistics["task_root_missing_after_exit"])
        self.assertIs(trace.threads[100]["active"], False)

    def test_thread_limit_prioritizes_driver_and_workers(self):
        self.proc.thread(100, "driver")
        self.proc.thread(101, "wings-worker-0")
        self.proc.thread(102, "wings-deadline-")
        for tid in range(200, 270):
            self.proc.thread(tid, "other")
        trace = self.sampler()
        self.assertEqual(len(trace.threads), trace.MAX_THREADS)
        self.assertTrue(trace.truncated)
        self.assertIn(100, trace.threads)
        self.assertIn(101, trace.threads)
        self.assertIn(102, trace.threads)
        self.assertEqual(trace.statistics()["status"], "ok")

    def test_schedstat_regression_is_an_error(self):
        self.proc.thread(100, "driver")
        trace = self.sampler()
        self.proc.values(100, (100, 100, 1))
        self.advance()
        self.proc.values(100, (99, 100, 1))
        self.advance()
        self.assertEqual(trace.statistics()["status"], "error")
        self.assertIn("regressed", trace.error)

    def test_malformed_schedstat_is_an_error(self):
        self.proc.thread(100, "driver")
        trace = self.sampler()
        (self.proc.task / "100" / "schedstat").write_text("1 2\n")
        self.advance()
        self.assertEqual(trace.statistics()["status"], "error")
        self.assertIn("schedstat", trace.error)

    def test_clock_regression_is_an_error(self):
        self.proc.thread(100, "driver")
        trace = self.sampler()
        self.now -= 1
        trace.sample()
        self.assertEqual(trace.statistics()["status"], "error")
        self.assertIn("clock", trace.error)

    def test_beam_threads_are_not_labelled_as_wings_workers(self):
        self.proc.thread(100, "beam.smp")
        self.proc.thread(101, "beam.smp")
        trace = self.sampler(runtime="beam")
        self.assertEqual({state["role"] for state in trace.threads.values()}, {"beam_thread"})
        self.assertEqual(trace.statistics()["runtime"], "beam")


if __name__ == "__main__":
    unittest.main()
