"""Abstract safety checks for canonical, append-only model usage corrections.

model_usage::project selects validated terminal contributions. adjustments rates
their cumulative account/pricebook quantity and computes capped debits or credits.
commit_adjustments and record commit projection, money, immutable receipts and
the expected-cursor transition together; transaction commit is the assumed
linearization point. Replay can advance an opaque cursor without restoring an
older snapshot. A downward correction removes uncollected excess before crediting
net paid usage. Monthly headroom uses signed net usage, not gross debits.

The state model covers one bucket and one cursor stream with unbounded integers;
separate arithmetic checks cover two buckets sharing headroom. It assumes valid
source order, stable event identities/digests, captured prices and atomic commits.
It does not prove Rust/SQL refinement, normalization, complete retained history,
cryptographic freshness, finite arithmetic, clock rollover, crash durability or
liveness. Database regressions separately exercise replay, rollback, migration,
bounded arithmetic and UTC budget boundaries.
"""

from dataclasses import dataclass, fields, replace
import unittest

from z3 import (
    And, Array, Bool, BoolSort, Const, Consts, DeclareSort, If, Implies, Int,
    IntSort, Ints, K, Not, Or, Solver, Store, sat, set_param, unsat,
)


set_param("memory_max_size", 256)
Event = DeclareSort("UsageCorrectionEvent")
Digest = DeclareSort("UsageCorrectionDigest")
Cursor = DeclareSort("UsageCorrectionCursor")


def minimum(a, b):
    return If(a <= b, a, b)


def maximum(a, b):
    return If(a >= b, a, b)


def effective(has_physical, logical, physical):
    return If(has_physical, physical, logical)


def monthly_headroom(balance, held, limit, net_spend, suspended):
    return If(suspended, 0, maximum(minimum(balance - held, limit - net_spend - held), 0))


@dataclass(frozen=True)
class State:
    rated: object
    charged: object
    balance: object
    cursor: object
    seen: object
    digests: object
    deltas: object


def settlement(s, new_rated, headroom):
    debit = If(new_rated >= s.rated, minimum(new_rated - s.rated, headroom), 0)
    credit = If(new_rated < s.rated, maximum(s.charged - new_rated, 0), 0)
    return s.charged + debit - credit, s.balance - debit + credit, credit - debit


def apply(s, event, digest, expected, following, new_rated, headroom):
    advance = And(expected == s.cursor, following != s.cursor,
                  Or(Not(s.seen[event]), s.digests[event] == digest))
    fresh = And(advance, Not(s.seen[event]))
    charged, balance, delta = settlement(s, new_rated, headroom)
    return State(
        If(fresh, new_rated, s.rated),
        If(fresh, charged, s.charged),
        If(fresh, balance, s.balance),
        If(advance, following, s.cursor),
        If(fresh, Store(s.seen, event, True), s.seen),
        If(fresh, Store(s.digests, event, digest), s.digests),
        If(fresh, Store(s.deltas, event, delta), s.deltas),
    )


def same(a, b, names=None):
    names = names or [field.name for field in fields(State)]
    return And(*(getattr(a, name) == getattr(b, name) for name in names))


