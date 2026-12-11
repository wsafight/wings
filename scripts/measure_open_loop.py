import argparse
from array import array
import bisect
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


def measurement(command, trace, destination, name, rate, memory_probe=None, *, runtime, validator=validate_trace,
                cpu_control=None, warmup_seconds=30, sample_seconds=60,
                memory_sampling=True, fine_throttle_sampling=True, thread_schedstat=False,
                request_trace=None):
    require(runtime in ("wings", "beam"), "expected measurement runtime")
    environment = os.environ.copy()
    for variable in ("ERL_FLAGS", "ERL_AFLAGS", "ERL_ZFLAGS", "ERL_LIBS",
                     "WINGS_REQUEST_TRACE_TARGETS", "WINGS_REQUEST_TRACE_STRIDE",
                     "WINGS_REQUEST_TRACE_MAX"):
        environment.pop(variable, None)
    if request_trace is not None and runtime == "wings":
        if request_trace.get("targets"):
            environment["WINGS_REQUEST_TRACE_TARGETS"] = ",".join(
                str(value) for value in request_trace["targets"])
        elif request_trace.get("stride"):
            environment["WINGS_REQUEST_TRACE_STRIDE"] = str(request_trace["stride"])
        if request_trace.get("max_requests") is not None:
            environment["WINGS_REQUEST_TRACE_MAX"] = str(request_trace["max_requests"])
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
    manifest = {"command": [str(value) for value in command], "trace": str(trace), "runtime": runtime, "status": "running",
                "observers": {"memory": memory_sampling, "fine_throttle": fine_throttle_sampling,
                              "thread_schedstat": thread_schedstat, "request_trace": request_trace}}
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
    memory_summary = {"enabled": memory_sampling, "samples": 0, "complete_samples": 0, "host_error_samples": 0,
                      "identity_changes": 0, "sampled_metric_peaks": {},
                      "scope": "driver plus captured descendants; helper costs recorded separately"}
    memory_identities = {}
    next_memory_snapshot = started if memory_sampling else float("inf")
    next_cpu_snapshot = started if cpu_control is not None else float("inf")
    wall_limit = warmup_seconds + sample_seconds + 40
    warmup_ns = warmup_seconds * 1_000_000_000
    sampler = None
    sched_sampler = None
    schedstat_statistics = None
    request_trace_report = None

    def close_schedstat():
        nonlocal sched_sampler, schedstat_statistics
        if sched_sampler is None:
            return schedstat_statistics
        statistics = sched_sampler.close()
        sched_sampler = None
        schedstat_statistics = statistics
        manifest["thread_schedstat"] = write_thread_schedstat(destination, statistics)
        return statistics

    try:
        sampler = (ThrottleSampler(cpu_control) if cpu_control is not None and fine_throttle_sampling else None)
        if sampler is not None:
            sampler.__enter__()
        if thread_schedstat:
            require(platform.system() == "Linux", "thread schedstat requires native Linux")
            sched_sampler = ThreadSchedstatSampler(child.pid, runtime)
            sched_sampler.__enter__()
        with raw.open("xb") as stdout, memory.open("x") as snapshots:
            while selector.get_map():
                now = time.monotonic()
                require(now - started < wall_limit, "measurement wall deadline")
                memory_due = now >= next_memory_snapshot
                cpu_due = now >= next_cpu_snapshot
                if memory_due or cpu_due:
                    sample = memory_snapshot(os.getpid(), memory_probe) if memory_due else {}
                    if cpu_due:
                        reading = cpu_control.snapshot()
                        manifest["cpu_quota"]["samples"] += 1
                        stats = reading.get("statistics") or {}
                        manifest["cpu_quota"].setdefault("trace", []).append(
                            [reading["finished_ns"], stats.get("nr_throttled", 0), stats.get("throttled_usec", 0)])
                        if memory_due:
                            sample["cpu_quota"] = reading
                        next_cpu_snapshot = now + 1
                    if memory_due:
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
                        next_memory_snapshot = now + 1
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
        request_trace_report = write_request_trace(destination, events[-1], summary)
        if thread_schedstat:
            statistics = close_schedstat()
            if statistics is not None:
                summary["schedstat_attribution"] = schedstat_vs_requests(summary, statistics, events[-1])
        if cpu_control is not None:
            manifest["cpu_quota"].update({"status": "observations_complete", "final": cpu_control.snapshot(),
                                         "performance_gate_proven": bool(summary.get("tail_candidate_pass"))})
        stored_result = events[-1]
        if request_trace_report is not None:
            stored_result = {**events[-1], "request_trace": request_trace_report}
        manifest.update({"status": "ok", "summary": summary, "result": stored_result,
                         "request_trace": request_trace_report,
                         "rss_tree_plus_driver_peak_bytes": peak, "wall_seconds": time.monotonic() - started})
    except BaseException as error:
        if cpu_control is not None:
            manifest["cpu_quota"].update({"status": "invalid_experiment", "error": str(error)})
        manifest.update({"status": "invalid_experiment", "error": str(error), "wall_seconds": time.monotonic() - started})
        raise
    finally:
        try:
            if sampler is not None:
                sampler.__exit__(None, None, None)
                manifest.setdefault("cpu_quota", {})["fine_trace"] = sampler.readings
            close_schedstat()
        finally:
            stop(child, manifest["status"] != "ok")
            selector.close()
            child.stdout.close()
            memory_summary["all_samples_complete"] = (
                memory_summary["samples"] > 0
                and memory_summary["complete_samples"] == memory_summary["samples"]
                if memory_sampling else None)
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

    def close(self):
        self.stop.set()
        self.thread.join(timeout=2)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.close()


