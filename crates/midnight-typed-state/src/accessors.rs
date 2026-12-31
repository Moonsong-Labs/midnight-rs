use midnight_base_crypto::fab::{AlignedValue, InvalidBuiltinDecode, ValueSlice};
use midnight_onchain_state::state::StateValue;
use midnight_storage::db::InMemoryDB;
use midnight_storage::storage::HashMap;
use midnight_transient_crypto::merkle_tree::{MerkleTree, MerkleTreeDigest};
use std::borrow::Cow;
use std::marker::PhantomData;

use crate::StateError;

/// Typed accessor for a Midnight contract map field.
///
/// Maps are stored as `HashMap<AlignedValue, StateValue<InMemoryDB>, InMemoryDB>`.
/// The accessor provides typed lookup and iteration by converting keys and values
/// through `Into<AlignedValue>` / `TryFrom<&ValueSlice>`.
///
/// For a map whose values are ADTs, `V` is what a read of the inner ADT gives:
/// its `MapAccessor`, `SetAccessor`, `NumberedSetAccessor`, `ListAccessor` or
/// `MerkleTreeAccessor`, or a `u64` for a `Counter`. Then `get` returns that `V`
/// for the ADT that a key holds.
pub struct MapAccessor<'a, K, V> {
    map: Cow<'a, HashMap<AlignedValue, StateValue<InMemoryDB>, InMemoryDB>>,
    _phantom: PhantomData<(K, V)>,
}

impl<'a, K, V> MapAccessor<'a, K, V> {
    /// Wraps a `Map` field.
    ///
    /// # Errors
    ///
    /// Returns an error if `sv` is not a `Map`.
    pub fn from_state(sv: &'a StateValue<InMemoryDB>) -> Result<Self, StateError> {
        crate::nav::map_value(sv).map(|map| Self {
            map: Cow::Borrowed(map),
            _phantom: PhantomData,
        })
    }

    /// Returns the number of entries in the map.
    pub fn size(&self) -> usize {
        self.map.size()
    }

    /// Returns `true` if the map has no entries.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

impl<K: Into<AlignedValue>, V> MapAccessor<'_, K, V> {
    /// Returns `true` if the map contains the given key.
    pub fn contains_key(&self, key: K) -> bool {
        self.map.contains_key(&key.into())
    }
}

impl<K, V> MapAccessor<'_, K, V>
where
    K: Into<AlignedValue>,
    for<'vs> V: TryFrom<&'vs ValueSlice, Error = InvalidBuiltinDecode>,
{
    /// Looks up a key in the map and converts the associated cell value.
    ///
    /// Returns `None` if the key is not present. Returns `Some(Err(..))` if the
    /// key is present but the value cannot be converted.
    pub fn get(&self, key: K) -> Option<Result<V, StateError>> {
        let sp = self.map.get(&key.into())?;
        Some(crate::nav::cell_as(&sp))
    }
}

impl<K, V> MapAccessor<'_, K, V>
where
    for<'vs> K: TryFrom<&'vs ValueSlice, Error = InvalidBuiltinDecode>,
    for<'vs> V: TryFrom<&'vs ValueSlice, Error = InvalidBuiltinDecode>,
{
    /// Iterates over all key-value pairs, converting both keys and values.
    pub fn iter(&self) -> impl Iterator<Item = Result<(K, V), StateError>> + '_ {
        self.map.iter().map(|pair| {
            let (key_sp, val_sp) = &*pair;
            let key_av: &AlignedValue = key_sp;
            let k = K::try_from(&*key_av.value).map_err(StateError::Conversion)?;
            let v = crate::nav::cell_as(val_sp)?;
            Ok((k, v))
        })
    }
}

impl<'a, K, K2, V2> MapAccessor<'a, K, MapAccessor<'a, K2, V2>>
where
    K: Into<AlignedValue>,
{
    /// Looks up a key in a map whose values are maps, and wraps the map that
    /// the key holds.
    ///
    /// Returns `None` if the key is not present. Returns `Some(Err(..))` if the
    /// key holds a value that is not a `Map`.
    pub fn get(&self, key: K) -> Option<Result<MapAccessor<'a, K2, V2>, StateError>> {
        let value = self.map.get(&key.into())?;
        Some(crate::nav::map_value(&value).map(|map| MapAccessor {
            map: Cow::Owned(map.clone()),
            _phantom: PhantomData,
        }))
    }
}

