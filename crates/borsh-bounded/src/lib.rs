//! Borsh types whose largest encoding is known at compile time.
//!
//! [`MaxBorshSize::MAX_BORSH_SIZE`] is the most bytes `borsh::to_vec` can
//! return for any value of a type. Fixed-size types implement it directly;
//! collections get it through a capacity in their type: [`BoundedVec`],
//! [`BoundedString`], [`BoundedBTreeMap`] and [`BoundedBTreeSet`], which
//! encode exactly like `Vec`, `String`, `BTreeMap` and `BTreeSet` (in Borsh
//! and serde) and refuse, when built or decoded, more than their capacity.
//! `#[derive(MaxBorshSize)]` covers structs and enums made of such types.
//!
//! [`MaxBorshSize::BORSH_LAYOUT`] is a hash of the shape of a type's
//! encoding, so that bytes written for one shape can be refused by code
//! expecting another (see [`layout`]).
//!
//! [`MaxJsonLen`] is the same bound for serde_json's compact encoding, with
//! `#[derive(MaxJsonLen)]`.
//!
//! Features:
//! - `serde` (default): `Serialize` and `Deserialize` for the bounded types,
//!   and [`MaxJsonLen`].
//! - `schemars`: `JsonSchema` (schemars 0.8) for the bounded types, outside
//!   Wasm: the inner collection's schema, with the capacity as its maximum.
//! - `schema`: borsh's `BorshSchema` for the bounded types.
//! - `near-sdk`: [`MaxBorshSize`] and [`MaxJsonLen`] for near-sdk's types,
//!   and `schemars`, which NEAR's ABI needs.

#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Deref;

use borsh::{BorshDeserialize, BorshSerialize};
pub use borsh_bounded_derive::MaxBorshSize;
#[cfg(feature = "serde")]
pub use json::MaxJsonLen;

#[cfg(feature = "serde")]
mod json;

// The derive names `::borsh_bounded`, here too.
extern crate self as borsh_bounded;

/// A type whose Borsh encoding is never longer than `MAX_BORSH_SIZE` bytes.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no maximum Borsh size",
    label = "its encoding can be any length",
    note = "use a type with a bound in it (`BoundedVec<T, N>`, `BoundedString<N>`, `BoundedBTreeMap<K, V, N>`, \
            `BoundedBTreeSet<T, N>`), or `#[derive(MaxBorshSize)]` for your own types"
)]
pub trait MaxBorshSize {
    /// The most bytes `borsh::to_vec(&value)` returns for any value.
    const MAX_BORSH_SIZE: usize;

    /// A hash of the shape of the encoding: which values it holds, in which
    /// order, of which types, and under which field and variant names.
    /// Values encoded for one layout should not be decoded as another.
    ///
    /// `#[derive(MaxBorshSize)]` computes it. A hand-written impl builds it
    /// with [`layout`], and must change it whenever the encoding changes.
    const BORSH_LAYOUT: u64;
}

/// A layout hash: `name`, then `parts` (the layouts of what it contains), in
/// order. For a hand-written [`MaxBorshSize`] impl, name the encoding and
/// list the layouts of its parts, such as
/// `layout("Fee { amount, token }", &[u128::BORSH_LAYOUT, AccountId::BORSH_LAYOUT])`,
/// and change `name` when the encoding changes in a way `parts` don't show.
pub const fn layout(name: &str, parts: &[u64]) -> u64 {
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u64;
        h = h.wrapping_mul(PRIME);
        i += 1;
    }
    // Ends the name, so that parts can't be confused with its bytes.
    h ^= 0xff;
    h = h.wrapping_mul(PRIME);
    let mut j = 0;
    while j < parts.len() {
        let part = parts[j].to_le_bytes();
        let mut k = 0;
        while k < 8 {
            h ^= part[k] as u64;
            h = h.wrapping_mul(PRIME);
            k += 1;
        }
        j += 1;
    }
    h
}

#[doc(hidden)]
pub mod __private {
    #[cfg(feature = "serde")]
    pub use crate::json::__private::{array, delimited};

    pub const fn sum(terms: &[usize]) -> usize {
        let mut total = 0usize;
        let mut i = 0;
        while i < terms.len() {
            total = total.saturating_add(terms[i]);
            i += 1;
        }
        total
    }

