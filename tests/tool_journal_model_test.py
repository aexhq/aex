"""SMT safety obligations for Applications' atomic journal transitions.

Keys, grants, generations and JSON-equivalence classes are unbounded sorts.
Z3 checks initial states and arbitrary one-step preservation, not bounded traces.
The refinement assumptions are atomic CAS/revocation, fresh generation tokens,
canonical JSON equality, and no unmodeled writer of application records.

This is not a proof of SQL/SQLite, JavaScript, crash durability, liveness, or
exactly-once external effects. Successful CAS must commit before acknowledgement.
The model covers application.mjs with common.mjs and managed/journal.rs; direct
administrative Set/Delete and other providers are outside this model.
"""

from dataclasses import dataclass, replace
import unittest

from z3 import (
    And, Array, BoolSort, Const, Consts, DeclareSort, If, Implies, Ints,
    K, Lambda, Not, Or, Solver, Store, sat, set_param, unsat,
)

set_param("memory_max_size", 256)
Key, Grant, Generation, Value = (DeclareSort(name) for name in ("Key", "Grant", "Generation", "Value"))


@dataclass(frozen=True)
class State:
    present: object
    generation: object
    grant: object
    terminal: object
    value: object
    revoked: object


def choose(condition, new, old):
    return State(*(If(condition, getattr(new, field), getattr(old, field)) for field in State.__dataclass_fields__))


def claim(s, key, grant, generation):
    accepted = And(Not(s.present[key]), Not(s.revoked[grant]))
    new = replace(s, present=Store(s.present, key, True),
                  generation=Store(s.generation, key, generation), grant=Store(s.grant, key, grant),
                  terminal=Store(s.terminal, key, False))
    return choose(accepted, new, s), accepted


def finish(s, key, grant, generation, value):
    allowed = And(s.present[key], s.grant[key] == grant, s.generation[key] == generation, Not(s.revoked[grant]))
    accepted = And(allowed, Or(Not(s.terminal[key]), s.value[key] == value))
    write = And(allowed, Not(s.terminal[key]))
    new = replace(s, terminal=Store(s.terminal, key, True), value=Store(s.value, key, value))
    return choose(write, new, s), accepted


def revoke(s, grant):
    return replace(s, revoked=Store(s.revoked, grant, True))


def cleanup(s, grant):
    row = Const("cleanup_row", Key)
    keep = Or(Not(s.present[row]), s.grant[row] != grant)
    return replace(s, present=Lambda(row, And(s.present[row], keep)),
                   terminal=Lambda(row, And(s.terminal[row], keep)))


class JournalModelTests(unittest.TestCase):
    def setUp(self):
        self.s = State(Array("present", Key, BoolSort()), Array("generation", Key, Generation),
                       Array("grant", Key, Grant), Array("terminal", Key, BoolSort()),
                       Array("value", Key, Value), Array("revoked", Grant, BoolSort()))
        self.key, self.other = Consts("key other", Key)
        self.g, self.h = Consts("g h", Grant)
        self.a, self.b = Consts("a b", Generation)
        self.x, self.y = Consts("x y", Value)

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

    def transitions(self):
        return {
            "claim": claim(self.s, self.key, self.g, self.a)[0],
            "finish": finish(self.s, self.key, self.g, self.a, self.x)[0],
            "revoke": revoke(self.s, self.g),
            "cleanup": cleanup(self.s, self.g),
        }

    def test_initial_and_inductive_terminal_presence(self):
        initial = replace(self.s, present=K(Key, False), terminal=K(Key, False), revoked=K(Grant, False))
        self.prove(Implies(initial.terminal[self.other], initial.present[self.other]))
        for operation, new in self.transitions().items():
            with self.subTest(operation=operation):
                self.prove(Implies(new.terminal[self.other], new.present[self.other]),
                           Implies(self.s.terminal[self.other], self.s.present[self.other]))

    def test_only_one_claim_can_succeed_without_cleanup(self):
        first, accepted_first = claim(self.s, self.key, self.g, self.a)
        _, accepted_second = claim(first, self.key, self.h, self.b)
        self.prove(Not(And(accepted_first, accepted_second)))

    def test_retained_committed_results_are_preserved_by_every_transition(self):
        for operation, new in self.transitions().items():
            with self.subTest(operation=operation):
                self.prove(Implies(And(self.s.present[self.other], self.s.terminal[self.other],
                                       new.present[self.other], new.generation[self.other] == self.s.generation[self.other]),
                                   And(new.terminal[self.other], new.value[self.other] == self.s.value[self.other])))

    def test_competing_acknowledged_finishes_must_agree(self):
        first, accepted_first = finish(self.s, self.key, self.g, self.a, self.x)
        _, accepted_second = finish(first, self.key, self.g, self.a, self.y)
        self.prove(Implies(And(accepted_first, accepted_second), self.x == self.y))

    def test_revocation_is_monotone_and_blocks_both_write_paths(self):
        for operation, new in self.transitions().items():
            with self.subTest(operation=operation):
                self.prove(Implies(self.s.revoked[self.h], new.revoked[self.h]))
        revoked = revoke(self.s, self.g)
        _, accepted_claim = claim(revoked, self.key, self.g, self.a)
        _, accepted_finish = finish(revoked, self.key, self.g, self.a, self.x)
        self.prove(Not(Or(accepted_claim, accepted_finish)))

    def test_late_generation_cannot_finish_a_replacement(self):
        replaced, accepted = claim(cleanup(self.s, self.g), self.key, self.h, self.b)
        after, late_accepted = finish(replaced, self.key, self.g, self.a, self.x)
        self.prove(And(Not(late_accepted), after.value[self.key] == replaced.value[self.key]),
                   accepted, self.a != self.b)

    def test_claim_and_finish_do_not_mutate_an_independent_key(self):
        for new in (claim(self.s, self.key, self.g, self.a)[0],
                    finish(self.s, self.key, self.g, self.a, self.x)[0]):
            self.prove(And(*(getattr(new, field)[self.other] == getattr(self.s, field)[self.other]
                             for field in ("present", "generation", "grant", "terminal", "value"))),
                       self.other != self.key)

    def test_atomic_points_inside_calls_respect_real_time(self):
        start_a, point_a, end_a, start_b, point_b, end_b = Ints("start_a point_a end_a start_b point_b end_b")
        self.prove(point_a < point_b, start_a <= point_a, point_a <= end_a, end_a < start_b,
                   start_b <= point_b, point_b <= end_b)

    def test_overwriting_commits_is_a_detectable_counterexample(self):
        broken = replace(self.s, value=Store(self.s.value, self.key, self.x))
        solver = self.solver(self.s.present[self.key], self.s.terminal[self.key],
                             broken.value[self.key] != self.s.value[self.key])
        self.assertEqual(solver.check(), sat, "negative control must expose the old overwrite behavior")


if __name__ == "__main__":
    unittest.main()
