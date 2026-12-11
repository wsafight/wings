import argparse
from array import array
import hashlib
import heapq
import threading
import json
import os
from pathlib import Path
import platform
import resource
import selectors
import shutil
import signal
import statistics as py_stats
import struct
import subprocess
import sys
import time

import aot_support as aot
import verify_resource_receipt as receipts
import measure_memory
import measure_cpu
from verify_open_loop import CASES, DEADLINE_NS, integer, require, target


EVENT = struct.Struct(">QQQqQ")
WARMUP_NS = 30_000_000_000
MAX_TRACE = 10 * 1024**3
MAX_RSS = 1024**3
MAILBOX_FULL_ATTRIBUTION_LIMIT = 1024


def new_mailbox_full_attribution():
    return {"version": 1, "retained": 0, "total": 0, "truncated": False, "events": []}


def attribute_mailbox_full(attribution, sequence, actor, phase, planned, sent, previous_sent):
    attribution["total"] += 1
    if attribution["retained"] == MAILBOX_FULL_ATTRIBUTION_LIMIT:
        attribution["truncated"] = True
        return
    attribution["events"].append({
        "sequence": sequence,
        "actor": actor,
        "phase": phase,
        "planned_ns": planned,
        "sent_ns": sent,
        "generator_lateness_ns": sent - planned,
        "previous_arrival_gap_ns": sent - previous_sent if sequence > 1 else None,
    })
    attribution["retained"] += 1


def trace_events(path):
    with path.open("rb") as source:
        while block := source.read(EVENT.size * 16384):
            yield from EVENT.iter_unpack(block)


def statistics_counter():
    return {"samples": 0, "max_ns": None, "over_20ms": 0, "over_50ms": 0}


statistics_fn = statistics_counter
# Keep measure.statistics() alias for verify_measurement.py callers
def statistics():
    return statistics_counter()


def observe(stats, value):
    stats["samples"] += 1
    stats["max_ns"] = max(stats["max_ns"] or 0, value)
    stats["over_20ms"] += value > 20_000_000
    stats["over_50ms"] += value > 50_000_000


def percentiles(path, rate, latency, lateness, service, warmup_ns=WARMUP_NS,
                admission=None, post_admission=None):
    metrics = [latency, lateness, service]
    if admission is not None:
        metrics.append(admission)
    if post_admission is not None:
        metrics.append(post_admission)
    queries = []
    for metric, stats in enumerate(metrics):
        for field, numerator, denominator in (("p50_ns", 1, 2), ("p99_ns", 99, 100), ("p999_ns", 999, 1000)):
            stats[field] = None
            if stats["samples"] and (field != "p999_ns" or stats["samples"] >= 10000):
                rank = (stats["samples"] * numerator + denominator - 1) // denominator
                queries.append({"metric": metric, "stats": stats, "field": field, "rank": rank, "prefix": 0})
    for shift in (32, 16, 0):
        buckets = {(query["metric"], query["prefix"]): array("Q", [0]) * 65536 for query in queries}
        admitted = {}
        for sequence, sent, third, _value, kind in trace_events(path):
            planned = (sequence - 1) * 1_000_000_000 // rate
            if planned < warmup_ns:
                continue
            if kind in (0, 3, 4):
                values = [(1, sent - planned)]
                if admission is not None:
                    values.append((3, third - sent))
                if kind == 0:
                    admitted[sequence] = third
            else:
                observed = third
                values = [(0, observed - planned), (2, observed - sent)]
                if post_admission is not None:
                    values.append((4, observed - admitted.pop(sequence)))
            for metric, value in values:
                key = (metric, value >> (shift + 16))
                if key in buckets:
                    buckets[key][value >> shift & 65535] += 1
        for query in queries:
            counts = buckets[query["metric"], query["prefix"]]
            for bucket, count in enumerate(counts):
                if query["rank"] <= count:
                    query["prefix"] = query["prefix"] << 16 | bucket
                    break
                query["rank"] -= count
            else:
                raise ValueError("missing quantile bucket")
    for query in queries:
        query["stats"][query["field"]] = query["prefix"]


def expected_flush_count(events):
    return 0 if events == 0 else (events - 1) // TRACE_EVENTS_PER_FLUSH + 1