impl<'a, K, T> MapAccessor<'a, K, SetAccessor<'a, T>>
where
    K: Into<AlignedValue>,
{
    /// Looks up a key in a map whose values are sets, and wraps the set that
    /// the key holds.
    ///
    /// Returns `None` if the key is not present. Returns `Some(Err(..))` if the
    /// key holds a value that is not a `Set`.
    pub fn get(&self, key: K) -> Option<Result<SetAccessor<'a, T>, StateError>> {
        let value = self.map.get(&key.into())?;
        Some(SetAccessor::from_state(&value).map(SetAccessor::into_owned))
    }
}

impl<'a, K, T> MapAccessor<'a, K, NumberedSetAccessor<'a, T>>
where
    K: Into<AlignedValue>,
{
    /// Looks up a key in a map whose values are numbered sets, and wraps the
    /// numbered set that the key holds.
    ///
    /// Returns `None` if the key is not present. Returns `Some(Err(..))` if the
    /// key holds a value that is not a `NumberedSet`.
    pub fn get(&self, key: K) -> Option<Result<NumberedSetAccessor<'a, T>, StateError>> {
        let value = self.map.get(&key.into())?;
        Some(NumberedSetAccessor::from_state(&value).map(NumberedSetAccessor::into_owned))
    }
}

impl<'a, K, T> MapAccessor<'a, K, ListAccessor<'a, T>>
where
    K: Into<AlignedValue>,
{
    /// Looks up a key in a map whose values are lists, and wraps the list that
    /// the key holds.
    ///
    /// Returns `None` if the key is not present. Returns `Some(Err(..))` if the
    /// key holds a value that is not a `List`.
    pub fn get(&self, key: K) -> Option<Result<ListAccessor<'a, T>, StateError>> {
        let value = self.map.get(&key.into())?;
        Some(ListAccessor::from_state(&value).map(ListAccessor::into_owned))
    }
}

impl<'a, K> MapAccessor<'a, K, MerkleTreeAccessor<'a>>
where
    K: Into<AlignedValue>,
{
    /// Looks up a key in a map whose values are `MerkleTree`s or
    /// `HistoricMerkleTree`s, and wraps the tree that the key holds.
    ///
    /// Returns `None` if the key is not present. Returns `Some(Err(..))` if the
    /// key holds a value that is not a tree.
    pub fn get(&self, key: K) -> Option<Result<MerkleTreeAccessor<'a>, StateError>> {
        let value = self.map.get(&key.into())?;
        Some(MerkleTreeAccessor::from_state(&value).map(MerkleTreeAccessor::into_owned))
    }
}

/// Typed accessor for a Midnight contract set field.
///
/// Sets are stored as `HashMap<AlignedValue, StateValue<InMemoryDB>, InMemoryDB>`
/// where every value is `StateValue::Null`. The accessor provides typed membership
/// checks and iteration over the key set.
pub struct SetAccessor<'a, T> {
    map: Cow<'a, HashMap<AlignedValue, StateValue<InMemoryDB>, InMemoryDB>>,
    _phantom: PhantomData<T>,
}

impl<'a, T> SetAccessor<'a, T> {
    /// Wraps a `Set` field: a `Map` from each element to `Null`.
    ///
    /// # Errors
    ///
    /// Returns an error if `sv` is not a `Map`.
    pub fn from_state(sv: &'a StateValue<InMemoryDB>) -> Result<Self, StateError> {
        crate::nav::map_value(sv).map(|map| Self {
            map: Cow::Borrowed(map),
            _phantom: PhantomData,
        })
    }

    fn into_owned(self) -> SetAccessor<'static, T> {
        SetAccessor {
            map: Cow::Owned(self.map.into_owned()),
            _phantom: PhantomData,
        }
    }

    /// Returns the number of elements in the set.
    pub fn size(&self) -> usize {
        self.map.size()
    }

    /// Returns `true` if the set has no elements.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

impl<T: Into<AlignedValue>> SetAccessor<'_, T> {
    /// Returns `true` if the set contains the given element.
    pub fn contains(&self, key: T) -> bool {
        self.map.contains_key(&key.into())
    }
}

impl<T> SetAccessor<'_, T>
where
    for<'vs> T: TryFrom<&'vs ValueSlice, Error = InvalidBuiltinDecode>,
{
    /// Iterates over all elements in the set, converting each key.
    pub fn iter(&self) -> impl Iterator<Item = Result<T, StateError>> + '_ {
        self.map
            .keys()
            .map(|key_av| T::try_from(&*key_av.value).map_err(StateError::Conversion))
    }
}