class CorrectionModelTests(unittest.TestCase):
    def setUp(self):
        self.s = State(Int("rated"), Int("charged"), Int("balance"),
                       Const("cursor", Cursor), Array("seen", Event, BoolSort()),
                       Array("digests", Event, Digest), Array("deltas", Event, IntSort()))
        self.event, self.other = Consts("event other_event", Event)
        self.digest, self.other_digest = Consts("digest other_digest", Digest)
        self.next, self.later = Consts("next_cursor later_cursor", Cursor)
        self.new_rated, self.headroom = Ints("new_rated headroom")
        self.valid = And(self.s.rated >= 0, self.s.charged >= 0,
                         self.s.charged <= self.s.rated,
                         self.new_rated >= 0, self.headroom >= 0)

    def solver(self, *assumptions):
        solver = Solver()
        solver.set(timeout=5000)
        solver.add(*assumptions)
        return solver

    def prove(self, proposition, *assumptions):
        solver = self.solver(*assumptions)
        self.assertEqual(solver.check(), sat, "inconsistent assumptions")
        solver.add(Not(proposition))
        self.assertEqual(solver.check(), unsat, "counterexample or inconclusive result")

    def transition(self, s=None, event=None, digest=None, expected=None, following=None):
        s = self.s if s is None else s
        return apply(s, self.event if event is None else event,
                     self.digest if digest is None else digest,
                     s.cursor if expected is None else expected,
                     self.next if following is None else following,
                     self.new_rated, self.headroom)

    def test_physical_selection_excludes_logical_changes(self):
        logical, replacement, physical = Ints("logical replacement physical")
        self.prove(
            And(effective(True, logical, physical) == physical,
                effective(True, replacement, physical) == physical,
                effective(False, logical, physical) == logical),
            logical >= 0, replacement >= 0, physical >= 0,
        )

    def test_incremental_replacement_equals_rebuilding_effective_totals(self):
        other, old, new, logical = Ints("other old new logical")
        has_physical = Bool("has_physical")
        before = other + effective(has_physical, logical, old)
        delta = effective(has_physical, logical, new) - effective(has_physical, logical, old)
        self.prove(before + delta == other + effective(has_physical, logical, new),
                   other >= 0, old >= 0, new >= 0, logical >= 0)
        self.prove(logical + (new - logical) == new, logical >= 0, new >= 0)

    def test_missing_quantities_are_not_charged_as_estimates(self):
        known, terminal = Bool("known"), Bool("terminal")
        count, estimate = Ints("count estimate")
        contribution = If(And(known, terminal), count, 0)
        self.prove(Implies(Not(known), contribution == 0),
                   count >= 0, estimate > 0)
        self.prove(Implies(Not(terminal), contribution == 0),
                   count >= 0, estimate > 0)
        solver = self.solver(Not(known), terminal, estimate > 0,
                             contribution == 0, estimate != contribution)
        self.assertEqual(solver.check(), sat, "a positive estimate is not a known contribution")

    def test_cumulative_rounding_deltas_telescope(self):
        a, b, c, price, units = Ints("a b c price units")
        rated_a, rated_b, rated_c = a * price / units, b * price / units, c * price / units
        self.prove(
            (rated_b - rated_a) + (rated_c - rated_b) == rated_c - rated_a,
            a >= 0, b >= 0, c >= 0, price >= 0, units > 0,
        )

    def test_zero_initial_state_and_inductive_net_charge_bounds(self):
        initial = replace(self.s, rated=0, charged=0, seen=K(Event, False))
        self.prove(And(initial.charged >= 0, initial.charged <= initial.rated))
        new = self.transition()
        self.prove(And(new.rated >= 0, new.charged >= 0, new.charged <= new.rated), self.valid)

    def test_wallet_and_net_usage_charge_are_conserved(self):
        new = self.transition()
        self.prove(new.balance + new.charged == self.s.balance + self.s.charged, self.valid)

    def test_positive_corrections_obey_headroom_and_no_change_is_not_rebilled(self):
        charged, balance, delta = settlement(self.s, self.new_rated, self.headroom)
        self.prove(
            And(charged - self.s.charged >= 0,
                charged - self.s.charged <= self.headroom,
                charged - self.s.charged <= self.new_rated - self.s.rated,
                delta == balance - self.s.balance),
            self.valid, self.new_rated >= self.s.rated,
        )
        self.prove(And(charged == self.s.charged, balance == self.s.balance, delta == 0),
                   self.valid, self.new_rated == self.s.rated)

    def test_downward_corrections_never_credit_more_than_the_bucket_paid(self):
        charged, balance, delta = settlement(self.s, self.new_rated, self.headroom)
        self.prove(And(delta >= 0, delta <= self.s.charged,
                       charged == minimum(self.s.charged, self.new_rated),
                       balance == self.s.balance + delta),
                   self.valid, self.new_rated < self.s.rated)

    def test_replay_can_advance_a_cursor_without_reapplying_financial_evidence(self):
        first = self.transition()
        repeated = self.transition(first, expected=self.s.cursor)
        replayed = self.transition(first, expected=first.cursor, following=self.later)
        fresh = And(self.valid, Not(self.s.seen[self.event]), self.next != self.s.cursor)
        self.prove(same(first, repeated), fresh)
        self.prove(same(first, replayed, [field.name for field in fields(State) if field.name != "cursor"]),
                   fresh, self.later != first.cursor)
        self.prove(replayed.cursor == self.later, fresh, self.later != first.cursor)

    def test_receipt_identity_conflicts_cannot_change_any_state(self):
        new = self.transition()
        self.prove(same(new, self.s),
                   self.valid, self.s.seen[self.event], self.s.digests[self.event] != self.digest)

    def test_competing_same_cursor_transition_has_one_winner(self):
        first = self.transition()
        second = self.transition(first, event=self.other, digest=self.other_digest,
                                 expected=self.s.cursor, following=self.later)
        self.prove(same(first, second),
                   self.valid, Not(self.s.seen[self.event]), self.next != self.s.cursor,
                   self.event != self.other)

    def test_prior_receipts_and_their_financial_deltas_are_immutable(self):
        new = self.transition()
        self.prove(Implies(self.s.seen[self.other],
                           And(new.seen[self.other],
                               new.digests[self.other] == self.s.digests[self.other],
                               new.deltas[self.other] == self.s.deltas[self.other])),
                   self.valid)

    def test_monthly_headroom_respects_the_net_budget_and_wallet_reservations(self):
        balance, held, limit, raw_spend = Ints("wallet held limit raw_spend")
        suspended = Bool("suspended")
        headroom = monthly_headroom(balance, held, limit, raw_spend, suspended)
        self.prove(And(headroom >= 0,
                       headroom <= maximum(limit - raw_spend - held, 0),
                       headroom <= maximum(balance - held, 0),
                       Implies(suspended, headroom == 0),
                       Implies(balance < held, headroom == 0)),
                   held >= 0, limit >= 0)

    def test_settlement_preserves_available_funds_and_net_monthly_budget(self):
        held, limit, raw_spend = Ints("held limit raw_spend")
        suspended = Bool("suspended")
        headroom = monthly_headroom(self.s.balance, held, limit, raw_spend, suspended)
        _, balance, delta = settlement(self.s, self.new_rated, headroom)
        self.prove(balance >= minimum(self.s.balance, held), self.valid, held >= 0, limit >= 0)
        self.prove(raw_spend - delta <= maximum(raw_spend, limit - held),
                   self.valid, held >= 0, limit >= 0)
        self.prove(raw_spend - delta + held <= limit,
                   self.valid, held >= 0, limit >= 0, raw_spend + held <= limit)

    def test_monotone_corrections_are_partition_invariant_without_other_account_changes(self):
        first_increment, second_increment, held, limit, raw_spend = Ints(
            "first_increment second_increment held limit raw_spend")
        suspended = Bool("suspended")
        headroom = monthly_headroom(self.s.balance, held, limit, raw_spend, suspended)
        first_rated = self.s.rated + first_increment
        final_rated = first_rated + second_increment
        charged, balance, delta = settlement(self.s, first_rated, headroom)
        first = replace(self.s, rated=first_rated, charged=charged, balance=balance)
        remaining = monthly_headroom(balance, held, limit, raw_spend - delta, suspended)
        split_charged, split_balance, split_delta = settlement(first, final_rated, remaining)
        combined_charged, combined_balance, combined_delta = settlement(self.s, final_rated, headroom)
        self.prove(
            And(split_charged == combined_charged, split_balance == combined_balance,
                delta + split_delta == combined_delta),
            self.valid, first_increment >= 0, second_increment >= 0, held >= 0, limit >= 0,
        )

    def test_two_buckets_share_one_debit_budget(self):
        first, second, headroom = Ints("first_increase second_increase shared_headroom")
        debit_first = minimum(first, headroom)
        debit_second = minimum(second, headroom - debit_first)
        self.prove(
            And(debit_first >= 0, debit_second >= 0,
                debit_first + debit_second == minimum(first + second, headroom)),
            first >= 0, second >= 0, headroom >= 0,
        )

    def test_cross_bucket_credit_precedes_debit_allocation(self):
        other_rated, other_charged, increase, held, limit, spent = Ints(
            "other_rated other_charged increase held limit spent")
        credit = maximum(self.s.charged - self.new_rated, 0)
        headroom = monthly_headroom(self.s.balance + credit, held, limit, spent - credit, False)
        debit = minimum(increase, headroom)
        balance = self.s.balance + credit - debit
        self.prove(
            And(other_charged + debit <= other_rated + increase,
                self.s.charged - credit <= self.new_rated,
                balance + self.s.charged - credit + other_charged + debit
                == self.s.balance + self.s.charged + other_charged,
                spent - credit + debit <= maximum(spent - credit, limit - held)),
            self.valid, self.new_rated <= self.s.rated,
            other_rated >= 0, other_charged >= 0, other_charged <= other_rated,
            increase >= 0, held >= 0, limit >= 0,
        )

    def test_additive_logical_and_physical_evidence_has_a_counterexample(self):
        logical, physical = Ints("logical physical")
        solver = self.solver(logical > 0, physical >= 0,
                             logical + physical != effective(True, logical, physical))
        self.assertEqual(solver.check(), sat)

    def test_per_request_refund_cap_breaks_account_level_cumulative_rounding(self):
        a, b = Ints("request_a request_b")
        old_a_charge = a / 3
        old_bucket_charge = (a + b) / 3
        corrected_bucket_rating = b / 3
        bad_credit = minimum(old_a_charge, old_bucket_charge - corrected_bucket_rating)
        solver = self.solver(a > 0, a < 3, b > 0, b < 3, a + b >= 3,
                             old_bucket_charge - bad_credit > corrected_bucket_rating)
        self.assertEqual(solver.check(), sat)

    def test_receipt_before_projection_commit_loses_a_correction(self):
        receipt_only = replace(self.s, seen=Store(self.s.seen, self.event, True),
                               digests=Store(self.s.digests, self.event, self.digest))
        replay = self.transition(receipt_only)
        good = self.transition()
        solver = self.solver(self.valid, Not(self.s.seen[self.event]),
                             self.next != self.s.cursor, self.new_rated > self.s.rated,
                             self.headroom >= self.new_rated - self.s.rated,
                             replay.balance != good.balance)
        self.assertEqual(solver.check(), sat)

    def test_clamping_signed_monthly_spend_makes_collection_depend_on_partitioning(self):
        balance, limit, raw_spend, first_increment, second_increment = Ints(
            "wallet limit raw_spend first_increment second_increment")
        initial = replace(self.s, rated=0, charged=0, balance=balance)
        headroom = monthly_headroom(balance, 0, limit, maximum(raw_spend, 0), False)
        charged, remaining_balance, delta = settlement(initial, first_increment, headroom)
        first = replace(initial, rated=first_increment, charged=charged, balance=remaining_balance)
        remaining = monthly_headroom(remaining_balance, 0, limit, maximum(raw_spend - delta, 0), False)
        final_rated = first_increment + second_increment
        split_charged, _, _ = settlement(first, final_rated, remaining)
        combined_charged, _, _ = settlement(initial, final_rated, headroom)
        solver = self.solver(limit > 0, raw_spend < 0, first_increment > 0, second_increment > 0,
                             balance >= final_rated, split_charged != combined_charged)
        self.assertEqual(solver.check(), sat)


if __name__ == "__main__":
    unittest.main()