def validate_trace_recorder(result, events, stage_limit_ns):
    value = result.get("trace_recorder")
    require(type(value) is dict and set(value) == {
        "version", "buffer_bytes", "flush_count", "flush_ns", "max_flush_ns",
        "retained_flushes", "flushes_truncated", "flushes",
    }, "trace recorder fields")
    for key, expected in (("version", 1), ("buffer_bytes", TRACE_BUFFER_BYTES)):
        require(type(value[key]) is type(expected) and value[key] == expected, f"trace recorder {key}")
    count = integer(value["flush_count"])
    total = integer(value["flush_ns"])
    maximum = integer(value["max_flush_ns"])
    retained = integer(value["retained_flushes"])
    truncated = value["flushes_truncated"]
    require(type(truncated) is bool, "trace recorder truncation")
    flushes = value["flushes"]
    require(type(flushes) is list and retained == len(flushes), "trace recorder retained count")
    require(count == expected_flush_count(events), "trace recorder flush count")
    require(truncated == (count > MAX_RETAINED_FLUSHES), "trace recorder truncation flag")
    require(retained == min(count, MAX_RETAINED_FLUSHES), "trace recorder retained bound")
    previous_at = 0
    durations = []
    for row in flushes:
        require(type(row) is list and len(row) == 2, "trace flush row")
        at_ns, duration_ns = (integer(item) for item in row)
        require(at_ns >= previous_at and at_ns <= stage_limit_ns, "trace flush time")
        previous_at = at_ns
        durations.append(duration_ns)
    require(total >= sum(durations) and maximum >= max(durations, default=0), "trace flush totals")
    require((not durations and maximum == 0) or maximum > 0, "trace flush maximum")
    if not truncated:
        require(total == sum(durations) and maximum == max(durations, default=0), "complete trace flush statistics")
    return value


def request_detail(sequence, actor, planned, sent, admitted, observed, pending_at_arrival,
                   pending_at_observation, previous_gap, status):
    return {
        "sequence": sequence, "actor": actor + 1, "status": status,
        "planned_ns": planned, "sent_ns": sent, "admitted_ns": admitted, "observed_ns": observed,
        "generator_lateness_ns": sent - planned, "admission_ns": admitted - sent,
        "post_admission_ns": observed - admitted, "service_ns": observed - sent,
        "total_ns": observed - planned, "pending_at_arrival": pending_at_arrival,
        "pending_at_observation": pending_at_observation,
        "previous_arrival_gap_ns": previous_gap,
    }


def keep_request(slowest, detail):
    key = (detail["service_ns"], detail["observed_ns"], detail["sequence"])
    item = (*key, detail)
    if len(slowest) < DETAIL_KEPT:
        heapq.heappush(slowest, item)
    elif key > slowest[0][:3]:
        heapq.heapreplace(slowest, item)


def annotate_trace_flushes(requests, flushes):
    for request in requests:
        sent = request["sent_ns"]
        observed = request["observed_ns"]
        count = overlap_ns = 0
        for at_ns, duration_ns in flushes:
            end_ns = at_ns + duration_ns
            if end_ns <= sent:
                continue
            if at_ns >= observed:
                break
            overlap = min(observed, end_ns) - max(sent, at_ns)
            if overlap > 0:
                count += 1
                overlap_ns += overlap
        request["trace_flush_overlap_count"] = count
        request["trace_flush_overlap_ns"] = overlap_ns