class ThreadSchedstatSampler:
    """Samples child TID schedstat without adding work to the child itself."""

    def __init__(self, pid, runtime):
        self.trace = measure_cpu.ThreadSchedstat(pid, runtime=runtime)
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def run(self):
        while not self.stop.is_set():
            self.trace.sample()
            if self.trace.error is not None:
                return
            self.stop.wait(FINE_INTERVAL_S)

    def close(self):
        self.stop.set()
        self.thread.join(timeout=5)
        if self.thread.is_alive() and self.trace.error is None:
            self.trace.error = "schedstat sampler thread did not stop before its deadline"
        return self.trace.statistics()

    def __enter__(self):
        self.thread.start()
        return self


def write_thread_schedstat(destination, statistics):
    """Keep full interval/TID rows out of the request and report summaries."""
    path = destination.with_suffix(".schedstat.json")
    encoded = (json.dumps(statistics, separators=(",", ":")) + "\n").encode()
    path.write_bytes(encoded)
    threads = []
    for thread in statistics["threads"]:
        threads.append({key: thread[key] for key in (
            "tid", "comm", "role", "active", "cpu_ns", "runqueue_wait_ns", "timeslices")})
    return {
        "path": path.name, "sha256": hashlib.sha256(encoded).hexdigest(),
        "version": statistics["version"], "status": statistics["status"], "error": statistics["error"],
        "runtime": statistics["runtime"], "scope": statistics["scope"], "clock": statistics["clock"],
        "target_interval_ns": statistics["target_interval_ns"],
        "interval_count": statistics["interval_count"], "sample_rows": statistics["sample_rows"],
        "thread_limit": statistics["thread_limit"], "threads_truncated": statistics["threads_truncated"],
        "task_root_missing_after_exit": statistics["task_root_missing_after_exit"], "threads": threads,
        "sampler": "python measurement process; its own CPU is not in child TID rows",
        "attribution_limit": "whole sampling intervals; runqueue wait is not an exact request wakeup latency",
    }


REQUEST_TRACE_PHASES = {
    "admission", "send_return", "mailbox_publish", "ready_noop", "ready_enqueue",
    "envelope_pop", "slice_begin", "slice_end", "reply_publish", "observed",
}


def monotonic_origin_ns(result):
    """Absolute CLOCK_MONOTONIC time corresponding to workload offset zero.

    `start_monotonic_ns` is read a few instructions after the `Instant` origin;
    subtract that measured offset before adding trace event offsets.
    """
    if result.get("start_monotonic_ns") is None:
        return None
    start_ns = integer(result["start_monotonic_ns"])
    offset_ns = integer(result.get("start_monotonic_offset_ns", 0))
    require(start_ns >= offset_ns, "invalid monotonic start origin")
    return start_ns - offset_ns


