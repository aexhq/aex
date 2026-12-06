"""Financial-entry safety across the separate payment-event receipt commit.

The model represents one account and its compound (kind, reference) identities.
billing::entry atomically inserts a unique ledger row and changes the wallet;
its caller holds the account lock and commits before acknowledging the mutation.
payments::event can then fail to store its independently committed event receipt.
An abort before the money commit is an identity transition; a lost acknowledgement
after it leaves that financial transition intact.

Unbounded identities and integer amounts model safety, not PostgreSQL, provider
behavior, crash durability, integer overflow or liveness. SQL range errors must
roll back without acknowledgement. This does not model usage finalization,
reservation policy or the complete refund/dispute state machines.
"""

from dataclasses import dataclass, replace
import unittest

from z3 import (
    And, Array, BoolSort, Const, Consts, DeclareSort, If, Implies, Int,
    IntSort, Ints, K, Not, Or, Solver, Store, sat, set_param, unsat,
)

set_param("memory_max_size", 256)
Reference = DeclareSort("BillingReference")
Event = DeclareSort("PaymentEvent")


@dataclass(frozen=True)
class State:
    committed: object
    amounts: object
    balance: object
    receipts: object


def entry(s, key, delta):
    insert = Not(s.committed[key])
    accepted = Or(insert, s.amounts[key] == delta)
    return replace(
        s,
        committed=If(insert, Store(s.committed, key, True), s.committed),
        amounts=If(insert, Store(s.amounts, key, delta), s.amounts),
        balance=s.balance + If(insert, delta, 0),
    ), accepted


def receipt(s, event):
    return replace(s, receipts=Store(s.receipts, event, True))


def same(a, b):
    return And(*(getattr(a, field) == getattr(b, field) for field in State.__dataclass_fields__))


class BillingModelTests(unittest.TestCase):
    def setUp(self):
        self.s = State(Array("committed", Reference, BoolSort()),
                       Array("amounts", Reference, IntSort()), Int("balance"),
                       Array("receipts", Event, BoolSort()))
        self.key, self.other = Consts("reference other_reference", Reference)
        self.event = Const("payment_event", Event)
        self.x, self.y = Ints("delta other_delta")

    def solver(self, *assumptions):
        solver = Solver()
        solver.set(timeout=5000)
        solver.add(*assumptions)
        return solver

    def prove(self, proposition, *assumptions):
        solver = self.solver(*assumptions)
        self.assertEqual(solver.check(), sat, "inconsistent assumptions would make a proof vacuous")
        solver.add(Not(proposition))
        self.assertEqual(solver.check(), unsat, "counterexample or inconclusive solver result")

    def test_initial_and_inductive_committed_entry_immutability(self):
        initial = replace(self.s, committed=K(Reference, False), receipts=K(Event, False))
        self.prove(Not(initial.committed[self.other]))
        for operation, new in {
            "financial commit": entry(self.s, self.key, self.x)[0],
            "event receipt": receipt(self.s, self.event),
            "transaction rollback": self.s,
        }.items():
            with self.subTest(operation=operation):
                self.prove(Implies(
                    self.s.committed[self.other],
                    And(new.committed[self.other], new.amounts[self.other] == self.s.amounts[self.other]),
                ))

    def test_duplicate_evidence_changes_balance_once_with_or_without_receipt(self):
        initial = replace(self.s, committed=Store(self.s.committed, self.key, False))
        first, accepted_first = entry(initial, self.key, self.x)
        for saved in (first, receipt(first, self.event)):
            second, accepted_second = entry(saved, self.key, self.x)
            self.prove(And(
                accepted_first, accepted_second,
                first.balance == initial.balance + self.x,
                second.balance == first.balance,
                second.committed[self.key], second.amounts[self.key] == self.x,
            ))

    def test_conflicting_reference_cannot_acknowledge_different_amounts(self):
        first, accepted_first = entry(self.s, self.key, self.x)
        second, accepted_second = entry(receipt(first, self.event), self.key, self.y)
        self.prove(Implies(
            And(accepted_first, accepted_second),
            And(self.x == self.y, second.balance == first.balance),
        ))

    def test_independent_references_and_receipts_commute(self):
        first = entry(entry(self.s, self.key, self.x)[0], self.other, self.y)[0]
        second = entry(entry(self.s, self.other, self.y)[0], self.key, self.x)[0]
        self.prove(same(first, second), self.key != self.other)
        self.prove(same(
            receipt(entry(self.s, self.key, self.x)[0], self.event),
            entry(receipt(self.s, self.event), self.key, self.x)[0],
        ))

    def test_receipt_only_deduplication_has_a_double_credit_counterexample(self):
        first = replace(self.s, balance=self.s.balance + If(self.s.receipts[self.event], 0, self.x))
        second = replace(first, balance=first.balance + If(first.receipts[self.event], 0, self.x))
        solver = self.solver(Not(self.s.receipts[self.event]), self.x > 0,
                             second.balance != self.s.balance + self.x)
        self.assertEqual(solver.check(), sat, "a missing receipt must expose unsafe receipt-only deduplication")

    def test_split_wallet_and_ledger_commits_have_a_lost_credit_counterexample(self):
        ledger_only = replace(self.s, committed=Store(self.s.committed, self.key, True),
                              amounts=Store(self.s.amounts, self.key, self.x))
        replay, accepted = entry(ledger_only, self.key, self.x)
        solver = self.solver(Not(self.s.committed[self.key]), self.x > 0, accepted,
                             replay.balance != self.s.balance + self.x)
        self.assertEqual(solver.check(), sat, "splitting the financial commit must expose lost credit")


if __name__ == "__main__":
    unittest.main()