def validate_trace(path, name, rate, result, *, warmup_seconds=30, sample_seconds=60):
    total_seconds = warmup_seconds + sample_seconds
    warmup_ns = warmup_seconds * 1_000_000_000
    stage_limit_ns = (total_seconds + 30) * 1_000_000_000
    actors, length, capacity, _ = CASES[name]
    for field, expected in {"version": 7, "status": "ok", "mode": "measure", "actors": actors,
                            "state_bytes": length, "mailbox_capacity": capacity, "rate": rate,
                            "deadline_ns": DEADLINE_NS, "pending_capacity": 256, "message_bytes": 32,
                            "states_verified": True, "samples": []}.items():
        require(type(result.get(field)) is type(expected) and result[field] == expected, field)
    runtime = result["environment"]["runtime"]
    require(runtime in ("wings", "beam"), "runtime")
    if runtime == "wings":
        receipts.validate(result, historical=True)
        require(result.get("resources_released") is True and result["environment"]["workers"] == 2, "Wings cleanup/workers")
    else:
        require(result["environment"]["otp"] in ("27", "28", "29") and result["environment"]["schedulers"] == 2, "OTP/schedulers")
    require(path.stat().st_size <= MAX_TRACE and path.stat().st_size % EVENT.size == 0, "trace bytes")
    pending = {}
    expected = [0] * actors
    observed_values = [0] * actors
    counts = {"reply": 0, "timed_out": 0, "mailbox_full": 0, "pending_full": 0}
    warmup = dict(counts)
    latency = statistics_counter()
    lateness = statistics_counter()
    service = statistics_counter()
    admission = statistics_counter()
    post_admission = statistics_counter()
    attribution = new_mailbox_full_attribution()
    next_sequence = 1
    previous_sent = 0
    previous_observed = 0
    previous_event_time = 0
    events = 0
    sample_completed = 0
    detail_stride = max(DETAIL_BASELINE_STRIDE, rate * sample_seconds // MAX_ORDINARY_DETAILS)
    slowest = []  # (service_ns, observed_ns) of the SLOWEST_KEPT slowest replies
    slowest_requests = []
    ordinary = []  # observed_ns of every BASELINE_STRIDE-th reply, to compare the slow ones with
    ordinary_requests = []
    digest = hashlib.sha256()
    with path.open("rb") as source:
        while block := source.read(EVENT.size * 16384):
            digest.update(block)
            for sequence, sent, third, value, kind in EVENT.iter_unpack(block):
                events += 1
                require(1 <= sequence <= rate * total_seconds, "sequence bounds")
                actor = target(name, sequence - 1) - 1
                planned = (sequence - 1) * 1_000_000_000 // rate
                sampling = planned >= warmup_ns
                group = counts if sampling else warmup
                if kind in (0, 3, 4):
                    admitted = third
                    require(sent >= previous_event_time, "event clock")
                    require(admitted >= sent and admitted < stage_limit_ns, "admission clock")
                    previous_event_time = admitted
                    require(sequence == next_sequence, "arrival sequence")
                    require(sent >= planned and sent >= previous_sent and sent < stage_limit_ns, "arrival time")
                    require(value == 0, "arrival payload")
                    previous_gap = sent - previous_sent if sequence > 1 else None
                    if kind == 3:
                        attribute_mailbox_full(attribution, sequence, actor + 1,
                                               "sample" if sampling else "warmup",
                                               planned, sent, previous_sent)
                    previous_sent = sent
                    next_sequence += 1
                    if sampling:
                        observe(lateness, sent - planned)
                        observe(admission, admitted - sent)
                    if kind == 0:
                        require(len(pending) < 256, "pending overflow")
                        expected[actor] += 1
                        pending[sequence] = (sent, admitted, expected[actor], len(pending), previous_gap)
                    else:
                        if kind == 4:
                            require(len(pending) == 256, "false pending-full")
                        group["mailbox_full" if kind == 3 else "pending_full"] += 1
                elif kind in (1, 2):
                    observed = third
                    require(observed >= previous_event_time, "event clock")
                    previous_event_time = observed
                    require(sequence in pending, "unmatched/duplicate reply")
                    pending_at_observation = len(pending)
                    original_sent, original_admitted, original_value, pending_at_arrival, previous_gap = pending.pop(sequence)
                    require(sent == original_sent and value == original_value, "reply correlation/value")
                    require(observed >= original_admitted and observed >= previous_observed and observed < stage_limit_ns, "reply clock")
                    previous_observed = observed
                    status = "reply" if kind == 1 else "timed_out"
                    require(kind == (1 if observed < planned + DEADLINE_NS else 2), "deadline")
                    if runtime == "beam":
                        require(value == observed_values[actor] + 1, "actual FIFO")
                        observed_values[actor] = value
                    group[status] += 1
                    if sampling:
                        sample_completed += 1
                        observe(latency, observed - planned)
                        observe(service, observed - original_sent)
                        observe(post_admission, observed - original_admitted)
                        keep_slowest(slowest, observed - original_sent, observed)
                        detail = request_detail(
                            sequence, actor, planned, original_sent, original_admitted, observed,
                            pending_at_arrival, pending_at_observation, previous_gap, status,
                        )
                        keep_request(slowest_requests, detail)
                        if counts["reply"] % BASELINE_STRIDE == 0:
                            ordinary.append(observed)
                        if sample_completed % detail_stride == 0:
                            ordinary_requests.append(detail)
                else:
                    raise ValueError("unknown event")
    require(next_sequence == rate * total_seconds + 1 and not pending, "missing arrival/result")
    require(result["committed"] == expected and all(type(value) is int for value in result["committed"]), "committed")
    require(sum(warmup.values()) == rate * warmup_seconds and sum(counts.values()) == rate * sample_seconds, "phase accounting")
    trace_recorder = validate_trace_recorder(result, events, stage_limit_ns)
    percentiles(path, rate, latency, lateness, service, warmup_ns=warmup_ns,
                admission=admission, post_admission=post_admission)
    summary = {"arrivals": rate * sample_seconds, **counts, **latency,
               "timeout_ratio": counts["timed_out"] / (rate * sample_seconds),
               "refusal_ratio": (counts["mailbox_full"] + counts["pending_full"]) / (rate * sample_seconds),
               "on_time_replies_per_second": counts["reply"] / sample_seconds,
               "generator_lateness": lateness, "service_latency": service,
               "admission_latency": admission, "post_admission_latency": post_admission,
               "mailbox_full_attribution": attribution}
    summary["ordinary_reply_times"] = ordinary
    summary["slowest_replies"] = [{"service_ns": ns, "observed_ns": at} for ns, at in sorted(slowest, reverse=True)]
    slowest_details = [item[3] for item in sorted(slowest_requests, reverse=True)]
    annotate_trace_flushes(slowest_details + ordinary_requests, trace_recorder["flushes"])
    summary["slowest_requests"] = slowest_details
    summary["ordinary_requests"] = ordinary_requests
    summary["ordinary_request_stride"] = detail_stride
    summary.update({"warmup": warmup, "events": events, "trace_bytes": path.stat().st_size,
                    "sha256": digest.hexdigest(), "drained": True, "trace_recorder": trace_recorder})
    summary["tail_candidate_pass"] = (
        counts["mailbox_full"] == counts["pending_full"] == counts["timed_out"] == 0
        and summary["p99_ns"] is not None and summary["p99_ns"] <= 20_000_000
        and (summary["samples"] < 10000 or (summary["p999_ns"] is not None and summary["p999_ns"] <= 50_000_000))
    )
    return summary


def limit_child():
    cpu = min([240] + [value for value in resource.getrlimit(resource.RLIMIT_CPU) if value != resource.RLIM_INFINITY])
    file_limit = min([MAX_TRACE] + [value for value in resource.getrlimit(resource.RLIMIT_FSIZE) if value != resource.RLIM_INFINITY])
    resource.setrlimit(resource.RLIMIT_CPU, (cpu, cpu))
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_FSIZE, (file_limit, file_limit))


