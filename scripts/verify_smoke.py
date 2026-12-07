import argparse
import json
from pathlib import Path
import subprocess
import tempfile

import aot_support as aot


def main():
    parser = argparse.ArgumentParser(description="Run bounded counter, session, TCP and HTTP AOT smoke checks")
    parser.add_argument("--target-dir", type=Path, default=aot.ROOT / "target")
    parser.add_argument("--profile", default="debug")
    arguments = parser.parse_args()
    compiler = arguments.target_dir.resolve() / arguments.profile / "wings-compile"
    vm = compiler.with_name("wings-vm")
    runner = compiler.parent / "examples" / "mvp_runtime"
    for executable in (compiler, vm, runner):
        if not executable.is_file():
            raise ValueError(f"build the smoke binaries first: {executable}")
    with tempfile.TemporaryDirectory(prefix="wings-incremental-smoke-") as temporary:
        parent = Path(temporary)
        counter = parent / "counter"
        aot.command([compiler, "build", aot.ROOT / "examples/counter.wings", "-o", counter])
        result = aot.command([vm, "run", "--trusted", counter], (aot.ROOT / "examples/counter.messages.jsonl").read_text())
        expected = [{"reply": 0}, {"reply": 3}, {"reply": 7}, {"accepted": True},
                    {"accepted": True}, {"reply": 12}, {"reply": None}]
        if [json.loads(line) for line in result.stdout.splitlines()] != expected:
            raise ValueError(f"counter smoke replies differ: {result.stdout}")
        schema_source = parent / "message-schema.wings"
        schema_source.write_text(
            "struct Pair { left: int; right: int }\n"
            "struct Reversed { right: int; left: int }\n"
            "actor PairReader {\n"
            "  on read(pair: Pair) -> int { pair.left * 10 + pair.right }\n"
            "}\n"
        )
        schema_artifact = parent / "message-schema"
        aot.command([compiler, "build", schema_source, "-o", schema_artifact])
        schema_reply = aot.command(
            [vm, "serve", "--trusted", schema_artifact],
            '{"message":"read","args":[{"right":7,"left":2}]}\n',
        )
        if json.loads(schema_reply.stdout) != {"reply": 27}:
            raise ValueError(f"struct argument did not follow its declared schema: {schema_reply.stdout}")
        shrink_src = parent / "shrink.wings"
        shrink_src.write_text(
            "struct Pair { head: str; count: int }\n"
            "actor ShrinkWrap {\n"
            '  state memo = "seed"\n'
            "  state hits = 0\n"
            "  fn walk(acc: str, n: int) -> str {\n"
            '    if n <= 0 { acc } else { walk(f"{acc}.{n}", n - 1) }\n'
            "  }\n"
            "  on probe(fast: bool, rounds: int) -> Pair {\n"
            "    if fast {\n"
            "      hits += 1\n"
            "      Pair { head: memo, count: hits }\n"
            "    } else {\n"
            "      let cur = walk(memo, rounds)\n"
            "      let i = 0\n"
            '      while i < rounds { cur = f"{cur}!{i}"; i += 1 }\n'
            "      memo = cur\n"
            "      hits += rounds\n"
            "      Pair { head: cur, count: hits }\n"
            "    }\n"
            "  }\n"
            "}\n"
        )
        shrink_out = parent / "shrink"
        aot.command([compiler, "build", shrink_src, "-o", shrink_out])
        shrink_msgs = (
            '{"message":"probe","args":[true,0]}\n'
            '{"message":"probe","args":[false,6]}\n'
        )
        # Correctly pinned state strings copy once when mutated through the
        # record, so the tightest fitting capacity is 5 slots (state record,
        # pinned memo copy, in-place chain slot, Pair, and one envelope slot).
        shrink_res = aot.command([vm, "run", "--trusted", shrink_out, "--heap-records", "5"], shrink_msgs)
        expected_shrink = [
            {"reply": {"head": {"string": "seed"}, "count": 1}},
            {"reply": {"head": {"string": "seed.6.5.4.3.2.1!0!1!2!3!4!5"}, "count": 7}},
        ]
        if [json.loads(line) for line in shrink_res.stdout.splitlines()] != expected_shrink:
            raise ValueError(f"shrink-wrap smoke replies differ: {shrink_res.stdout}")
        bundle = parent / "session"
        aot.command([compiler, "build-app", aot.ROOT / "examples/session-service.wings", "-o", bundle])
        # macOS intermittently parks a freshly linked binary inside its
        # first-exec verification (the process never reaches `main`; observed
        # 20-75s stalls on relinked example binaries), which a 30s timeout
        # cannot distinguish from a real deadlock. A generous bounded warm-up
        # exec absorbs the stall before the measured invocation; a real
        # scheduler deadlock still fails on the measured call.
        try:
            subprocess.run(
                [str(runner)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=150,
                check=False,
            )
        except (OSError, subprocess.SubprocessError):
            pass
        print(aot.command([runner, "--trusted", bundle, vm]).stdout.strip())
    print("AOT smoke passed; full AOT and performance acceptance were not run")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, AssertionError, subprocess.SubprocessError) as error:
        raise SystemExit(str(error)) from error