    pub const fn max(terms: &[usize]) -> usize {
        let mut m = 0usize;
        let mut i = 0;
        while i < terms.len() {
            if terms[i] > m {
                m = terms[i];
            }
            i += 1;
        }
        m
    }
}

macro_rules! fixed {
    // Each layout is named by a literal, which no toolchain can print
    // differently (as it could `stringify!`).
    ($($t:ty as $name:literal => $n:expr),* $(,)?) => {
        $(impl MaxBorshSize for $t {
            const MAX_BORSH_SIZE: usize = $n;
            const BORSH_LAYOUT: u64 = layout($name, &[]);
        })*
    };
}

fixed! {
    () as "()" => 0,
    bool as "bool" => 1,
    u8 as "u8" => 1,
    i8 as "i8" => 1,
    u16 as "u16" => 2,
    i16 as "i16" => 2,
    u32 as "u32" => 4,
    i32 as "i32" => 4,
    f32 as "f32" => 4,
    char as "char" => 4,
    u64 as "u64" => 8,
    i64 as "i64" => 8,
    f64 as "f64" => 8,
    usize as "usize" => 8,
    isize as "isize" => 8,
    u128 as "u128" => 16,
    i128 as "i128" => 16,
}

impl<T: MaxBorshSize, const N: usize> MaxBorshSize for [T; N] {
    const MAX_BORSH_SIZE: usize = T::MAX_BORSH_SIZE.saturating_mul(N);
    const BORSH_LAYOUT: u64 = layout("[T; N]", &[T::BORSH_LAYOUT, N as u64]);
}

impl<T: MaxBorshSize> MaxBorshSize for Option<T> {
    const MAX_BORSH_SIZE: usize = 1usize.saturating_add(T::MAX_BORSH_SIZE);
    const BORSH_LAYOUT: u64 = layout("Option", &[T::BORSH_LAYOUT]);
}

impl<T: MaxBorshSize, E: MaxBorshSize> MaxBorshSize for Result<T, E> {
    const MAX_BORSH_SIZE: usize =
        1usize.saturating_add(__private::max(&[T::MAX_BORSH_SIZE, E::MAX_BORSH_SIZE]));
    const BORSH_LAYOUT: u64 = layout("Result", &[T::BORSH_LAYOUT, E::BORSH_LAYOUT]);
}

impl<T: MaxBorshSize + ?Sized> MaxBorshSize for Box<T> {
    const MAX_BORSH_SIZE: usize = T::MAX_BORSH_SIZE;
    // Encoded as `T` is.
    const BORSH_LAYOUT: u64 = T::BORSH_LAYOUT;
}

impl<T: ?Sized> MaxBorshSize for std::marker::PhantomData<T> {
    const MAX_BORSH_SIZE: usize = 0;
    // Encoded as nothing, like `()`.
    const BORSH_LAYOUT: u64 = <() as MaxBorshSize>::BORSH_LAYOUT;
}

macro_rules! tuples {
    ($($name:ident)+) => {
        impl<$($name: MaxBorshSize),+> MaxBorshSize for ($($name,)+) {
            const MAX_BORSH_SIZE: usize = __private::sum(&[$($name::MAX_BORSH_SIZE),+]);
            const BORSH_LAYOUT: u64 = layout("tuple", &[$($name::BORSH_LAYOUT),+]);
        }
    };
}

tuples!(A);
tuples!(A B);
tuples!(A B C);
tuples!(A B C D);
tuples!(A B C D E);
tuples!(A B C D E F);
tuples!(A B C D E F G);
tuples!(A B C D E F G H);
tuples!(A B C D E F G H I);
tuples!(A B C D E F G H I J);
tuples!(A B C D E F G H I J K);
tuples!(A B C D E F G H I J K L);

#[cfg(feature = "near-sdk")]
mod near {
    use super::{layout, MaxBorshSize};

    fixed! {
        // Encoded as a string: its length, then at most 64 bytes.
        near_sdk::AccountId as "near_sdk::AccountId" => 4 + 64,
        near_sdk::NearToken as "near_sdk::NearToken" => 16,
        near_sdk::Gas as "near_sdk::Gas" => 8,
        near_sdk::json_types::U128 as "near_sdk::json_types::U128" => 16,
        near_sdk::json_types::I128 as "near_sdk::json_types::I128" => 16,
        near_sdk::json_types::U64 as "near_sdk::json_types::U64" => 8,
        near_sdk::json_types::I64 as "near_sdk::json_types::I64" => 8,
        // A `Vec<u8>`: its length, a curve tag, then at most an ML-DSA-65
        // key's 1952 bytes.
        near_sdk::PublicKey as "near_sdk::PublicKey" => 4 + 1 + 1952,
    }
}