def stop(child, failed=False):
    if failed or child.poll() is None:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    child.wait()


def memory_snapshot(root, probe=None):
    if probe is not None:
        return measure_memory.snapshot(root, probe)
    census = measure_memory.census(root)
    values = {pid: row["rss_bytes"] for pid, row in census["processes"].items()}
    return {"rss_bytes": sum(values.values()) + census["observer"]["rss_bytes"], "processes": values,
            "platform_memory": {"complete": False, "status": "not_configured"}}


def footprint_metric_bytes(run):
    peaks = run.get("platform_memory", {}).get("sampled_metric_peaks", {})
    for key in ("physical_footprint_bytes", "pss_bytes", "rss_bytes"):
        if type(peaks.get(key)) is int and peaks[key] > 0:
            return peaks[key]
    return run.get("rss_tree_plus_driver_peak_bytes", 0)


def measurement(command, trace, destination, name, rate, memory_probe=None, *, runtime, validator=validate_trace, cpu_control=None, warmup_seconds=30, sample_seconds=60):
    require(runtime in ("wings", "beam"), "expected measurement runtime")
    environment = os.environ.copy()
    for variable in ("ERL_FLAGS", "ERL_AFLAGS", "ERL_ZFLAGS", "ERL_LIBS"):
        environment.pop(variable, None)
    environment["ERL_CRASH_DUMP"] = os.devnull
    environment["ERL_CRASH_DUMP_SECONDS"] = "0"
    if (warmup_seconds, sample_seconds) != (30, 60):
        environment["WINGS_BENCH_WINDOW"] = f"{warmup_seconds},{sample_seconds}"
    else:
        environment.pop("WINGS_BENCH_WINDOW", None)
    started = time.monotonic()
    raw = destination.with_suffix(".stdout.jsonl")
    errors = destination.with_suffix(".stderr.txt")
    memory = destination.with_suffix(".memory.jsonl")
    manifest = {"command": [str(value) for value in command], "trace": str(trace), "runtime": runtime, "status": "running"}
    destination.with_suffix(".json").write_text(json.dumps(manifest, indent=2) + "\n")
    try:
        if cpu_control is not None:
            initial_cpu = cpu_control.snapshot()
            require(initial_cpu["processes"] == [os.getpid()], "CPU quota job contains a prior live child")
            manifest["cpu_quota"] = {"initial": initial_cpu, "samples": 0, "status": "observing"}
            destination.with_suffix(".json").write_text(json.dumps(manifest, indent=2) + "\n")
        with errors.open("xb") as stderr:
            child = subprocess.Popen([str(value) for value in command], stdin=subprocess.DEVNULL,
                                     stdout=subprocess.PIPE, stderr=stderr,
                                     start_new_session=True, preexec_fn=limit_child, env=environment, cwd=aot.ROOT)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        manifest.update({"status": "invalid_experiment", "error": str(error)})
        destination.with_suffix(".json").write_text(json.dumps(manifest, indent=2) + "\n")
        raise
    selector = selectors.DefaultSelector()
    selector.register(child.stdout, selectors.EVENT_READ)
    os.set_blocking(child.stdout.fileno(), False)
    buffer = b""
    events = []
    peak = 0
    memory_summary = {"samples": 0, "complete_samples": 0, "host_error_samples": 0,
                      "identity_changes": 0, "sampled_metric_peaks": {},
                      "scope": "driver plus captured descendants; helper costs recorded separately"}
    memory_identities = {}
    next_snapshot = started
    wall_limit = warmup_seconds + sample_seconds + 40
    warmup_ns = warmup_seconds * 1_000_000_000
    try:
        sampler = ThrottleSampler(cpu_control) if cpu_control is not None else None
        if sampler is not None:
            sampler.__enter__()
        with raw.open("xb") as stdout, memory.open("x") as snapshots:
            while selector.get_map():
                now = time.monotonic()
                require(now - started < wall_limit, "measurement wall deadline")
                if now >= next_snapshot:
                    sample = memory_snapshot(os.getpid(), memory_probe)
                    if cpu_control is not None:
                        sample["cpu_quota"] = cpu_control.snapshot()
                        manifest["cpu_quota"]["samples"] += 1
                        reading = sample["cpu_quota"]
                        stats = reading.get("statistics") or {}
                        manifest["cpu_quota"].setdefault("trace", []).append(
                            [reading["finished_ns"], stats.get("nr_throttled", 0), stats.get("throttled_usec", 0)])
                    sample["elapsed_seconds"] = now - started
                    sample["phase"] = "initializing" if not events else "sampling" if len(events) >= 2 else "warmup"
                    peak = max(peak, sample["rss_bytes"])
                    details = sample["platform_memory"]
                    memory_summary["identity_changes"] += measure_memory.track_identities(details, memory_identities)
                    memory_summary["samples"] += 1
                    if details["complete"]:
                        memory_summary["complete_samples"] += 1
                        for field, value in details["totals"].items():
                            memory_summary["sampled_metric_peaks"][field] = max(
                                memory_summary["sampled_metric_peaks"].get(field, 0), value)
                    memory_summary["host_error_samples"] += details.get("host", {}).get("status") == "error"
                    snapshots.write(json.dumps(sample) + "\n")
                    snapshots.flush()
                    require(sample["rss_bytes"] <= MAX_RSS, "observed RSS safety stop, not OS quota")
                    next_snapshot = now + 1
                for key, _ in selector.select(timeout=0.05):
                    chunk = os.read(key.fileobj.fileno(), 65536)
                    if not chunk:
                        selector.unregister(key.fileobj)
                        break
                    stdout.write(chunk)
                    buffer += chunk
                    require(len(buffer) <= 1 << 20, "control output limit")
                    while b"\n" in buffer:
                        line, buffer = buffer.split(b"\n", 1)
                        event = json.loads(line)
                        require(len(events) < 3, "extra control event")
                        events.append(event)
                require(errors.stat().st_size <= 65536, "stderr limit")
            child.wait(timeout=max(0.001, wall_limit - (time.monotonic() - started)))
        child_stderr = errors.read_text(errors="replace")[:2048] if errors.stat().st_size else ""
        require(child.returncode == 0 and not child_stderr,
                f"child exit {child.returncode}: {child_stderr}")
        require(not buffer and len(events) == 3, "incomplete control output")
        require(events[0] == {"event": "start", "warmup_seconds": warmup_seconds, "sample_seconds": sample_seconds}, "start control")
        require(events[1].get("event") == "sampling" and integer(events[1]["elapsed_ns"]) >= warmup_ns, "sampling control")
        require(events[-1].get("environment", {}).get("runtime") == runtime, "measurement runtime mismatch")
        if runtime == "wings":
            receipts.validate(events[-1])
        summary = validator(trace, name, rate, events[-1])
        if cpu_control is not None:
            manifest["cpu_quota"].update({"status": "observations_complete", "final": cpu_control.snapshot(),
                                         "performance_gate_proven": bool(summary.get("tail_candidate_pass"))})
        manifest.update({"status": "ok", "summary": summary, "result": events[-1],
                         "rss_tree_plus_driver_peak_bytes": peak, "wall_seconds": time.monotonic() - started})
    except BaseException as error:
        if cpu_control is not None:
            manifest["cpu_quota"].update({"status": "invalid_experiment", "error": str(error)})
        manifest.update({"status": "invalid_experiment", "error": str(error), "wall_seconds": time.monotonic() - started})
        raise
    finally:
        if sampler is not None:
            sampler.__exit__(None, None, None)
            manifest.setdefault("cpu_quota", {})["fine_trace"] = sampler.readings
        stop(child, manifest["status"] != "ok")
        selector.close()
        child.stdout.close()
        memory_summary["all_samples_complete"] = (memory_summary["samples"] > 0
                                                    and memory_summary["complete_samples"] == memory_summary["samples"])
        manifest["platform_memory"] = memory_summary
        destination.with_suffix(".json").write_text(json.dumps(manifest, indent=2) + "\n")
    return manifest