def request_trace_rows(snapshot, start_ns):
    require(type(snapshot) is dict and snapshot.get("version") == 1, "request trace version")
    require(type(snapshot.get("clock")) is str and snapshot["clock"], "request trace clock")
    require(integer(snapshot.get("label_argument")) <= 16, "request trace label argument")
    sample_stride = integer(snapshot.get("sample_stride", 0))
    require(sample_stride <= 2**64 - 1, "request trace sample stride")
    targets = snapshot.get("targets")
    require(type(targets) is list and len(targets) <= 64
            and all(0 < integer(target) <= 2**64 - 1 for target in targets)
            and len(set(targets)) == len(targets), "request trace targets")
    if targets:
        require(sample_stride == 0, "request trace selector")
    require(snapshot.get("event_capacity_per_request") == 24, "request trace event capacity")
    require(type(snapshot.get("requests_truncated")) is bool, "request trace truncation")
    requests = snapshot.get("requests")
    require(type(requests) is list and len(requests) <= 64, "request trace request bound")
    rows = []
    seen = set()
    for request in requests:
        require(type(request) is dict, "request trace request")
        label = integer(request["label"], 1)
        trace_id = integer(request["trace_id"], 1)
        require(trace_id == len(rows) + 1 and trace_id not in seen, "request trace identity")
        seen.add(trace_id)
        require(type(request.get("events_dropped")) is bool, "request trace drop flag")
        integer(request["slot"])
        integer(request["generation"], 1)
        events = request["events"]
        require(type(events) is list and len(events) <= 24, "request trace events")
        by_phase = {}
        tids = set()
        previous_at = None
        for event in events:
            require(type(event) is dict and event["phase"] in REQUEST_TRACE_PHASES,
                    "request trace phase")
            at_ns = integer(event["at_ns"], 1)
            require(at_ns >= start_ns, "request trace clock origin")
            require(previous_at is None or at_ns >= previous_at,
                    "request trace event order")
            previous_at = at_ns
            integer(event["tid"])
            integer(event["detail"])
            require(event["worker"] is None or integer(event["worker"]) >= 0,
                    "request trace worker")
            tids.add(event["tid"])
            by_phase.setdefault(event["phase"], []).append(at_ns - start_ns)
        first = {phase: min(values) for phase, values in by_phase.items()}
        last = {phase: max(values) for phase, values in by_phase.items()}

        def elapsed(from_phase, to_phase, *, start="first", end="last"):
            starts = first if start == "first" else last
            ends = first if end == "first" else last
            if from_phase not in starts or to_phase not in ends:
                return None
            duration = ends[to_phase] - starts[from_phase]
            require(duration >= 0, "request trace phase order")
            return duration

        durations = {
            "admission_to_mailbox_publish_ns": elapsed(
                "admission", "mailbox_publish", end="first"),
            "mailbox_to_envelope_pop_ns": elapsed(
                "mailbox_publish", "envelope_pop", end="first"),
            "ready_to_envelope_pop_ns": elapsed(
                "ready_enqueue", "envelope_pop", end="first"),
            "envelope_pop_to_first_slice_begin_ns": elapsed(
                "envelope_pop", "slice_begin", end="first"),
            "first_slice_ns": elapsed("slice_begin", "slice_end", end="first"),
            "last_slice_end_to_reply_ns": elapsed(
                "slice_end", "reply_publish", start="last", end="first"),
            "reply_to_observed_ns": elapsed(
                "reply_publish", "observed", end="first"),
            "admission_to_observed_ns": elapsed(
                "admission", "observed", end="first"),
        }
        rows.append({
            "sequence": label, "trace_id": trace_id,
            "slot": integer(request["slot"]), "generation": integer(request["generation"]),
            "events_dropped": request["events_dropped"] is True,
            "event_count": len(events), "tids": sorted(tids),
            "first_offset_ns": first, "last_offset_ns": last, "durations_ns": durations,
            "complete": all(phase in first for phase in
                            ("admission", "mailbox_publish", "reply_publish", "observed")),
        })
    return rows


