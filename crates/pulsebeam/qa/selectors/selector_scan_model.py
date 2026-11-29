"""Exhaust the page-at-a-time membership protocol over three ordered names.

The exact selector covers the middle name, the wildcard covers all three.
One tick can inspect one name for one owner. Source changes can interleave
with any page, including insertion behind the cursor and removal of the
last match. Reconnect preserves owners but not the old connection's cuts.
The Rust witnesses exercise the shipped index, scan, wire and owner paths.
"""

from collections import deque
from dataclasses import dataclass, replace


NAME_COUNT = 3
MATCHES = (0b010, 0b111)


@dataclass(frozen=True)
class Scan:
    after: int = -1
    staged: int = 0
    dirty: bool = False


@dataclass(frozen=True)
class Owner:
    committed: int | None = None
    scan: Scan | None = Scan()


@dataclass(frozen=True)
class State:
    names: int = 0
    owners: tuple[Owner | None, Owner | None] = (None, None)
    turn: int = 0

    def with_owner(self, index, owner):
        owners = self.owners[:index] + (owner,) + self.owners[index + 1 :]
        return replace(self, owners=owners)

    def source_changed(self, index):
        def schedule(owner):
            if owner is None:
                return None
            scan = owner.scan or Scan()
            return replace(owner, scan=replace(scan, dirty=scan.after >= 0))

        return replace(
            self, names=self.names ^ (1 << index), owners=tuple(map(schedule, self.owners))
        )

    def reconnect(self):
        return State(self.names, tuple(Owner() if owner else None for owner in self.owners))

    def ready(self):
        return next(
            (index for index in (self.turn, 1 - self.turn)
             if self.owners[index] is not None and self.owners[index].scan is not None),
            None,
        )

    def tick(self, index):
        owner = self.owners[index]
        scan = owner.scan
        remaining = self.names & ~((1 << (scan.after + 1)) - 1)
        head = remaining & -remaining
        staged = scan.staged | (head & MATCHES[index])
        if remaining != head:
            owner = replace(owner, scan=Scan(head.bit_length() - 1, staged, scan.dirty))
        elif scan.dirty:
            owner = replace(owner, scan=Scan())
        else:
            owner = Owner(committed=staged, scan=None)
        return replace(self.with_owner(index, owner), turn=1 - index)


def confirmed(owner):
    return (owner.committed or 0) if owner is not None else 0


def demand(state):
    exact, broad = map(confirmed, state.owners)
    return exact | broad


def pages_left(state):
    # A dirty pass reaches its end once, then one clean pass suffices.
    return sum(
        NAME_COUNT - owner.scan.after - 1 + NAME_COUNT * owner.scan.dirty
        for owner in state.owners if owner is not None and owner.scan is not None
    )


def explore():
    if not __debug__:
        raise RuntimeError("selector scan model requires enabled assertions")
    initial = State()
    queue = deque([initial])
    seen = {initial}
    edges = 0
    while queue:
        state = queue.popleft()
        successors = [state.source_changed(index) for index in range(NAME_COUNT)]
        for index, owner in enumerate(state.owners):
            changed = state.with_owner(index, Owner() if owner is None else None)
            other = state.owners[1 - index]
            assert changed.owners[1 - index] == other
            if owner is not None:
                assert demand(changed) == confirmed(other)
            else:
                assert demand(changed) == demand(state), "unresolved owner has no membership"
            successors.append(changed)
        reset = state.reconnect()
        assert demand(reset) == 0 and all(
            (before is None) == (after is None)
            for before, after in zip(state.owners, reset.owners)
        )
        successors.append(reset)
        index = state.ready()
        if index is None:
            assert pages_left(state) == 0
            for owner, mask in zip(state.owners, MATCHES):
                if owner is not None:
                    assert owner.committed == state.names & mask
        else:
            advanced = state.tick(index)
            owner = state.owners[index]
            updated = advanced.owners[index]
            assert advanced.owners[1 - index] == state.owners[1 - index]
            assert 0 <= pages_left(advanced) < pages_left(state) <= 2 * (2 * NAME_COUNT - 1)
            if updated.scan is None:
                assert not owner.scan.dirty
                assert updated.committed == state.names & MATCHES[index]
            else:
                assert updated.committed == owner.committed
            successors.append(advanced)
        for successor in successors:
            edges += 1
            if successor not in seen:
                seen.add(successor)
                queue.append(successor)
    print(f"selector scan model: {len(seen)} reachable states, {edges} checked transitions")


if __name__ == "__main__":
    explore()