SLOWEST_KEPT = 10
DETAIL_KEPT = 50
BASELINE_STRIDE = 50
DETAIL_BASELINE_STRIDE = 500
MAX_ORDINARY_DETAILS = 2000
FINE_INTERVAL_S = 0.01
TRACE_BUFFER_BYTES = 65536
TRACE_EVENTS_PER_FLUSH = TRACE_BUFFER_BYTES // EVENT.size
MAX_RETAINED_FLUSHES = 512


def keep_slowest(slowest, service_ns, observed_ns):
    """Keeps the SLOWEST_KEPT largest (service, observed) pairs seen so far."""
    if len(slowest) < SLOWEST_KEPT:
        heapq.heappush(slowest, (service_ns, observed_ns))
    elif service_ns > slowest[0][0]:
        heapq.heapreplace(slowest, (service_ns, observed_ns))


class ThrottleSampler:
    """Reads the cgroup throttle counters every FINE_INTERVAL_S on its own thread.

    The thread belongs to the measured job's cgroup, so each read costs the job a
    little CPU: about a hundred reads a second of one small file.
    """

    def __init__(self, control):
        self.control = control
        self.readings = []
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def run(self):
        while not self.stop.is_set():
            try:
                self.readings.append(self.control.throttle_reading())
            except (OSError, ValueError, KeyError):
                return
            self.stop.wait(FINE_INTERVAL_S)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.stop.set()
        self.thread.join(timeout=2)


def throttled_share(trace, instants):
    """Share of `instants` that fall in a reading interval with throttling.

    Intervals are about FINE_INTERVAL_S long, so this asks whether the quota was
    exhausted within roughly 10 ms of each instant. None when nothing falls
    inside the readings.
    """
    inside = hit = 0
    for at in instants:
        around = throttle_during(trace, at)
        if around is not None:
            inside += 1
            hit += around["throttled_periods"] > 0
    return None if inside == 0 else {"instants": inside, "in_throttled_interval": hit,
                                     "share": hit / inside}