def write_request_trace(destination, result, summary):
    """Persist full phase events separately and retain bounded per-request timings."""
    snapshot = result.get("request_trace")
    if snapshot is None:
        return None
    start_ns = monotonic_origin_ns(result)
    require(start_ns is not None, "request trace clock origin")
    rows = request_trace_rows(snapshot, start_ns)
    path = destination.with_suffix(".request-trace.json")
    encoded = (json.dumps(snapshot, separators=(",", ":")) + "\n").encode()
    path.write_bytes(encoded)
    by_sequence = {row["sequence"]: row for row in rows}
    retained = summary.get("slowest_requests", []) + summary.get("ordinary_requests", [])
    matched = 0
    for request in retained:
        row = by_sequence.get(request["sequence"])
        if row is not None:
            matched += 1
            request["request_trace"] = {
                "trace_id": row["trace_id"], "tids": row["tids"],
                "first_offset_ns": row["first_offset_ns"],
                "last_offset_ns": row["last_offset_ns"],
                "durations_ns": row["durations_ns"], "complete": row["complete"],
                "events_dropped": row["events_dropped"],
            }
    report = {
        "version": 1, "path": path.name, "sha256": hashlib.sha256(encoded).hexdigest(),
        "clock": snapshot["clock"], "label_argument": snapshot["label_argument"],
        "sample_stride": snapshot["sample_stride"], "targets": snapshot["targets"],
        "requests_truncated": snapshot["requests_truncated"],
        "requests": rows, "matched_retained_requests": matched,
        "attribution_limit": (
            "selected requests only; phase boundaries can include scheduler and driver gaps; "
            "TID is the recording thread, not proof of runqueue wait or causal delay"
        ),
    }
    summary["request_trace_attribution"] = {
        "traced_requests": len(rows), "matched_retained_requests": matched,
        "requests_truncated": snapshot["requests_truncated"],
        "events_dropped_requests": sum(row["events_dropped"] for row in rows),
        "complete_requests": sum(row["complete"] for row in rows),
        "attribution_limit": report["attribution_limit"],
    }
    return report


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
    start = monotonic_origin_ns(manifest.get("result") or {})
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


