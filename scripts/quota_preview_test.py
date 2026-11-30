"""Offline quota preview contracts; no daemon, quota poll, or journal needed."""

from datetime import datetime
from decimal import Decimal
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent
SCRIPT = SCRIPTS / "atm_quota_preview.py"
sys.path.insert(0, str(SCRIPTS))
TS = "2026-11-22T15:31:29.032936+00:00"
RESET = "2026-11-22T21:00:00+00:00"
# Recorded sanitized contract example, historical weekly measurement, simulated B.
RECORDED = (
    b'{"kind":"account_quota.v1","provider":"claude","ts":"2026-11-22T15:31:29.032936+00:00",'
    b'"used_percentage":95,"resets_at":"2026-11-22T21:00:00+00:00",'
    b'"account_key":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}\n'
)


def row(account, used, ts=TS, reset=RESET):
    """Synthetic weekly rows; write the numeric literal without a float round trip."""
    fields = dict(kind="account_quota.v1", provider="claude", ts=ts,
                  resets_at=reset, account_key=account.lower() * 32)
    return (json.dumps(fields)[:-1] + ',"used_percentage":' + str(used) + "}\n").encode()


def outcomes(report):
    return tuple((report["rules"][rule]["triggered"], report["rules"][rule]["decision"])
                 for rule in ("either_window", "weekly_only"))


class PolicyTests(unittest.TestCase):
    def test_synthetic_windows_and_independent_destination_gate(self):
        self.assertTrue(SCRIPT.is_file(), "offline preview implementation missing")
        from atm_quota_preview import Sample, Window, preview

        at = datetime.fromisoformat(TS)
        reset = datetime.fromisoformat(RESET)

        def window(value):
            if value is None or value == "not_applicable":
                return Window(value or "missing")
            return Window("fresh", Sample(at, reset, Decimal(value)))

        ready = ("20", "30")
        cases = [
            ("just below", ("94.99", "94.99"), ready, (False, "stay"), (False, "stay"), "ready"),
            ("short only at equality", ("95", "60"), ready,
             (True, "would_roll"), (False, "stay"), "ready"),
            ("weekly at equality", ("60", "95"), ready,
             (True, "would_roll"), (True, "would_roll"), "ready"),
            ("short missing, weekly below", (None, "80"), ready,
             (None, "hold"), (False, "stay"), "ready"),
            ("weekly missing, short above", ("97", None), ready,
             (True, "would_roll"), (None, "hold"), "ready"),
            ("short missing, weekly above", (None, "96"), ready,
             (True, "would_roll"), (True, "would_roll"), "ready"),
            ("short not applicable", ("not_applicable", "80"), ready,
             (False, "stay"), (False, "stay"), "ready"),
            ("no destination", (None, "96"), (None, None),
             (True, "hold"), (True, "hold"), "unknown"),
            ("incomplete destination", ("60", "96"), (None, "30"),
             (True, "hold"), (True, "hold"), "unknown"),
            ("destination short not applicable", ("60", "96"), ("not_applicable", "30"),
             (True, "would_roll"), (True, "would_roll"), "ready"),
            ("both accounts full", ("100", "100"), ("100", "100"),
             (True, "hold"), (True, "hold"), "at_threshold"),
        ]
        def evidence(values):
            return dict(zip(("five_hour", "weekly"), map(window, values)))

        for name, source, target, either, weekly, readiness in cases:
            with self.subTest(name=name):
                report = preview("A", at, evidence(source), evidence(target))
                self.assertEqual(outcomes(report), (either, weekly))
                self.assertEqual(report["destination"]["status"], readiness)