/// A collection longer than its capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLong {
    /// The collection's length.
    pub len: usize,
    /// Its capacity.
    pub max: usize,
}

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} items, more than the {} allowed", self.len, self.max)
    }
}

impl std::error::Error for TooLong {}

fn check(len: usize, max: usize) -> Result<(), TooLong> {
    if len > max {
        Err(TooLong { len, max })
    } else {
        Ok(())
    }
}

fn invalid(e: TooLong) -> borsh::io::Error {
    borsh::io::Error::new(borsh::io::ErrorKind::InvalidData, e.to_string())
}

macro_rules! bounded {
    (
        $(#[$doc:meta])*
        $name:ident<$($p:ident),*>($inner:ty), deref $target:ty, len $len:expr, max $max:expr,
        layout $layout:expr, json_max $kind:ident.$field:ident
        $(, where $($bound:tt)*)?
    ) => {
        $(#[$doc])*
        #[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name<$($p,)* const N: usize>($inner);

        impl<$($p,)* const N: usize> $name<$($p,)* N> {
            /// The most items it holds.
            pub const CAPACITY: usize = N;

            /// The collection inside.
            pub fn into_inner(self) -> $inner {
                self.0
            }
        }

        impl<$($p,)* const N: usize> Deref for $name<$($p,)* N> {
            type Target = $target;

            fn deref(&self) -> &$target {
                &self.0
            }
        }

        impl<$($p,)* const N: usize> TryFrom<$inner> for $name<$($p,)* N> {
            type Error = TooLong;

            fn try_from(inner: $inner) -> Result<Self, TooLong> {
                let len: fn(&$inner) -> usize = $len;
                check(len(&inner), N).map(|()| $name(inner))
            }
        }

        impl<$($p,)* const N: usize> From<$name<$($p,)* N>> for $inner {
            fn from(b: $name<$($p,)* N>) -> $inner {
                b.0
            }
        }

        impl<$($p: BorshSerialize,)* const N: usize> BorshSerialize for $name<$($p,)* N> {
            fn serialize<W: borsh::io::Write>(&self, writer: &mut W) -> borsh::io::Result<()> {
                BorshSerialize::serialize(&self.0, writer)
            }
        }

        #[cfg(feature = "schema")]
        impl<$($p,)* const N: usize> borsh::BorshSchema for $name<$($p,)* N>
        where
            $inner: borsh::BorshSchema,
        {
            fn add_definitions_recursively(
                definitions: &mut BTreeMap<borsh::schema::Declaration, borsh::schema::Definition>,
            ) {
                <$inner>::add_definitions_recursively(definitions)
            }

            fn declaration() -> borsh::schema::Declaration {
                <$inner>::declaration()
            }
        }

        /// The inner collection's schema, with `N` as its most items, entries or
        /// characters. Outside Wasm only, where near-sdk derives `JsonSchema` for
        /// NEAR's ABI.
        #[cfg(all(feature = "schemars", not(target_arch = "wasm32")))]
        impl<$($p,)* const N: usize> schemars::JsonSchema for $name<$($p,)* N>
        where
            $inner: schemars::JsonSchema,
        {
            fn is_referenceable() -> bool {
                false
            }

            fn schema_name() -> String {
                <$inner>::schema_name()
            }

            fn json_schema(generator: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
                let mut schema = <$inner>::json_schema(generator).into_object();
                schema.$kind().$field = u32::try_from(N).ok();
                schema.into()
            }
        }

        /// Refuses an input over `N` from its length prefix (a byte count
        /// for a string, an item count for a collection), before decoding
        /// the rest.
        impl<$($p,)* const N: usize> BorshDeserialize for $name<$($p,)* N>
        where
            $inner: BorshDeserialize,
        {
            fn deserialize_reader<R: borsh::io::Read>(reader: &mut R) -> borsh::io::Result<Self> {
                use borsh::io::Read;
                let mut prefix = [0u8; 4];
                reader.read_exact(&mut prefix)?;
                check(u32::from_le_bytes(prefix) as usize, N).map_err(invalid)?;
                let inner = <$inner>::deserialize_reader(&mut (&prefix[..]).chain(reader))?;
                Self::try_from(inner).map_err(invalid)
            }
        }

        #[cfg(feature = "serde")]
        impl<$($p,)* const N: usize> serde::Serialize for $name<$($p,)* N>
        where
            $inner: serde::Serialize,
        {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                serde::Serialize::serialize(&self.0, s)
            }
        }

        #[cfg(feature = "serde")]
        impl<'de, $($p,)* const N: usize> serde::Deserialize<'de> for $name<$($p,)* N>
        where
            $inner: serde::Deserialize<'de>,
        {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                Self::try_from(<$inner as serde::Deserialize>::deserialize(d)?).map_err(serde::de::Error::custom)
            }
        }

        impl<$($p: MaxBorshSize,)* const N: usize> MaxBorshSize for $name<$($p,)* N> {
            const MAX_BORSH_SIZE: usize = $max;
            // Encoded as the unbounded collection; the capacity isn't part of
            // the encoding.
            const BORSH_LAYOUT: u64 = $layout;
        }
    };
}