/// The slot of a `NumberedSet` that holds its counter.
const NUMBERED_SET_COUNTER: usize = 0;
/// The slot of a `NumberedSet` that holds its elements and their numbers.
const NUMBERED_SET_ELEMENTS: usize = 1;

/// Typed accessor for a Midnight contract numbered set field.
///
/// A Compact `NumberedSet<T>` is a `StateValue::Array` `[counter, elements]`:
/// `counter` is a `Cell(u64)`, and `elements` is a `Map` from each element to a
/// `Cell(u64)` with its number.
pub struct NumberedSetAccessor<'a, T> {
    counter: u64,
    elements: MapAccessor<'a, T, u64>,
}

impl<'a, T> NumberedSetAccessor<'a, T> {
    /// Wraps a `NumberedSet` field: a `[counter, elements]` array.
    ///
    /// # Errors
    ///
    /// Returns an error if `sv` is not an `Array` of a `Cell(u64)` and a `Map`.
    pub fn from_state(sv: &'a StateValue<InMemoryDB>) -> Result<Self, StateError> {
        Ok(Self {
            counter: crate::nav::cell_as(crate::nav::get_field(sv, NUMBERED_SET_COUNTER)?)?,
            elements: MapAccessor::from_state(crate::nav::get_field(sv, NUMBERED_SET_ELEMENTS)?)?,
        })
    }

    fn into_owned(self) -> NumberedSetAccessor<'static, T> {
        NumberedSetAccessor {
            counter: self.counter,
            elements: MapAccessor {
                map: Cow::Owned(self.elements.map.into_owned()),
                _phantom: PhantomData,
            },
        }
    }

    /// Returns the value of the counter: the number that the next inserted
    /// element receives.
    pub fn counter(&self) -> u64 {
        self.counter
    }

    /// Returns the elements of the set, each with its number.
    pub fn elements(&self) -> &MapAccessor<'a, T, u64> {
        &self.elements
    }
}

/// The slot of a `List` node that holds its first element.
const LIST_HEAD: usize = 0;
/// The slot of a `List` node that holds the node of the remaining elements.
const LIST_TAIL: usize = 1;
/// The slot of a `List` node that holds the element count.
const LIST_LENGTH: usize = 2;

/// Typed accessor for a Midnight contract list field.
///
/// A Compact `List<T>` is a chain of `StateValue::Array` nodes `[head, tail, len]`:
/// `head` is a `Cell` with the first element, `tail` is the node of the remaining
/// elements, and `len` is a `Cell(u64)` with the element count. The empty list is
/// `[Null, Null, Cell(0)]`. `pushFront` puts a new node in front, so index 0 is the
/// element pushed last.
pub struct ListAccessor<'a, T> {
    node: Cow<'a, StateValue<InMemoryDB>>,
    len: usize,
    _phantom: PhantomData<T>,
}

impl<T> std::fmt::Debug for ListAccessor<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListAccessor")
            .field("len", &self.len)
            .finish()
    }
}

impl<'a, T> ListAccessor<'a, T> {
    /// Wraps a `List` field: a `[head, tail, len]` node.
    ///
    /// # Errors
    ///
    /// Returns an error if `sv` is not an `Array` with a `Cell(u64)` length slot.
    pub fn from_state(sv: &'a StateValue<InMemoryDB>) -> Result<Self, StateError> {
        let len: u64 = crate::nav::cell_as(crate::nav::get_field(sv, LIST_LENGTH)?)?;
        let len = usize::try_from(len)
            .map_err(|_| StateError::Conversion(InvalidBuiltinDecode("usize")))?;
        Ok(Self {
            node: Cow::Borrowed(sv),
            len,
            _phantom: PhantomData,
        })
    }

    fn into_owned(self) -> ListAccessor<'static, T> {
        ListAccessor {
            node: Cow::Owned(self.node.into_owned()),
            len: self.len,
            _phantom: PhantomData,
        }
    }

    /// Returns the number of elements in the list.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the list has no elements.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<T> ListAccessor<'_, T>
