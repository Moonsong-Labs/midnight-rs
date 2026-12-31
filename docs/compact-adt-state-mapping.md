# Compact ADT to StateValue mapping

> How the Compact compiler's high-level ledger ADTs map to the low-level `StateValue` enum in midnight-ledger's Rust runtime.

## StateValue variants

The on-chain state tree is built from five primitives defined in [`midnight-ledger/onchain-state/src/state.rs`](https://github.com/midnightntwrk/midnight-ledger/blob/d245ff7069f3dc74f5d3e7f23b26fbc0acd152d7/onchain-state/src/state.rs#L79):

```rust
pub enum StateValue<D: DB = InMemoryDB> {
    Null,                                        // tag 0
    Cell(Sp<AlignedValue, D>),                   // tag 1
    Map(HashMap<AlignedValue, StateValue<D>, D>), // tag 2
    Array(Array<StateValue<D>, D>),              // tag 3
    BoundedMerkleTree(MerkleTree<(), D>),         // tag 4
}
```

## Compact ADTs

The Compact compiler defines the ledger ADTs of each target in `compiler/<target>/midnight-ledger.ss` using `declare-ledger-adt`. This page describes the ADTs of the `ledger-9` target. Each ADT specifies an `initial-value` using `state-value` tags that map directly to `StateValue` variants.

### Summary

| Compact ADT | `StateValue` encoding | Initial value |
|---|---|---|
| `Cell<T>` | `Cell(value)` | `Cell(rt-null T)` |
| `Counter` | `Cell(u64)` | `Cell(align 0 8)` — a zero u64 |
| `Set<T>` | `Map({})` | `Map({})` — empty map |
| `NumberedSet<T>` | `Array([counter, elements])` | `Array([Cell(0), Map({})])` |
| `Map<K, V>` | `Map({})` | `Map({})` — empty map |
| `List<T>` | `Array([head, tail, len])` | `Array([Null, Null, Cell(0)])` |
| `MerkleTree<n, T>` | `Array([BoundedMerkleTree, free_idx])` | `Array([BoundedMerkleTree(n, []), Cell(0)])` |
| `HistoricMerkleTree<n, T>` | `Array([BoundedMerkleTree, ...])` | Similar to MerkleTree with additional history state |

### Cell\<T\>

A single value wrapper. This is the only ADT users never write explicitly — when a ledger field is declared as `ledger x: Field`, the compiler implicitly wraps it in `Cell<Field>`. In the compiler IR the ADT is renamed to `__compact_Cell` to distinguish it from user-written type references.

```
StateValue::Cell(aligned_value)
```

Operations: `read`, `write`, `resetToDefault`.

### Counter

A u64 counter stored as a single `Cell` containing an 8-byte aligned value.

```
StateValue::Cell(align(0, 8))   // 8 bytes, initialized to 0
```

Operations: `read`, `lessThan`, `increment(Uint16)`, `decrement(Uint16)`, `raiseTo(Uint64)`, `lowerTo(Uint64)`, `resetToDefault`.

Note: increment/decrement use VM `addi`/`subi` instructions directly on the cell value, so Counter is not a `Map` or `Array` — it's a plain `Cell` with arithmetic operations.

### Set\<T\>

An unbounded set, implemented as a `Map` where keys are the set elements. The values in the map are not meaningful — membership is determined by key presence.

```
StateValue::Map({
    aligned_elem_1 => ...,
    aligned_elem_2 => ...,
})
```

Operations: `member`, `insert`, `remove`, `isEmpty`, `size`, `resetToDefault`.

### NumberedSet\<T\>

A set that numbers its elements, encoded as a 2-element `Array` representing `[counter, elements]`. An inserted element receives the value of the counter as its number:

```
StateValue::Array([
    StateValue::Cell(align(counter, 8)),
    StateValue::Map({
        aligned_elem => StateValue::Cell(align(number, 8)),
        ...
    }),
])
```

`insert` then adds 1 to the counter, and `insertWithoutAdvancing` leaves it. Both leave an element that is already in the set as it is.

Operations: the operations of `Set` and of `Counter`, with `lookup` and `insertWithoutAdvancing`.

### Map\<K, V\>

An unbounded key-value map. Each entry maps an `AlignedValue` key to a `Cell`-wrapped value.

```
StateValue::Map({
    aligned_key => StateValue::Cell(aligned_value),
    ...
})
```

Operations: `has`, `lookup`, `insert`, `update`, `remove`, `isEmpty`, `size`, `resetToDefault`.

The value type `V` can itself be an ADT (the `ADT/Type` parameter kind), allowing nested structures like `Map<Field, Set<Field>>`. Each entry then holds the `StateValue` of that ADT in place of a `Cell`. The SDK runs and reads a `Map` whose values are `Counter`s, `Map`s, `Set`s, `NumberedSet`s, `List`s, `MerkleTree`s or `HistoricMerkleTree`s. `default<V>` and `insertDefault` insert the `initial-value` that the compiler declares for the ADT. So an inner `HistoricMerkleTree` starts with an empty map of past roots, while a field of that type starts with the root of the blank tree. The generated accessor of the field reads an inner ADT through the accessor of its kind, and an inner `Counter` as a `u64`.

### List\<T\>

A linked list encoded as a 3-element `Array` representing `[head, tail, length]`:

```
StateValue::Array([
    StateValue::Cell(head_value) | StateValue::Null,  // head
    StateValue::Array([...]) | StateValue::Null,       // tail (recursive)
    StateValue::Cell(align(length, 8)),                // length as u64
])
```

An empty list is `Array([Null, Null, Cell(0)])`. Each `push` prepends a new head node.

Operations: `head`, `push`, `pop`, `nth`, `isEmpty`, `size`, `resetToDefault`.

### MerkleTree\<n, T\>

A bounded Merkle tree of depth `n` (where `2 ≤ n ≤ 32`), stored as a 2-element `Array`:

```
StateValue::Array([
    StateValue::BoundedMerkleTree(height=n, leaves=[...]),
    StateValue::Cell(align(first_free, 8)),  // next free leaf index
])
```

Operations: `insert`, `isEmpty`, `size`, `resetToDefault` (plus JS-only: `root`, `first_free`, `path_for_leaf`).

### HistoricMerkleTree\<n, T\>

Similar to `MerkleTree` but with additional state for history tracking (previous roots/snapshots). Uses the same `Array` + `BoundedMerkleTree` encoding with extra entries.

## Where the definitions live

| Layer | Location | Role |
|---|---|---|
| ADT declarations | `compiler/<target>/midnight-ledger.ss` | Defines type params, initial values, and VM operations |
| Macro expansion | `compiler/ledger.ss` | `declare-ledger-adt` macro, collects definitions |
| Compiler integration | `compiler/analysis-passes.ss` | Injects ADTs into the standard library environment |
| On-chain runtime | `midnight-ledger/onchain-state/src/state.rs` | `StateValue` enum that the VM operates on |

The Compact compiler and the Rust runtime define these structures independently — they must stay in sync by convention, not by code generation.
