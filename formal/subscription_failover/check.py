#!/usr/bin/env python3
"""Model-check SubscriptionFailover.tla: the intended design, then every ablation.

    TLA2TOOLS=/path/tla2tools.jar JAVA=/path/java python3 formal/subscription_failover/check.py

The intended design must satisfy every property. Removing one fix must break exactly the
properties listed in EXPECTED, so a property that can no longer fail is reported too.
`--trace FIX` prints the counterexamples for one ablation (`--trace none` = the audited code).
"""
import concurrent.futures as cf
import os
import pathlib
import re
import subprocess
import sys
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
SPEC = "SubscriptionFailover"
JAVA = os.environ.get("JAVA", "java")
JAR = os.environ.get("TLA2TOOLS", "tla2tools.jar")
JOBS = max(1, min(6, (os.cpu_count() or 2) // 3))

FIXES = ["ws_inc", "final_err", "sse_hold", "cold_pick",
         "scope", "reset_hdr", "usage_poll", "pool_meter"]
SAFETY = ["TypeOK", "NoQuotaErrorWhileUsable", "RecoveryIsPoolMin", "NoRefusalWithinHold",
          "ClientNotParked", "CooldownCoversQuota", "PickAvoidsExhausted", "MeterIsPoolLevel"]
LIVENESS = ["EventuallyAnswered", "EventuallyServed"]

# fix left out -> safety properties that must then have a counterexample
EXPECTED = {
    "ws_inc": {"NoQuotaErrorWhileUsable", "RecoveryIsPoolMin", "NoRefusalWithinHold",
               "ClientNotParked"},
    "final_err": {"NoQuotaErrorWhileUsable", "RecoveryIsPoolMin", "ClientNotParked"},
    "sse_hold": {"NoQuotaErrorWhileUsable", "RecoveryIsPoolMin", "NoRefusalWithinHold",
                 "ClientNotParked"},
    "cold_pick": {"PickAvoidsExhausted"},
    "scope": {"CooldownCoversQuota"},
    "reset_hdr": {"CooldownCoversQuota"},
    "usage_poll": {"PickAvoidsExhausted"},
    "pool_meter": {"MeterIsPoolLevel"},
}


def tlc(fixes, invariants, properties=(), acc="a, b", workers=1):
    cfg = [f"SPECIFICATION Spec\nCONSTANTS\n    Acc = {{{acc}}}\n    Hold = 1\n    Long = 4",
           "    Fixes = {%s}" % ", ".join(f'"{f}"' for f in fixes)]
    cfg += [f"INVARIANT {i}" for i in invariants] + [f"PROPERTY {p}" for p in properties]
    with tempfile.TemporaryDirectory(prefix="tlc-") as d:
        path = pathlib.Path(d, "run.cfg")
        path.write_text("\n".join(cfg) + "\n")
        out = subprocess.run(
            [JAVA, "-XX:+UseSerialGC" if workers == 1 else "-XX:+UseParallelGC", "-Xmx1500m",
             f"-Djava.io.tmpdir={d}", "-cp", JAR, "tlc2.TLC", "-workers", str(workers),
             "-metadir", f"{d}/states", "-config", str(path), f"{SPEC}.tla"],
            cwd=HERE, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=600,
        ).stdout
    violated = re.search(r"Invariant (\w+) is violated|Temporal properties were violated", out)
    if violated:
        return False, out
    if "Model checking completed. No error has been found." in out:
        return True, out
    raise SystemExit(f"TLC did not run to a verdict:\n{out[-3000:]}")


def summary(out):
    states = re.findall(r"(\d+) distinct states found", out)
    return f"{states[-1]} distinct states" if states else "?"


def main():
    if "--trace" in sys.argv:
        left_out = sys.argv[sys.argv.index("--trace") + 1]
        fixes = [] if left_out == "none" else [f for f in FIXES if f != left_out]
        for inv in sorted(EXPECTED.get(left_out, set(SAFETY) - {"TypeOK"})):
            print(f"===== without {left_out}: {inv}")
            out = tlc(fixes, [inv])[1]
            print(out[out.index("Error: Invariant"):] if "Error: Invariant" in out else "holds")
        return 0

    jobs = {("intended design", "all safety + liveness"): (FIXES, SAFETY, LIVENESS)}
    for inv in SAFETY:
        jobs["audited code", inv] = ([], [inv])
    for prop in LIVENESS:
        jobs["audited code", prop] = ([], [], [prop])
    for gap in FIXES:
        for inv in SAFETY:
            jobs[f"without {gap}", inv] = ([f for f in FIXES if f != gap], [inv])
    failed = 0
    with cf.ThreadPoolExecutor(JOBS) as pool:
        runs = {key: pool.submit(tlc, *args) for key, args in jobs.items()}
        for (design, prop), run in runs.items():
            holds, out = run.result()
            if design == "audited code":
                want = prop == "TypeOK" or prop in LIVENESS
            else:
                want = prop not in EXPECTED.get(design.removeprefix("without "), set())
            ok = holds == want
            failed += not ok
            print(f"{'ok  ' if ok else 'FAIL'} {design:20} {prop:26} "
                  f"{'holds' if holds else 'counterexample'}  ({summary(out)})")
    print(f"{len(jobs)} runs, {failed} unexpected")
    return bool(failed)


if __name__ == "__main__":
    sys.exit(main())