where
    for<'vs> T: TryFrom<&'vs ValueSlice, Error = InvalidBuiltinDecode>,
{
    /// Returns the element at `index`, counted from the front of the list.
    ///
    /// Walks `index` tail nodes, so the cost grows with `index`. Returns `None` if
    /// `index` is not less than [`Self::len`]. Returns `Some(Err(..))` if a node on
    /// the way is malformed or the element cannot be converted.
    pub fn get(&self, index: usize) -> Option<Result<T, StateError>> {
        if index >= self.len {
            return None;
        }
        let node = (0..index).try_fold(&*self.node, |node, _| {
            crate::nav::get_field(node, LIST_TAIL)
        });
        Some(node.and_then(list_head))
    }

    /// Iterates over the elements from the front of the list, converting each one.
    ///
    /// Yields [`Self::len`] items. The first `Err`, for a malformed node or an
    /// element that does not convert, ends the iteration.
    pub fn iter(&self) -> impl Iterator<Item = Result<T, StateError>> + '_ {
        let mut next = Some(Ok(&*self.node));
        (0..self.len).map_while(move |_| match next.take()? {
            Ok(node) => {
                let head = list_head(node);
                next = head.is_ok().then(|| crate::nav::get_field(node, LIST_TAIL));
                Some(head)
            }
            Err(e) => Some(Err(e)),
        })
    }
}

/// Converts the head element of the `List` node `node`.
fn list_head<T>(node: &StateValue<InMemoryDB>) -> Result<T, StateError>
where
    for<'vs> T: TryFrom<&'vs ValueSlice, Error = InvalidBuiltinDecode>,
{
    crate::nav::cell_as(crate::nav::get_field(node, LIST_HEAD)?)
}

/// Structural accessor for a Midnight contract merkle tree field.
///
/// Merkle trees only store leaf hashes, not the original typed values. This
/// accessor provides structural access to the tree: root hash, height, and the
/// next free slot index.
///
/// On chain, a tree field is a `StateValue::Array`. A `MerkleTree` field has 2
/// slots, and a `HistoricMerkleTree` field has 3:
/// - `[0]`: `StateValue::BoundedMerkleTree(MerkleTree<(), InMemoryDB>)`, the live tree.
/// - `[1]`: `StateValue::Cell(u64)`, the `first_free` index.
/// - `[2]`: `HistoricMerkleTree` only. `StateValue::Map` from each past root to
///   `Null`. A ledger field starts with the root of the blank tree. A tree that
///   a ledger `Map` holds starts with no root.
pub struct MerkleTreeAccessor<'a> {
    tree: Cow<'a, MerkleTree<(), InMemoryDB>>,
    first_free: u64,
}

impl std::fmt::Debug for MerkleTreeAccessor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MerkleTreeAccessor")
            .field("height", &self.tree.height())
            .field("first_free", &self.first_free)
            .finish()
    }
}

impl<'a> MerkleTreeAccessor<'a> {
    /// Creates a new accessor from the `StateValue::Array` of a tree field.
    ///
    /// Reads slots `[0]` and `[1]` of the layout that [`MerkleTreeAccessor`]
    /// describes, so it takes both kinds of tree. The accessor does not expose
    /// the past roots of a `HistoricMerkleTree`. Read slot `[2]` of `sv` for
    /// them.
    pub fn from_state(sv: &'a StateValue<InMemoryDB>) -> Result<Self, StateError> {
        // Element [0]: BoundedMerkleTree
        let tree = match crate::nav::get_field(sv, 0)? {
            StateValue::BoundedMerkleTree(t) => t,
            other => {
                return Err(StateError::UnexpectedVariant {
                    expected: "BoundedMerkleTree",
                    actual: crate::nav::variant_name(other),
                });
            }
        };

        // Element [1]: Cell containing u64 (first_free counter)
        let first_free = crate::nav::cell_as(crate::nav::get_field(sv, 1)?)?;

        Ok(Self {
            tree: Cow::Borrowed(tree),
            first_free,
        })
    }

    fn into_owned(self) -> MerkleTreeAccessor<'static> {
        MerkleTreeAccessor {
            tree: Cow::Owned(self.tree.into_owned()),
            first_free: self.first_free,
        }
    }

    /// Returns the height of the merkle tree.
    pub fn height(&self) -> u8 {
        self.tree.height()
    }

    /// Returns the index of the next free slot.
    pub fn first_free(&self) -> u64 {
        self.first_free
    }

    /// Returns the root hash of the merkle tree, if the tree has been rehashed.
    pub fn root(&self) -> Option<MerkleTreeDigest> {
        self.tree.root()
    }
}