bounded! {
    /// A `Vec<T>` of at most `N` items.
    BoundedVec<T>(Vec<T>), deref [T], len Vec::len,
    max 4usize.saturating_add(T::MAX_BORSH_SIZE.saturating_mul(N)),
    layout layout("Vec", &[T::BORSH_LAYOUT]), json_max array.max_items
}

bounded! {
    /// A `String` of at most `N` bytes of UTF-8.
    BoundedString<>(String), deref str, len String::len, max 4usize.saturating_add(N),
    // JSON Schema counts characters, never more than bytes: a looser bound.
    layout layout("String", &[]), json_max string.max_length
}

bounded! {
    /// A `BTreeMap<K, V>` of at most `N` entries.
    BoundedBTreeMap<K, V>(BTreeMap<K, V>), deref BTreeMap<K, V>, len BTreeMap::len,
    max 4usize.saturating_add(K::MAX_BORSH_SIZE.saturating_add(V::MAX_BORSH_SIZE).saturating_mul(N)),
    layout layout("BTreeMap", &[K::BORSH_LAYOUT, V::BORSH_LAYOUT]), json_max object.max_properties
}

bounded! {
    /// A `BTreeSet<T>` of at most `N` items.
    BoundedBTreeSet<T>(BTreeSet<T>), deref BTreeSet<T>, len BTreeSet::len,
    max 4usize.saturating_add(T::MAX_BORSH_SIZE.saturating_mul(N)),
    layout layout("BTreeSet", &[T::BORSH_LAYOUT]), json_max array.max_items
}

impl<T, const N: usize> BoundedVec<T, N> {
    /// An empty vector.
    pub const fn new() -> Self {
        BoundedVec(Vec::new())
    }

    /// Appends `item`, or gives it back when full.
    pub fn try_push(&mut self, item: T) -> Result<(), T> {
        if self.0.len() >= N {
            return Err(item);
        }
        self.0.push(item);
        Ok(())
    }

    /// Removes the last item and returns it, if any.
    pub fn pop(&mut self) -> Option<T> {
        self.0.pop()
    }

    /// The first `N` items of `items`, dropping the rest.
    pub fn truncating(items: impl IntoIterator<Item = T>) -> Self {
        BoundedVec(items.into_iter().take(N).collect())
    }

    /// The items, to change in place (their number can't change).
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.0
    }

    /// `f` applied to each item, in order, with the same bound: it can't
    /// fail, since the length doesn't change.
    pub fn map<U>(self, f: impl FnMut(T) -> U) -> BoundedVec<U, N> {
        BoundedVec(self.0.into_iter().map(f).collect())
    }
}

impl<T, const N: usize> IntoIterator for BoundedVec<T, N> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T, const N: usize> IntoIterator for &'a BoundedVec<T, N> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<const N: usize> BoundedString<N> {
    /// An empty string.
    pub const fn new() -> Self {
        BoundedString(String::new())
    }

    /// `s` cut to at most `N` bytes, at a character boundary.
    pub fn truncating(s: &str) -> Self {
        BoundedString(s[..s.floor_char_boundary(N)].to_owned())
    }

    /// [`BoundedString::truncating`], cutting `s` in place.
    pub fn truncating_owned(mut s: String) -> Self {
        s.truncate(s.floor_char_boundary(N));
        BoundedString(s)
    }
}