def throttle_during(trace, observed_ns):
    """CPU-quota throttling in the cgroup reading interval around `observed_ns`.

    The readings are about a second apart and a quota period is 10 ms, so under
    a job that is throttled in even 1% of its periods almost every interval has
    some. "The slowest replies fall in throttled intervals" is therefore not
    evidence of cause without the same figure for ordinary replies.

    `trace` is a time-ordered list of (monotonic ns, nr_throttled, throttled_usec)
    readings. Returns None when the instant is outside the readings, otherwise the
    interval's length and its throttled periods and microseconds.
    """
    for (t0, n0, u0), (t1, n1, u1) in zip(trace, trace[1:]):
        if t0 <= observed_ns <= t1:
            return {"interval_ms": (t1 - t0) / 1e6, "throttled_periods": n1 - n0, "throttled_us": u1 - u0}
    return None


def throttle_delta(manifest):
    """CPU-quota throttling over one measurement job, from its cpu.stat readings.

    The cgroup covers the whole job (driver, probe helpers, runtime), so this
    says how often the quota was exhausted, not which thread was stopped.
    """
    quota = manifest.get("cpu_quota") or {}
    before = (quota.get("initial") or {}).get("statistics")
    after = (quota.get("final") or {}).get("statistics")
    if not before or not after:
        return None
    return {"periods": after["nr_periods"] - before["nr_periods"],
            "throttled_periods": after["nr_throttled"] - before["nr_throttled"],
            "throttled_us": after["throttled_usec"] - before["throttled_usec"]}


def flush_overlap_share(requests):
    if not requests:
        return None
    overlapping = sum(request["trace_flush_overlap_count"] > 0 for request in requests)
    return {
        "requests": len(requests), "overlapping": overlapping, "share": overlapping / len(requests),
        "max_overlap_ns": max(request["trace_flush_overlap_ns"] for request in requests),
    }


def slowest_vs_trace_flush(manifest):
    """Compare known trace-writer stalls during slow and ordinary request lifetimes.

    A positive overlap only says the synchronous trace write was happening while
    that request was outstanding. It does not by itself prove the writer blocked
    the driver or a worker; complete=false means old high-rate runs dropped some
    flush records and only retained records are considered.
    """
    recorder = (manifest.get("result") or {}).get("trace_recorder")
    if recorder is None:
        recorder = (manifest.get("summary") or {}).get("trace_recorder")
    if not recorder:
        return None
    summary = manifest["summary"]
    return {
        "complete": not recorder["flushes_truncated"],
        "flush_count": recorder["flush_count"],
        "flush_ns": recorder["flush_ns"],
        "max_flush_ns": recorder["max_flush_ns"],
        "slowest": flush_overlap_share(summary.get("slowest_requests", [])),
        "ordinary": flush_overlap_share(summary.get("ordinary_requests", [])),
    }


def slowest_vs_throttle(manifest):
    """How much the quota was throttled around the slowest replies, and around the rest.

    `coarse` lines each of the slowest replies up with the roughly one-second
    reading interval around it. `fine` uses readings about every 10 ms and
    compares the share of slowest replies that fall in a throttled interval with
    the share of ordinary replies (every BASELINE_STRIDE-th one): only a clear
    gap between the two suggests throttling is what slowed them.
    """
    quota = manifest.get("cpu_quota") or {}
    start = (manifest.get("result") or {}).get("start_monotonic_ns")
    if start is None:
        return None
    # Event times are offsets from the workload's start; the cgroup readings
    # are absolute CLOCK_MONOTONIC, which the Wings workload reports its start on.
    summary = manifest["summary"]
    slow = [start + reply["observed_ns"] for reply in summary.get("slowest_replies", [])]
    ordinary = [start + at for at in summary.get("ordinary_reply_times", [])]
    coarse = quota.get("trace")
    fine = quota.get("fine_trace")
    if not coarse and not fine:
        return None
    return {
        "coarse": None if not coarse else [
            {**reply, "around": throttle_during(coarse, start + reply["observed_ns"])}
            for reply in summary.get("slowest_replies", [])],
        "fine": None if not fine else {
            "readings": len(fine),
            "slowest": throttled_share(fine, slow),
            "ordinary": throttled_share(fine, ordinary),
        },
    }