class FixtureTests(unittest.TestCase):
    def invoke(self, data, *args):
        result = subprocess.run([sys.executable, "-I", "-S", "-B", str(SCRIPT), *args],
                                input=data, capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))
        return [json.loads(line) for line in result.stdout.splitlines()], result.stderr

    def test_recorded_weekly_fixture_at_historical_clock(self):
        [report], diagnostics = self.invoke(RECORDED, "--as-of", TS)
        self.assertEqual(diagnostics, b"")
        self.assertEqual((report["input"], report["account"], report["as_of"]),
                         ("fixture_only", "B", TS))
        self.assertEqual(report["source"]["five_hour"], {"status": "missing"})
        self.assertEqual(report["source"]["weekly"], {
            "status": "fresh", "observed_at": TS, "resets_at": RESET,
            "age_seconds": 0, "used_percentage": "95",
        })
        self.assertEqual(outcomes(report), ((True, "hold"), (True, "hold")))
        for decision in report["rules"].values():
            self.assertEqual(decision["limiting_windows"], ["weekly"])
            self.assertEqual(decision["decision_reason"], "target_unknown")
        self.assertEqual(report["destination"]["account"], "A")
        self.assertEqual(report["destination"]["status"], "unknown")

    def test_v14_replay_uses_exclusive_activation_time(self):
        # Synthetic clocks: no actual-feed content is shipped with the tests.
        cutoff = "2026-11-22T15:31:29Z"
        before = row("B", 98, "2026-11-22T15:31:28Z")
        equality = row("B", 98, cutoff)
        after = row("A", 95, "2026-11-22T15:31:29.000001Z")
        [report], diagnostics = self.invoke(before + equality + after,
                                            "--validated-v14-after", cutoff)
        self.assertEqual(diagnostics, b"")
        self.assertEqual(report["input"], "validated_v14_replay")
        self.assertEqual(report["account"], "A")
        self.assertEqual(report["destination"]["windows"]["weekly"], {"status": "missing"})
        self.assertEqual(outcomes(report), ((True, "hold"), (True, "hold")))

    def test_fine_decimal_does_not_round_into_a_trigger(self):
        [report], _ = self.invoke(row("A", "94.999999999999999999999999"))
        self.assertEqual(report["source"]["weekly"]["used_percentage"], "94.999999999999999999999999")
        self.assertEqual(outcomes(report), ((None, "hold"), (False, "stay")))

    def test_freshness_is_inclusive_at_five_minutes_and_reset_is_exclusive(self):
        for clock, status, trigger in (
            ("2026-11-22T15:36:29.032936Z", "fresh", True),
            ("2026-11-22T15:36:29.032937Z", "stale", None),
            (RESET, "reset", None),
        ):
            with self.subTest(status=status):
                [report], _ = self.invoke(RECORDED, "--as-of", clock)
                weekly = report["source"]["weekly"]
                self.assertEqual(weekly["status"], status)
                if status == "reset":
                    self.assertNotIn("used_percentage", weekly)
                self.assertEqual(outcomes(report), ((trigger, "hold"), (trigger, "hold")))
        [new_period], _ = self.invoke(row("B", 0, RESET, "2026-11-29T21:00:00Z"))
        self.assertEqual(new_period["source"]["weekly"]["used_percentage"], "0")
        self.assertEqual(outcomes(new_period), ((None, "hold"), (False, "stay")))

    def test_latest_reset_hides_both_summaries_without_reviving_the_older_row(self):
        observed = "2026-01-01T00:01:00+00:00"
        reset = "2026-01-01T00:02:00+00:00"
        older_reset = "2026-01-01T01:00:00Z"
        data = (row("A", 99, "2026-01-01T00:00:00Z", older_reset)
                + row("A", 95, observed, reset)
                + row("B", 96, "2026-01-01T00:01:30Z", older_reset))
        for clock, valid in (("2026-01-01T00:01:59Z", True), (reset, False),
                             ("2026-01-01T00:02:01Z", False)):
            with self.subTest(clock=clock):
                [_, a, b], diagnostics = self.invoke(data, "--as-of", clock)
                self.assertEqual(diagnostics, b"")
                trigger = True if valid else None
                self.assertEqual(outcomes(a), ((trigger, "hold"), (trigger, "hold")))
                self.assertEqual(b["destination"]["status"], "at_threshold" if valid else "unknown")
                expected = dict(status="fresh" if valid else "reset", observed_at=observed,
                                resets_at=reset)
                if valid:
                    expected.update(used_percentage="95", age_seconds=59)
                for side, summary in (("source", a["source"]["weekly"]),
                                      ("destination", b["destination"]["windows"]["weekly"])):
                    with self.subTest(side=side):
                        self.assertEqual(summary, expected)

    def test_rejects_unknown_slots_ambiguous_fields_and_partial_lines_without_leaks(self):
        canary = b"CREDENTIAL-IDENTITY-private.invalid"
        unknown_slot = RECORDED.replace(b"b" * 32, canary)
        extra_field = RECORDED.replace(b"}\n", b',"private":"' + canary + b'"}\n')
        duplicate_field = RECORDED.replace(b"}\n", b',"account_key":"' + b"a" * 32 + b'"}\n')
        invalid_pct = b"".join(row("A", pct) for pct in (-1, 101, "true", "NaN", '"95"'))
        partial = row("A", 96).rstrip(b"\n")
        reports, diagnostics = self.invoke(
            unknown_slot + extra_field + duplicate_field + invalid_pct + RECORDED + partial
        )
        self.assertEqual([r["account"] for r in reports], ["B"])
        self.assertTrue(diagnostics)
        emitted = json.dumps(reports).encode() + diagnostics
        for secret in (canary, b"b" * 32, b"a" * 32, b"account_key"):
            self.assertNotIn(secret, emitted)

    def test_no_lookahead_by_arrival_or_observation_time(self):
        first = row("A", 96)
        older_b = row("B", 30, "2026-11-22T15:31:00Z")
        later_b = row("B", 98, "2026-11-22T15:32:00Z")
        later_a = row("A", 97, "2026-11-22T15:33:00Z")
        [prefix], _ = self.invoke(first)
        reports, _ = self.invoke(first + older_b + later_b + later_a)
        self.assertEqual(reports[0], prefix)
        self.assertEqual(prefix["destination"]["windows"]["weekly"]["status"], "missing")
        self.assertEqual(reports[-1]["destination"]["status"], "at_threshold")
        [_, earlier_a], _ = self.invoke(later_b + first)
        self.assertEqual(earlier_a, prefix)
        [], _ = self.invoke(later_b, "--as-of", TS)

    def test_duplicates_and_old_rows_do_not_refresh_target_evidence(self):
        duplicates = row("B", 30, "2026-11-22T15:31:29.032936Z")
        older_b = row("B", 99, "2026-11-22T15:31:00Z")
        later_a = row("A", 96, "2026-11-22T15:37:00Z")
        [b, a], _ = self.invoke(row("B", 30) + older_b + duplicates + later_a,
                                "--as-of", "2026-11-22T15:37:00Z")
        self.assertEqual(b["source"]["weekly"]["status"], "stale")
        target = a["destination"]["windows"]["weekly"]
        self.assertEqual((target["status"], target["observed_at"], target["used_percentage"]),
                         ("stale", TS, "30"))
        self.assertEqual(outcomes(a), ((True, "hold"), (True, "hold")))

    def test_conflict_at_same_time_stays_unknown_until_new_observation(self):
        original = row("B", 98)
        conflict = row("B", 20)
        a = row("A", 96, "2026-11-22T15:32:00Z")
        resolved = row("B", 20, "2026-11-22T15:33:00Z")
        [first, conflicted, later, fresh], _ = self.invoke(original + conflict + original + a + resolved)
        self.assertEqual(outcomes(first), ((True, "hold"), (True, "hold")))
        self.assertEqual(outcomes(conflicted), ((None, "hold"), (None, "hold")))
        self.assertEqual(later["destination"]["windows"]["weekly"], {"status": "conflict"})
        self.assertEqual(fresh["source"]["weekly"]["status"], "fresh")

    def test_filter_does_not_open_state_mutate_launch_or_connect(self):
        # Exercise the real entry point. Refuse attempts even if they would fail or
        # leave the same filesystem state. Only Python runtime/source reads are allowed.
        guard = '''
import os, runpy, sys
script = sys.argv[1]
sys.argv = sys.argv[1:]
def audit(event, args):
    denied = event.startswith(("socket.", "subprocess.", "ctypes.", "pty."))
    denied |= event in (
        "os.system", "os.exec", "os.posix_spawn", "os.fork", "os.forkpty",
        "os.mkdir", "os.rmdir", "os.remove", "os.rename", "os.chmod", "os.chown",
        "os.link", "os.symlink", "os.truncate", "os.utime", "os.putenv", "os.unsetenv",
    )
    if event == "open":
        path, _, flags = args
        denied |= bool(flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC))
        denied |= not (path == script or (isinstance(path, str) and
                                         path.startswith(sys.base_prefix + "/lib/")))
    if denied:
        print("denied reporter side effect: " + event, file=sys.stderr)
        raise SystemExit(91)
sys.addaudithook(audit)
'''
        # Five-hour evidence is supplied to the policy function only; the weekly
        # fixture boundary cannot reach would-roll without it.
        positive = '''
p = runpy.run_path(script)
at = p["timestamp"]("2026-11-22T15:31:29.032936+00:00")
reset = p["timestamp"]("2026-11-22T21:00:00+00:00")
def fresh(used):
    return p["Window"]("fresh", p["Sample"](at, reset, p["Decimal"](used)))
print(p["json"].dumps(p["preview"]("A", at,
    dict(five_hour=fresh(60), weekly=fresh(96)),
    dict(five_hour=fresh(20), weekly=fresh(30)))))
'''
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "fixture.jsonl"
            source.write_bytes(RECORDED + b"invalid fixture row\n")
            source.chmod(0o400)
            config = root / "stand-in-settings"
            config.write_bytes(b"synthetic stand-in state")
            (root / "stand-in-link").symlink_to(config.name)

            def snapshot():
                return {p.name: (p.lstat().st_mode, p.lstat().st_mtime_ns,
                                 os.readlink(p) if p.is_symlink() else p.read_bytes())
                        for p in root.iterdir()}

            def audited(body, *args, **input_arg):
                result = subprocess.run(
                    [sys.executable, "-I", "-S", "-B", "-c", guard + body, str(SCRIPT), *args],
                    capture_output=True, timeout=5, **input_arg,
                    env={"HOME": tmp, "TMPDIR": tmp, "ATM_SOCKET": str(root / "fake.sock")},
                )
                self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))
                self.assertNotIn(b"denied reporter side effect", result.stderr)
                return json.loads(result.stdout)

            before = snapshot()
            with source.open("rb") as stdin:
                fixture = audited('runpy.run_path(script, run_name="__main__")\n',
                                  "--as-of", TS, stdin=stdin)
            self.assertEqual(outcomes(fixture), ((True, "hold"), (True, "hold")))
            report = audited(positive, input=b"")
            self.assertEqual(outcomes(report), ((True, "would_roll"), (True, "would_roll")))
            self.assertEqual(snapshot(), before)


if __name__ == "__main__":
    unittest.main()
