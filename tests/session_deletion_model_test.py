"""Inductive safety obligations for retained session deletion tombstones.

Each transition is atomic for one existing session row. Finalization is allowed
only after its caller's cleanup gates; missing rows and failed transactions do
not transition. Rows are not removed/recreated and there are no other lifecycle
writers. Under these assumptions, the one-step obligations imply safety for
arbitrary serialized histories, not just a bounded number of sessions or calls.

The PostgreSQL regression exercises overlapping mark_deleting/finish_delete.
This model does not prove SQL execution, cleanup, crash durability or liveness.
"""

import unittest

from z3 import (
    Array, Consts, DeclareSort, EnumSort, If, Not, Solver, Store, sat,
    set_param, unsat,
)

set_param("memory_max_size", 256)
Session = DeclareSort("DeletionSession")
Status, (Owned, Deleting, Deleted) = EnumSort(
    "DeletionStatus", ["Owned", "Deleting", "Deleted"]
)


def begin(states, session):
    proceed = states[session] != Deleted
    return Store(states, session, If(proceed, Deleting, Deleted)), proceed


def finish(states, session):
    return Store(states, session, Deleted)


class SessionDeletionModelTests(unittest.TestCase):
    def setUp(self):
        self.states = Array("deletion_states", Session, Status)
        self.session, self.other = Consts("deletion_session other_session", Session)

    def solver(self, *assumptions):
        solver = Solver()
        solver.set(timeout=5000)
        solver.add(*assumptions)
        return solver

    def prove(self, proposition, *assumptions):
        solver = self.solver(*assumptions)
        self.assertEqual(solver.check(), sat, "proof assumptions must be satisfiable")
        solver.add(Not(proposition))
        self.assertEqual(solver.check(), unsat, "counterexample or inconclusive result")

    def transitions(self):
        return {
            "begin": begin(self.states, self.session)[0],
            "finish": finish(self.states, self.session),
        }

    def test_terminal_tombstones_are_inductively_preserved(self):
        for operation, new in self.transitions().items():
            with self.subTest(operation=operation):
                self.prove(new[self.other] == Deleted, self.states[self.other] == Deleted)

    def test_begin_after_finalization_cannot_restart_cleanup(self):
        _, proceed = begin(finish(self.states, self.session), self.session)
        self.prove(Not(proceed))

    def test_independent_session_states_are_preserved(self):
        for operation, new in self.transitions().items():
            with self.subTest(operation=operation):
                self.prove(new[self.other] == self.states[self.other], self.other != self.session)

    def test_split_read_write_has_a_detectable_counterexample(self):
        observed = self.states[self.session]
        finalized = finish(self.states, self.session)
        broken = Store(finalized, self.session, If(observed == Deleted, Deleted, Deleting))
        solver = self.solver(observed != Deleted, broken[self.session] != Deleted)
        self.assertEqual(solver.check(), sat, "negative control must reopen a terminal tombstone")


if __name__ == "__main__":
    unittest.main()