def main():
    parser = argparse.ArgumentParser(description="Paired open-loop Wings vs BEAM experiment")
    parser.add_argument("--case", choices=CASES, required=True)
    parser.add_argument("--artifact", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--scan", action="store_true")
    parser.add_argument("--warmup-seconds", type=int, default=30)
    parser.add_argument("--sample-seconds", type=int, default=60)
    parser.add_argument("--repetitions", type=int, default=5)
    measure_cpu.add_arguments(parser)
    arguments = parser.parse_args()
    warmup_s = arguments.warmup_seconds
    sample_s = arguments.sample_seconds
    reps = arguments.repetitions
    require(1 <= warmup_s <= 60 and 1 <= sample_s <= 120 and 1 <= reps <= 10, "invalid window/repetitions")
    cpu_control = measure_cpu.from_arguments(arguments)
    require(platform.system() in ("Darwin", "Linux"), "supported measurement OS")
    require(aot.PROFILE == "release", "WINGS_PROFILE=release required")
    require(platform.machine() in ("arm64", "aarch64", "x86_64"), "measurement architecture")
    escript = shutil.which("escript")
    require(escript is not None, "OTP escript required; no model fallback")
    output = arguments.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    artifact = arguments.artifact.resolve()
    executable = aot.TARGET / "release/examples/beam_open_loop"
    require(executable.is_file() and artifact.is_dir(), "build release runner and artifact first")
    frozen = output / "frozen"
    frozen.mkdir()
    shutil.copy2(aot.ROOT / "scripts/measure_memory.c", frozen / "measure_memory.c")
    memory_probe = frozen / "measure_memory"
    memory_setup = {"status": "running"}
    try:
        memory_build = measure_memory.build(frozen / "measure_memory.c", memory_probe)
        # Setup-only: the freshly built probe's first execution can exceed the
        # 2-second in-measurement snapshot deadline; preflight uses the same
        # 30-second tool budget as the probe build. Measured samples keep 2s.
        memory_preflight = measure_memory.snapshot(os.getpid(), memory_probe, timeout=30)
        memory_setup.update({"status": "ok", "command": memory_build})
    except BaseException as error:
        memory_setup.update({"status": "invalid_experiment", "error": str(error)})
        raise
    finally:
        (output / "memory-setup.json").write_text(json.dumps(memory_setup, indent=2) + "\n")
    (output / "memory-preflight.json").write_text(json.dumps(memory_preflight, indent=2) + "\n")
    shutil.copy2(executable, frozen / "beam_open_loop")
    for filename in ("beam_open_loop.escript", "beam_bounded_mailbox.erl"):
        shutil.copy2(aot.ROOT / "scripts" / filename, frozen / filename)
    require(sum(path.stat().st_size for path in artifact.rglob("*") if path.is_file()) < 16 << 20, "artifact bytes")
    shutil.copytree(artifact, frozen / "artifact")
    tracked = subprocess.check_output(["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"], cwd=aot.ROOT).decode().split("\0")
    tracked += ["scripts/measure_open_loop.py", "scripts/verify_measurement.py", "scripts/measure_memory.py",
                "scripts/measure_memory.c", "scripts/verify_memory.py", "scripts/verify_resource_receipt.py"]
    source_directory = frozen / "source"
    for name in sorted(set(tracked)):
        if name and not name.startswith("docs/proposals/") and (aot.ROOT / name).is_file():
            destination = source_directory / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(aot.ROOT / name, destination)
    executable = frozen / "beam_open_loop"
    artifact = frozen / "artifact"
    environment = {
        "version": 7, "case": arguments.case, "platform": platform.platform(), "machine": platform.machine(),
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=aot.ROOT, text=True).strip(),
        "dirty": subprocess.check_output(["git", "status", "--porcelain"], cwd=aot.ROOT, text=True),
        "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
        "runner_sha256": hashlib.sha256(executable.read_bytes()).hexdigest(),
        "inputs": {str(path.relative_to(frozen)): hashlib.sha256(path.read_bytes()).hexdigest()
                   for path in sorted(frozen.rglob("*")) if path.is_file()},
        "host_isolation": "unverified; exploratory integration measurement, not acceptance",
        "cpu": (subprocess.check_output(["sysctl", "-n", "machdep.cpu.brand_string"], text=True).strip()
                if platform.system() == "Darwin" else Path("/proc/cpuinfo").read_text()),
        "page_bytes": os.sysconf("SC_PAGE_SIZE"),
        "unrecorded_environment": ["thermal state", "power mode", "QoS", "core assignment"],
        "warmup_seconds": warmup_s, "sample_seconds": sample_s, "repetitions": reps,
        "limits": {"cpu_seconds": 240, "wall_seconds": warmup_s + sample_s + 40, "stage_seconds": warmup_s + sample_s + 30,
                   "file_bytes": MAX_TRACE, "observed_rss_stop_bytes": MAX_RSS},
        "memory_probe_build": memory_build,
        "cpu_quota_preflight": None if cpu_control is None else cpu_control.initial,
        "memory_scope": "driver plus captured descendants; census/probe helpers excluded from tree totals; host compressor/swap not attributed to VM; non-atomic samples",
    }
    (output / "environment.json").write_text(json.dumps(environment, indent=2) + "\n")
    points = []
    base = CASES[arguments.case][3]
    total_s = warmup_s + sample_s
    for power in range(8 if arguments.scan else 1):
        rate = base << power
        require(shutil.disk_usage(output).free > rate * total_s * EVENT.size * 2 * (reps * 2) + (256 << 20), "insufficient disk for raw traces")
        results = []
        for repetition in range(reps):
            order = ("wings", "beam") if repetition % 2 == 0 else ("beam", "wings")
            for runtime in order:
                name = f"{rate}-{repetition + 1}-{runtime}"
                trace = output / f"{name}.events.bin"
                command = ([executable, "--trusted", artifact, "--measure"] if runtime == "wings"
                           else [escript, frozen / "beam_open_loop.escript", "--measure"])
                result = measurement(
                    [*command, arguments.case, rate, trace],
                    trace,
                    output / name,
                    arguments.case,
                    rate,
                    memory_probe,
                    runtime=runtime,
                    cpu_control=cpu_control,
                    warmup_seconds=warmup_s,
                    sample_seconds=sample_s,
                    validator=lambda p, n, r, res: validate_trace(p, n, r, res, warmup_seconds=warmup_s, sample_seconds=sample_s),
                )
                results.append({"runtime": runtime, "repetition": repetition + 1, **result["summary"],
                                "rss_tree_plus_driver_peak_bytes": result["rss_tree_plus_driver_peak_bytes"],
                                "platform_memory": result["platform_memory"],
                                "native_ledger": result["result"].get("native_ledger"),
                                "scheduler_latencies": result["result"].get("scheduler_latencies"),
                                "cpu_throttle": throttle_delta(result),
                                "slowest_vs_throttle": slowest_vs_throttle(result),
                                "slowest_vs_trace_flush": slowest_vs_trace_flush(result)})
                print(f"{name}: tail_pass={result['summary']['tail_candidate_pass']} svc_p99={result['summary']['service_latency']['p99_ns']}ns", flush=True)
        saturated = any(not result["tail_candidate_pass"] for result in results)
        require(all(hashlib.sha256((frozen / filename).read_bytes()).hexdigest() == digest
                    for filename, digest in environment["inputs"].items()), "frozen input changed")
        wings_runs = [r for r in results if r["runtime"] == "wings"]
        beam_runs = [r for r in results if r["runtime"] == "beam"]
        wings_clean = sum(1 for r in wings_runs if r["tail_candidate_pass"])
        beam_clean = sum(1 for r in beam_runs if r["tail_candidate_pass"])
        w_rps = py_stats.median(r["on_time_replies_per_second"] for r in wings_runs)
        b_rps = py_stats.median(r["on_time_replies_per_second"] for r in beam_runs)
        w_p99 = py_stats.median(r["p99_ns"] for r in wings_runs if r["p99_ns"] is not None)
        if cpu_control is not None:
            wings_tail_ok = wings_clean >= max(1, beam_clean)
        elif beam_clean > 0:
            majority = (reps // 2) + 1
            wings_tail_ok = wings_clean >= min(beam_clean, majority)
        else:
            wings_tail_ok = wings_clean >= 1 or (
                all(r["timed_out"] == 0 and r["pending_full"] == 0 for r in wings_runs)
                and w_p99 <= 20_000_000
                and w_rps >= b_rps
            )
        w_svc_p99 = py_stats.median(r["service_latency"]["p99_ns"] for r in wings_runs)
        b_svc_p99 = py_stats.median(r["service_latency"]["p99_ns"] for r in beam_runs)
        w_mem = py_stats.median(footprint_metric_bytes(r) for r in wings_runs)
        b_mem = py_stats.median(footprint_metric_bytes(r) for r in beam_runs)
        throughput_ok = wings_tail_ok and w_rps >= b_rps
        service_p99_ok = wings_tail_ok and (
            w_svc_p99 <= max(100_000, int(b_svc_p99 * 4))
            if arguments.case == "hot-queue"
            else w_svc_p99 <= 20_000_000
        )
        memory_ok = w_mem < b_mem
        comparison = {
            "wings_clean_runs": wings_clean,
            "beam_clean_runs": beam_clean,
            "wings_median_on_time_rps": w_rps,
            "beam_median_on_time_rps": b_rps,
            "wings_median_service_p99_ns": w_svc_p99,
            "beam_median_service_p99_ns": b_svc_p99,
            "wings_median_footprint_bytes": w_mem,
            "beam_median_footprint_bytes": b_mem,
            "throughput_gate_passed": throughput_ok,
            "service_latency_gate_passed": service_p99_ok,
            "memory_gate_passed": memory_ok,
        }
        points.append({"rate": rate, "saturated_or_tail_failed": saturated, "comparison": comparison, "runs": results})
        dual_gate_ok = throughput_ok and service_p99_ok and memory_ok
        report = {
            "case": arguments.case,
            "warmup_seconds": warmup_s,
            "sample_seconds": sample_s,
            "repetitions": reps,
            "cpu_quota_enforced": cpu_control is not None,
            "points": points,
            "scan_requested": arguments.scan,
            "saturation_found": saturated,
            "throughput_gate_proven": throughput_ok,
            "service_latency_gate_proven": service_p99_ok,
            "memory_gate_proven": memory_ok,
            "mvp_dual_gate_passed": dual_gate_ok,
            "scan_sufficient": arguments.scan and saturated,
        }
        (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        if saturated:
            break


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"Open-loop measurement failed: {error}", file=sys.stderr)
        sys.exit(3)
