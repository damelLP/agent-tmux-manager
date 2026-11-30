"""Fixture-only 95% quota preview; Python 3.10+ standard library.

Pass complete sanitized account_quota.v1 rows on stdin, not a journal path.
Evaluate each unique observation at its own clock, or pass --as-of to keep a
fixed clock and omit future or superseded observations. Timestamps need an
explicit offset and at most microsecond precision. Only evidence already read
and observed by that clock is visible; wall time is never used.

Default: fixture. For an externally validated offline v14 extract only, pass
--validated-v14-after with the confirmed activation time (exclusive). This
checks the observation cutoff, not the extract's provenance. No live reader.

Output is JSONL with two counterfactuals per source. A null trigger means
unknown. Percentages are decimal strings, not rounded floats. The hypothetical
target needs fresh evidence below 95% in each applicable window. Input rows
supply only weekly data; five-hour tests use normalized policy inputs, not
invented wire fields. No account actions are taken.
"""

from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from decimal import Decimal
import json
import re
import sys

SCHEMA = "account_quota.v1"
FIELDS = {"kind", "provider", "ts", "used_percentage", "resets_at", "account_key"}
SLOTS = {"a" * 32: "A", "b" * 32: "B"}
WINDOWS = ("five_hour", "weekly")
THRESHOLD = Decimal("95")
STALE_AFTER = timedelta(minutes=5)
STAMP = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,6})?(?:Z|[+-]\d\d:[0-5]\d)", re.ASCII)


@dataclass(frozen=True)
class Sample:
    observed: datetime
    resets: datetime
    used: Decimal


@dataclass(frozen=True)
class Window:
    status: str
    sample: Sample | None = None

    def summary(self, at):
        output = {"status": self.status}
        if self.sample is not None:
            output.update(observed_at=self.sample.observed.isoformat(),
                          resets_at=self.sample.resets.isoformat())
            if self.status != "reset":
                output.update(age_seconds=(at - self.sample.observed).total_seconds(),
                              used_percentage=str(self.sample.used))
        return output


def limits(evidence, windows):
    crossed, unknown = [], []
    for name in windows:
        window = evidence[name]
        if window.status == "not_applicable":
            continue
        if window.status != "fresh" or window.sample is None:
            unknown.append(name)
        elif window.sample.used >= THRESHOLD:
            crossed.append(name)
    return crossed, unknown


def preview(account, at, source, target):
    """Evaluate normalized window evidence without I/O or a clock read."""
    target_crossed, target_unknown = limits(target, WINDOWS)
    if target_crossed:
        readiness = "at_threshold"
    elif target_unknown or all(w.status == "not_applicable" for w in target.values()):
        readiness = "unknown"
    else:
        readiness = "ready"

    rules = {}
    for name, windows in (("either_window", WINDOWS), ("weekly_only", ("weekly",))):
        crossed, unknown = limits(source, windows)
        if crossed:
            triggered, cause = True, "threshold_reached"
            if readiness == "ready":
                decision, reason = "would_roll", "verified_target_headroom"
            else:
                decision, reason = "hold", f"target_{readiness}"
        elif unknown:
            triggered, cause = None, "window_unknown"
            decision, reason = "hold", "source_unknown"
        else:
            triggered, cause = False, "below_threshold"
            decision, reason = "stay", "no_trigger"
        rules[name] = dict(triggered=triggered, trigger_reason=cause, limiting_windows=crossed,
                           unknown_windows=unknown, decision=decision, decision_reason=reason)

    return dict(account=account, as_of=at.isoformat(), rules=rules,
                source={name: w.summary(at) for name, w in source.items()},
                destination=dict(account="B" if account == "A" else "A", status=readiness,
                                 windows={name: w.summary(at) for name, w in target.items()}))


def timestamp(value):
    if not isinstance(value, str) or not STAMP.fullmatch(value):
        raise ValueError("invalid timestamp")
    return datetime.fromisoformat(value.replace("Z", "+00:00")).astimezone(timezone.utc)


def unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("duplicate field")
    return fields


def parse_observation(line):
    try:
        row = json.loads(line.decode("utf-8"), parse_int=Decimal, parse_float=Decimal,
                         object_pairs_hook=unique_fields)
        if not isinstance(row, dict) or row.keys() != FIELDS:
            return None
        if row["kind"] != SCHEMA or row["provider"] != "claude":
            return None
        key, used = row["account_key"], row["used_percentage"]
        if not isinstance(key, str) or key not in SLOTS:
            return None
        if not isinstance(used, Decimal) or not used.is_finite() or not 0 <= used <= 100:
            return None
        observed, resets = timestamp(row["ts"]), timestamp(row["resets_at"])
        if observed < resets:
            return SLOTS[key], Sample(observed, resets, used)
    except (ValueError, ArithmeticError, RecursionError):
        pass  # No exception text or input bytes in the report, even for malformed rows.
    return None


def latest_at(history, at):
    return max((observed for observed in history if observed <= at), default=None)


def weekly_evidence(history, observed, at):
    if observed is None:
        return Window("missing")
    sample = history[observed]
    if sample is None:
        return Window("conflict")
    if at >= sample.resets:
        return Window("reset", sample)
    return Window("stale" if at - observed > STALE_AFTER else "fresh", sample)


def replay_reports(lines, as_of=None, activation=None):
    """Replay complete lines in arrival order. Same-time disagreement is sticky."""
    input_kind = "fixture_only" if activation is None else "validated_v14_replay"
    history = {"A": {}, "B": {}}
    for line in lines:
        if not line.endswith(b"\n"):
            yield "ignored incomplete quota row"
            continue
        decoded = parse_observation(line)
        if decoded is None:
            yield "ignored invalid quota row"
            continue
        account, sample = decoded
        observed = sample.observed
        at = observed if as_of is None else as_of
        if observed > at or (activation is not None and observed <= activation):
            continue
        source = history[account]
        if observed in source:
            if source[observed] is None or source[observed] == sample:
                continue
            source[observed] = None
        else:
            source[observed] = sample
        # Do not revive older source evidence at an explicit evaluation clock.
        if latest_at(source, at) != observed:
            continue
        target = history["B" if account == "A" else "A"]
        yield dict(input=input_kind, input_schema=SCHEMA, **preview(
            account, at,
            dict(five_hour=Window("missing"), weekly=weekly_evidence(source, observed, at)),
            dict(five_hour=Window("missing"), weekly=weekly_evidence(target, latest_at(target, at), at)),
        ))


def main(args):
    options = {}
    try:
        if len(args) % 2:
            raise ValueError("missing timestamp")
        for flag, value in zip(args[::2], args[1::2]):
            if flag not in ("--as-of", "--validated-v14-after") or flag in options:
                raise ValueError("invalid option")
            options[flag] = timestamp(value)
    except (ValueError, OverflowError):
        print("expected optional --as-of and --validated-v14-after timestamps", file=sys.stderr)
        return 2
    try:
        for report in replay_reports(sys.stdin.buffer, options.get("--as-of"),
                                     options.get("--validated-v14-after")):
            if isinstance(report, str):
                print(report, file=sys.stderr)
            else:
                print(json.dumps(report), flush=True)
    except OSError:
        print("quota replay I/O failed", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
