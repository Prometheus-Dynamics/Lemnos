#!/usr/bin/env python3
"""Reads a lemnosd lane log (LEMNOSD_LANE_LOG) and its .devices file.

  scripts/lane-log.py FILE            a summary per device and work (its tick, or a method as
                                      contract.method, any caller): count, statuses, the wait for
                                      the lane and the run time (p50, p90, max), and for ticks how
                                      late each started after it was due
  scripts/lane-log.py FILE --list     every record in the order asked, one line each
  scripts/lane-log.py FILE --around N the records from 2 s before to 2 s after the first record
                                      that did not end OK, and N more lines (default 40)

The record layout is in service/lemnosd/src/lane_log.rs. Times print in microseconds.
"""
import pathlib
import struct
import sys

RECORD = struct.Struct("<QQQQQIiHBB4x")
STATUS = {0: "OK", -16: "BUSY", -110: "TIMED_OUT", -19: "NO_DEVICE", -5: "IO", -11: "AGAIN",
          -22: "INVALID_ARGUMENT", -95: "NOT_SUPPORTED", -4102: "FAILED_PRECONDITION"}


def load(path):
    names = {}
    devices = pathlib.Path(str(path) + ".devices")
    if devices.exists():
        for line in devices.read_text().splitlines():
            index, ident, driver = line.split(" ", 2)
            names[int(index)] = ident
    data = pathlib.Path(path).read_bytes()
    records, dropped = [], 0
    for at in range(0, len(data) - RECORD.size + 1, RECORD.size):
        asked, due, waited, ran, caller, device, status, method, contract, kind = \
            RECORD.unpack_from(data, at)
        if kind == 2:
            dropped += ran
            continue
        records.append(dict(asked=asked, due=due, waited=waited, ran=ran, caller=caller,
                            device=names.get(device, str(device)), status=status,
                            work="tick" if kind == 0 else f"call {contract}.{method}",
                            late=(asked + waited - due) if kind == 0 and due else None))
    records.sort(key=lambda r: r["asked"])
    return records, dropped


def us(ns):
    return f"{ns / 1000:.0f}"


def spread(values):
    values = sorted(values)
    if not values:
        return "-"
    pick = lambda q: values[min(len(values) - 1, int(q * len(values)))]
    return f"{us(pick(0.5))}/{us(pick(0.9))}/{us(values[-1])}"


def line(r, origin):
    late = f" late {us(r['late'])}" if r["late"] is not None else ""
    work = r["work"] + (f" from {r['caller']}" if r["work"] != "tick" else "")
    return (f"{(r['asked'] - origin) / 1e6:12.3f} ms  {r['device']:<20} {work:<28} "
            f"wait {us(r['waited']):>7} run {us(r['ran']):>7}{late}  "
            f"{STATUS.get(r['status'], r['status'])}")


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    records, dropped = load(sys.argv[1])
    if not records:
        sys.exit("no records")
    origin = records[0]["asked"]
    if "--list" in sys.argv:
        for r in records:
            print(line(r, origin))
    elif "--around" in sys.argv:
        at = sys.argv.index("--around")
        more = int(sys.argv[at + 1]) if len(sys.argv) > at + 1 else 40
        bad = next((r for r in records if r["status"] != 0), None)
        if bad is None:
            print("every record ended OK")
            return
        shown = [r for r in records if bad["asked"] - 2_000_000_000 <= r["asked"] <= bad["asked"] + 2_000_000_000]
        for r in shown[:len([s for s in shown if s["asked"] <= bad["asked"]]) + more]:
            print(("> " if r is bad else "  ") + line(r, origin))
    else:
        span = (records[-1]["asked"] - origin) / 1e9
        print(f"{len(records)} records over {span:.1f} s, {dropped} dropped; times in us p50/p90/max")
        groups = {}
        for r in records:
            groups.setdefault((r["device"], r["work"]), []).append(r)
        for (device, work), rs in sorted(groups.items()):
            statuses = {}
            for r in rs:
                name = STATUS.get(r["status"], str(r["status"]))
                statuses[name] = statuses.get(name, 0) + 1
            late = [r["late"] for r in rs if r["late"] is not None]
            print(f"{device:<20} {work:<28} n {len(rs):>6}  wait {spread([r['waited'] for r in rs]):<18} "
                  f"run {spread([r['ran'] for r in rs]):<18}"
                  + (f" late {spread(late):<18}" if late else "")
                  + "  " + " ".join(f"{k} {v}" for k, v in sorted(statuses.items())))


if __name__ == "__main__":
    main()