impl<const N: usize> TryFrom<&str> for BoundedString<N> {
    type Error = TooLong;

    fn try_from(s: &str) -> Result<Self, TooLong> {
        if s.len() > N {
            return Err(TooLong { len: s.len(), max: N });
        }
        Ok(BoundedString(s.to_owned()))
    }
}

impl<const N: usize> fmt::Display for BoundedString<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<K: Ord, V, const N: usize> BoundedBTreeMap<K, V, N> {
    /// An empty map.
    pub const fn new() -> Self {
        BoundedBTreeMap(BTreeMap::new())
    }

    /// Inserts `value` at `key`, returning the value it replaced, or gives both
    /// back when the map is full and `key` is new.
    pub fn try_insert(&mut self, key: K, value: V) -> Result<Option<V>, (K, V)> {
        if self.0.len() >= N && !self.0.contains_key(&key) {
            return Err((key, value));
        }
        Ok(self.0.insert(key, value))
    }

    /// Removes `key`, returning its value, if it was there.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.0.remove(key)
    }
}

impl<T: Ord, const N: usize> BoundedBTreeSet<T, N> {
    /// An empty set.
    pub const fn new() -> Self {
        BoundedBTreeSet(BTreeSet::new())
    }

    /// Inserts `item`, returning whether it was new, or gives it back when
    /// the set is full and `item` is new.
    pub fn try_insert(&mut self, item: T) -> Result<bool, T> {
        if self.0.len() >= N && !self.0.contains(&item) {
            return Err(item);
        }
        Ok(self.0.insert(item))
    }