def schedstat_vs_requests(summary, statistics, result):
    """Associate whole TID intervals overlapping each retained request.

    This is deliberately not a per-request on-CPU or runqueue decomposition.
    A TID's counters cover the complete sampling interval, and several requests
    can overlap the same interval. BEAM has no proven common clock mapping yet,
    so only its process-wide TID totals are reported.
    """
    unavailable = {
        "version": 1,
        "available": False,
        "status": statistics.get("status"),
        "reason": "BEAM monotonic clock mapping is not established; only TID totals are available"
                  if result.get("environment", {}).get("runtime") == "beam"
                  else "Wings CLOCK_MONOTONIC request mapping or schedstat observations unavailable",
        "attribution_limit": "whole intervals only; no exact wakeup-to-claim latency",
    }
    start_ns = monotonic_origin_ns(result)
    if (statistics.get("status") != "ok" or start_ns is None
            or result.get("environment", {}).get("runtime") != "wings"):
        return unavailable
    intervals = statistics.get("intervals", [])
    if not intervals:
        return unavailable
    activity = {}
    for thread in statistics["threads"]:
        for interval, cpu_ns, wait_ns, timeslices in thread["samples"]:
            row = activity.setdefault(interval, [])
            row.append({"tid": thread["tid"], "role": thread["role"],
                        "cpu_ns": cpu_ns, "runqueue_wait_ns": wait_ns,
                        "timeslices": timeslices})
    starts = [interval[0] for interval in intervals]

    def annotate(request):
        begin = start_ns + request["sent_ns"]
        end = start_ns + request["observed_ns"]
        index = max(0, bisect.bisect_right(starts, begin) - 1)
        selected = []
        overlap_ns = 0
        role_totals = {}
        tids = set()
        while index < len(intervals) and intervals[index][0] <= end:
            t0, t1 = intervals[index]
            if t1 >= begin and t0 <= end:
                selected.append(index)
                overlap_ns += max(0, min(end, t1) - max(begin, t0))
                for row in activity.get(index, []):
                    tids.add(row["tid"])
                    totals = role_totals.setdefault(row["role"], {
                        "cpu_ns": 0, "runqueue_wait_ns": 0, "timeslices": 0})
                    totals["cpu_ns"] += row["cpu_ns"]
                    totals["runqueue_wait_ns"] += row["runqueue_wait_ns"]
                    totals["timeslices"] += row["timeslices"]
            index += 1
        if not selected:
            request["schedstat"] = {"covered": False}
            return
        request["schedstat"] = {
            "covered": True,
            "interval_indexes": selected,
            "request_interval_overlap_ns": overlap_ns,
            "tids": sorted(tids),
            "whole_interval_by_role": role_totals,
        }

    requests = summary.get("slowest_requests", []) + summary.get("ordinary_requests", [])
    for request in requests:
        annotate(request)

    def group(items):
        covered = [request["schedstat"] for request in items if request["schedstat"]["covered"]]
        worker_wait = sum(row["whole_interval_by_role"].get("wings_worker", {}).get("runqueue_wait_ns", 0)
                          for row in covered)
        with_wait = sum(row["whole_interval_by_role"].get("wings_worker", {}).get("runqueue_wait_ns", 0) > 0
                        for row in covered)
        return {
            "requests": len(items), "covered": len(covered),
            "with_worker_wait_in_overlap": with_wait,
            "worker_wait_overlap_share": with_wait / len(covered) if covered else None,
            "whole_interval_worker_runqueue_wait_ns": worker_wait,
            "max_whole_interval_worker_runqueue_wait_ns": max(
                (row["whole_interval_by_role"].get("wings_worker", {}).get("runqueue_wait_ns", 0)
                 for row in covered), default=0),
        }

    return {
        "version": 1,
        "available": True,
        "complete": not statistics.get("threads_truncated", False),
        "clock": "Wings start_monotonic_ns plus request offsets; Python/Linux CLOCK_MONOTONIC",
        "interval_target_ns": statistics.get("target_interval_ns"),
        "slowest": group(summary.get("slowest_requests", [])),
        "ordinary": group(summary.get("ordinary_requests", [])),
        "attribution_limit": (
            "counters are whole sampling intervals shared by requests; tids identify active threads, "
            "not the thread that executed a particular request; runqueue wait is not exact wakeup latency"
        ),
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
    parser.add_argument("--disable-memory-sampler", action="store_true",
                        help="disable per-second memory/cgroup snapshots for observer A/B; invalidates memory acceptance")
    parser.add_argument("--disable-fine-throttle-sampler", action="store_true",
                        help="disable the 10 ms cgroup throttle reader for observer A/B")
    parser.add_argument("--thread-schedstat", action="store_true",
                        help="record Linux per-thread CPU/runqueue-wait deltas at the fine sampling interval")
    parser.add_argument("--request-trace-targets",
                        help="comma-separated request sequence labels to trace in Wings; diagnostic rerun only")
    parser.add_argument("--request-trace-stride", type=int,
                        help="trace Wings request labels divisible by this stride; diagnostic rerun only")
    parser.add_argument("--request-trace-max", type=int,
                        help="maximum selected Wings requests, 1..64 (default 64)")
    measure_cpu.add_arguments(parser)
    arguments = parser.parse_args()
    warmup_s = arguments.warmup_seconds
    sample_s = arguments.sample_seconds
    reps = arguments.repetitions
    require(1 <= warmup_s <= 60 and 1 <= sample_s <= 120 and 1 <= reps <= 10, "invalid window/repetitions")
    request_trace = None
    if (arguments.request_trace_targets is not None or arguments.request_trace_stride is not None
            or arguments.request_trace_max is not None):
        require(arguments.request_trace_targets is None or arguments.request_trace_stride is None,
                "request trace targets and stride are mutually exclusive")
        if arguments.request_trace_targets is not None:
            try:
                targets = [int(value.strip()) for value in arguments.request_trace_targets.split(",")]
            except ValueError:
                raise ValueError("invalid request trace target sequence") from None
            require(1 <= len(targets) <= 64 and all(0 < value < 2**64 for value in targets)
                    and len(set(targets)) == len(targets), "request trace targets require 1..64 unique positive sequences")
            request_trace = {"targets": targets}
        else:
            require(arguments.request_trace_stride is not None,
                    "request trace max requires targets or stride")
            require(arguments.request_trace_stride > 0,
                    "request trace stride requires a positive integer")
            request_trace = {"stride": arguments.request_trace_stride}
        if arguments.request_trace_max is not None:
            require(1 <= arguments.request_trace_max <= 64, "request trace max must be 1..64")
            request_trace["max_requests"] = arguments.request_trace_max
    cpu_control = measure_cpu.from_arguments(arguments)
    require(not arguments.thread_schedstat or platform.system() == "Linux", "thread schedstat requires native Linux")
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
    memory_build = None
    memory_preflight = {"status": "disabled"}
    try:
        if arguments.disable_memory_sampler:
            memory_setup = {"status": "disabled", "reason": "--disable-memory-sampler; memory acceptance is invalid"}
        else:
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
        "observers": {"memory": not arguments.disable_memory_sampler,
                      "fine_throttle": not arguments.disable_fine_throttle_sampler,
                      "thread_schedstat": arguments.thread_schedstat,
                      "request_trace": request_trace},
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
                    memory_sampling=not arguments.disable_memory_sampler,
                    fine_throttle_sampling=not arguments.disable_fine_throttle_sampler,
                    thread_schedstat=arguments.thread_schedstat,
                    request_trace=request_trace,
                    validator=lambda p, n, r, res: validate_trace(p, n, r, res, warmup_seconds=warmup_s, sample_seconds=sample_s),
                )
                results.append({"runtime": runtime, "repetition": repetition + 1, **result["summary"],
                                "rss_tree_plus_driver_peak_bytes": result["rss_tree_plus_driver_peak_bytes"],
                                "platform_memory": result["platform_memory"],
                                "native_ledger": result["result"].get("native_ledger"),
                                "scheduler_latencies": result["result"].get("scheduler_latencies"),
                                "thread_schedstat": result.get("thread_schedstat"),
                                "request_trace": result.get("request_trace"),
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
        if arguments.disable_memory_sampler:
            w_mem = b_mem = None
        else:
            w_mem = py_stats.median(footprint_metric_bytes(r) for r in wings_runs)
            b_mem = py_stats.median(footprint_metric_bytes(r) for r in beam_runs)
        throughput_ok = wings_tail_ok and w_rps >= b_rps
        service_p99_ok = wings_tail_ok and (
            w_svc_p99 <= max(100_000, int(b_svc_p99 * 4))
            if arguments.case == "hot-queue"
            else w_svc_p99 <= 20_000_000
        )
        memory_ok = (not arguments.disable_memory_sampler
                     and all(r["platform_memory"].get("all_samples_complete") for r in results)
                     and w_mem is not None and b_mem is not None and w_mem > 0 and b_mem > 0
                     and w_mem < b_mem)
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
            "memory_gate_applicable": not arguments.disable_memory_sampler,
        }
        points.append({"rate": rate, "saturated_or_tail_failed": saturated, "comparison": comparison, "runs": results})
        dual_gate_ok = (throughput_ok and service_p99_ok and memory_ok
                        and request_trace is None)
        report = {
            "case": arguments.case,
            "warmup_seconds": warmup_s,
            "sample_seconds": sample_s,
            "repetitions": reps,
            "observers": environment["observers"],
            "memory_acceptance_enabled": not arguments.disable_memory_sampler,
            "memory_gate_applicable": not arguments.disable_memory_sampler,
            "request_trace_diagnostic": request_trace is not None,
            "acceptance_note": ("request-trace runs are diagnostic and cannot prove the paired performance gate"
                                if request_trace is not None else None),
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
