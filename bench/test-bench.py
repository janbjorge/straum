#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = ["numpy", "pyarrow"]
#
# [tool.uv]
# exclude-newer = "2026-11-01T00:00:00Z"
# ///
"""Tests of what the bench scripts decide: when Straum and PostgreSQL
answer alike (bench/answers.py), and when a sample of the usage events has
the shape of the trace (bench/load_usage_events.py). They need no Docker."""

import datetime
import decimal
import hashlib
import pathlib
import sys
import unittest
import uuid

import answers
import load_usage_events as usage_events
import numpy


class Answers(unittest.TestCase):
    def test_alike_answers_pass(self):
        # Straum's avg at its places, PostgreSQL's longer, rows in
        # another order, a bucket as RFC 3339 text and as a timestamp.
        hour = datetime.datetime(2024, 1, 17, 5, tzinfo=datetime.UTC)
        straum = [
            ["2024-01-17T05:00:00Z", 2, decimal.Decimal("3.1250")],
            ["2024-01-17T06:00:00Z", 1, decimal.Decimal("1.0000")],
        ]
        postgres = [
            [hour + datetime.timedelta(hours=1), 1, decimal.Decimal(1)],
            [hour, 2, decimal.Decimal("3.12500000000000000")],
        ]
        self.assertTrue(answers.alike(straum, postgres))

    def test_a_planted_wrong_answer_fails(self):
        straum = [[1, 8, decimal.Decimal("12.50")], [2, 3, decimal.Decimal("4.00")]]
        for planted in [
            [[1, 9, decimal.Decimal("12.50")], [2, 3, decimal.Decimal("4.00")]],
            [[1, 8, decimal.Decimal("12.51")], [2, 3, decimal.Decimal("4.00")]],
            [[1, 8, decimal.Decimal("12.50")]],
            [[1, 8, decimal.Decimal("12.50")], [2, 3, decimal.Decimal("4.00")]] * 2,
        ]:
            with self.subTest(planted=planted):
                self.assertFalse(answers.alike(straum, planted))


def usage_trace() -> object:
    """A trace day of three functions with every call in the first or the
    last six hours, so a sample that moves the calls fails the check."""
    trace = usage_events.TraceDay.__new__(usage_events.TraceDay)
    trace.owners = numpy.array(["a" * 64, "a" * 64, "b" * 64])
    trace.functions = numpy.array(["1" * 64, "2" * 64, "3" * 64])
    trace.triggers = numpy.array(["http", "queue", "timer"])
    counts = numpy.zeros((3, usage_events.MINUTES_PER_DAY), dtype=numpy.int64)
    counts[0, :360] = 20
    counts[1, -360:] = 10
    counts[2, :] = 1
    trace.counts = counts
    # Percentiles 0, 1, 25, 50, 75, 99 and 100, then the mean. The second
    # function has one call of 10 seconds in each 100.
    trace.percentiles = numpy.array(
        [
            [1, 2, 3, 4, 5, 6, 7, 4],
            [10, 20, 30, 40, 50, 60, 10_000, 140],
            [numpy.nan] * 8,
        ]
    )
    return trace


def every_call(trace) -> tuple:
    """The function and minute of each call of `trace`: a sample that
    keeps all of them."""
    functions, minutes = numpy.nonzero(trace.counts)
    repeats = trace.counts[functions, minutes]
    return numpy.repeat(functions, repeats), numpy.repeat(minutes, repeats)


class UsageEvents(unittest.TestCase):
    def test_a_sample_with_the_shape_of_the_trace_passes(self):
        trace = usage_trace()
        functions, minutes = every_call(trace)
        usage_events.compare(trace, functions, minutes, 1)

    def test_a_sample_with_its_calls_moved_in_time_is_refused(self):
        trace = usage_trace()
        functions, minutes = every_call(trace)
        moved = (minutes + 360) % usage_events.MINUTES_PER_DAY
        with self.assertRaisesRegex(SystemExit, "hour"):
            usage_events.compare(trace, functions, moved, 1)

    def test_a_sample_with_another_mix_of_kinds_is_refused(self):
        trace = usage_trace()
        functions, minutes = every_call(trace)
        only_http = numpy.zeros_like(functions)
        with self.assertRaisesRegex(SystemExit, "kind|accounts"):
            usage_events.compare(trace, only_http, minutes, 1)

    def test_an_owner_hash_becomes_a_valid_uuid(self):
        owner = hashlib.sha256(b"owner").hexdigest()
        account = usage_events.account_id(owner)
        self.assertEqual(str(uuid.UUID(account)), account)
        self.assertEqual(account.replace("-", ""), owner[:32])

    def test_two_owners_with_one_account_id_are_refused(self):
        # The same first 32 digits, which are the account id.
        regions = {"a" * 64: "eu", "a" * 32 + "b" * 32: "us"}
        with self.assertRaisesRegex(SystemExit, "same account id"):
            usage_events.write_accounts(pathlib.Path("/dev/null"), regions)

    def test_a_duration_lies_between_the_percentiles_of_its_function(self):
        trace = usage_trace()
        rows = numpy.array([0, 1] * 500)
        got = usage_events.durations(trace, rows, numpy.random.default_rng(0))
        for row, amount in zip(rows, got, strict=True):
            low, high = trace.percentiles[row, 0], trace.percentiles[row, 6]
            self.assertTrue(low <= amount <= high, f"{amount} of function {row}")

    def test_the_mean_duration_of_a_function_is_its_mean_in_the_trace(self):
        trace = usage_trace()
        rows = numpy.ones(200_000, dtype=numpy.int64)
        got = usage_events.durations(trace, rows, numpy.random.default_rng(0))
        self.assertAlmostEqual(got.mean() / 140, 1, delta=0.05)

    def test_a_sample_with_another_mean_duration_is_refused(self):
        trace = usage_trace()
        # Twenty times every call, so that its few slow calls give a steady mean.
        functions = numpy.tile(every_call(trace)[0], 20)
        got = usage_events.durations(trace, functions, numpy.random.default_rng(0))
        usage_events.compare_means(trace, got, functions, 1)
        with self.assertRaisesRegex(SystemExit, "mean duration"):
            usage_events.compare_means(trace, got * 2, functions, 1)

    def test_a_function_without_durations_has_no_amount(self):
        trace = usage_trace()
        rows = numpy.array([2, 2])
        got = usage_events.durations(trace, rows, numpy.random.default_rng(0))
        self.assertEqual(usage_events.amounts(got).to_pylist(), [None, None])


if __name__ == "__main__":
    result = unittest.main(exit=False, verbosity=1).result
    sys.exit(0 if result.wasSuccessful() else 1)