    /// Removes `item`, returning whether it was there.
    pub fn remove(&mut self, item: &T) -> bool {
        self.0.remove(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(BorshSerialize, MaxBorshSize)]
    struct Order {
        id: u64,
        note: BoundedString<10>,
        #[borsh(skip)]
        _cache: Vec<u8>,
    }

    #[derive(BorshSerialize, MaxBorshSize)]
    enum Event {
        Placed(Order),
        Cancelled { id: u64 },
        Cleared,
    }

    #[derive(BorshSerialize, MaxBorshSize)]
    struct Wrapper<T> {
        items: BoundedVec<T, 3>,
    }

    /// The largest value of a type encodes to exactly its bound.
    fn exact<T: BorshSerialize + MaxBorshSize>(value: &T) {
        assert_eq!(borsh::to_vec(value).unwrap().len(), T::MAX_BORSH_SIZE);
    }

    #[test]
    fn bounds_match_the_largest_encodings() {
        let order =
            || Order { id: 1, note: BoundedString::try_from("0123456789").unwrap(), _cache: vec![1; 99] };
        exact(&order());
        exact(&Event::Placed(order()));
        exact(&Wrapper { items: BoundedVec::<u32, 3>::try_from(vec![1, 2, 3]).unwrap() });
        exact(&Some([7u16; 4]));
        exact(&(1u8, 2u128, true));
        exact(&BoundedBTreeMap::<u8, u64, 2>::try_from(BTreeMap::from([(1, 2), (3, 4)])).unwrap());
        exact(&BoundedBTreeSet::<u32, 2>::try_from(BTreeSet::from([1, 2])).unwrap());
        assert_eq!(Event::MAX_BORSH_SIZE, 1 + Order::MAX_BORSH_SIZE);
        for e in [Event::Cancelled { id: 1 }, Event::Cleared] {
            assert!(borsh::to_vec(&e).unwrap().len() < Event::MAX_BORSH_SIZE);
        }
    }

    #[derive(BorshSerialize, MaxBorshSize)]
    struct Written {
        #[borsh(serialize_with = "write_twice")]
        #[max_borsh_size(8)]
        n: u32,
    }

    fn write_twice<W: borsh::io::Write>(n: &u32, w: &mut W) -> borsh::io::Result<()> {
        n.serialize(w)?;
        n.serialize(w)
    }

    #[test]
    fn written_bounds_and_primitives() {
        exact(&Written { n: 1 });
        exact(&usize::MAX);
        exact(&[Some(u128::MAX); 2]);
    }

    #[cfg(feature = "near-sdk")]
    #[test]
    fn near_sdk_types_have_their_largest_encodings() {
        exact(&"a".repeat(64).parse::<near_sdk::AccountId>().unwrap());
        assert_eq!(<near_sdk::AccountId as MaxBorshSize>::MAX_BORSH_SIZE, 68);
        exact(&near_sdk::NearToken::from_yoctonear(u128::MAX));
        exact(&near_sdk::json_types::U128(u128::MAX));
        let key = format!("ml-dsa-65:{}", near_sdk::bs58::encode(vec![7u8; 1952]).into_string());
        exact(&key.parse::<near_sdk::PublicKey>().unwrap());
    }

    #[test]
    fn over_capacity_is_refused_when_decoded() {
        let string = borsh::to_vec(&"abcd".to_owned()).unwrap();
        assert!(BoundedString::<3>::try_from_slice(&string).is_err());
        let map = borsh::to_vec(&BTreeMap::from([(1u8, 1u8), (2, 2), (3, 3)])).unwrap();
        assert!(BoundedBTreeMap::<u8, u8, 2>::try_from_slice(&map).is_err());
        let set = borsh::to_vec(&BTreeSet::from([1u8, 2, 3])).unwrap();
        assert!(BoundedBTreeSet::<u8, 2>::try_from_slice(&set).is_err());
        #[cfg(feature = "serde")]
        {
            assert!(serde_json::from_str::<BoundedVec<u8, 2>>("[1,2,3]").is_err());
            assert!(serde_json::from_str::<BoundedVec<u8, 3>>("[1,2,3]").is_ok());
        }
    }

    /// The length prefix alone refuses an oversized input: a claimed length
    /// is never decoded.
    #[test]
    fn an_oversized_prefix_is_refused_before_the_rest() {
        let claims_a_billion = 1_000_000_000u32.to_le_bytes();
        let err = BoundedVec::<u64, 4>::try_from_slice(&claims_a_billion).unwrap_err();
        assert!(err.to_string().contains("1000000000"), "{err}");
        let exact = borsh::to_vec(&"abc".to_owned()).unwrap();
        assert_eq!(&*BoundedString::<3>::try_from_slice(&exact).unwrap(), "abc");
    }

    #[test]
    fn capacity_is_enforced_when_built_and_decoded() {
        assert_eq!(BoundedVec::<u8, 2>::try_from(vec![1, 2, 3]), Err(TooLong { len: 3, max: 2 }));
        let mut v = BoundedVec::<u8, 2>::new();
        assert_eq!((v.try_push(1), v.try_push(2), v.try_push(3)), (Ok(()), Ok(()), Err(3)));
        let bytes = borsh::to_vec(&vec![1u8, 2, 3]).unwrap();
        assert!(BoundedVec::<u8, 2>::try_from_slice(&bytes).is_err());
        assert_eq!(BoundedVec::<u8, 3>::try_from_slice(&bytes).unwrap().into_inner(), vec![1, 2, 3]);
        #[cfg(feature = "serde")]
        {
            assert!(serde_json::from_str::<BoundedString<3>>("\"abcd\"").is_err());
            assert_eq!(serde_json::to_string(&BoundedString::<3>::truncating("héllo")).unwrap(), "\"hé\"");
        }
    }

    #[test]
    fn encodings_are_the_inner_collections() {
        let v = BoundedVec::<u16, 4>::try_from(vec![1, 2]).unwrap();
        assert_eq!(borsh::to_vec(&v).unwrap(), borsh::to_vec(&vec![1u16, 2]).unwrap());
        #[cfg(feature = "serde")]
        assert_eq!(serde_json::to_string(&v).unwrap(), "[1,2]");
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn json_schemas_are_the_inner_ones_with_the_capacity() {
        fn schema<T: schemars::JsonSchema>() -> serde_json::Value {
            serde_json::to_value(schemars::schema_for!(T)).unwrap()
        }
        let with_max = |mut inner: serde_json::Value, key: &str| {
            inner[key] = 3.into();
            inner
        };
        assert_eq!(schema::<BoundedVec<u8, 3>>(), with_max(schema::<Vec<u8>>(), "maxItems"));
        assert_eq!(schema::<BoundedString<3>>(), with_max(schema::<String>(), "maxLength"));
        assert_eq!(
            schema::<BoundedBTreeMap<String, u8, 3>>(),
            with_max(schema::<BTreeMap<String, u8>>(), "maxProperties")
        );
        assert_eq!(schema::<BoundedBTreeSet<u8, 3>>(), with_max(schema::<BTreeSet<u8>>(), "maxItems"));
    }
}
