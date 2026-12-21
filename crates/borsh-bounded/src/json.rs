//! [`MaxJsonLen`]: the JSON counterpart of [`MaxBorshSize`](crate::MaxBorshSize).

pub use borsh_bounded_derive::MaxJsonLen;

use crate::{BoundedBTreeMap, BoundedBTreeSet, BoundedString, BoundedVec};

/// A type whose compact JSON encoding (`serde_json::to_vec`) is never longer
/// than `MAX_JSON_LEN` bytes.
///
/// It bounds what serde's derived or standard `Serialize` writes: JSON with
/// whitespace, or a type whose `Serialize` is written by hand, can be longer.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no maximum JSON length",
    label = "its JSON can be any length",
    note = "use a type with a bound in it (`BoundedVec<T, N>`, `BoundedString<N>`, `BoundedBTreeMap<K, V, N>`, \
            `BoundedBTreeSet<T, N>`), or `#[derive(MaxJsonLen)]` for your own types"
)]
pub trait MaxJsonLen {
    /// The most bytes `serde_json::to_vec(&value)` returns for any value.
    const MAX_JSON_LEN: usize;
}

#[doc(hidden)]
pub mod __private {
    use crate::__private::sum;

    /// `[a,b,..]` with `n` items of at most `item` bytes each.
    pub const fn array(n: usize, item: usize) -> usize {
        2usize.saturating_add(n.saturating_mul(item)).saturating_add(n.saturating_sub(1))
    }

    /// `{..}` or `[..]` around `items`, comma-separated.
    pub const fn delimited(items: &[usize]) -> usize {
        2usize.saturating_add(sum(items)).saturating_add(items.len().saturating_sub(1))
    }
}

macro_rules! fixed {
    ($($t:ty => $n:expr),* $(,)?) => {
        $(impl MaxJsonLen for $t { const MAX_JSON_LEN: usize = $n; })*
    };
}

// Integers as their longest decimal (with a sign); `usize` as a 64-bit one.
fixed! {
    () => 4, bool => 5, u8 => 3, i8 => 4, u16 => 5, i16 => 6, u32 => 10, i32 => 11,
    u64 => 20, i64 => 20, usize => 20, isize => 20, u128 => 39, i128 => 40,
    // `"\u001f"`: serde_json escapes control characters as six bytes.
    char => 8,
}

impl<T: ?Sized> MaxJsonLen for std::marker::PhantomData<T> {
    const MAX_JSON_LEN: usize = 4;
}

impl<T: MaxJsonLen> MaxJsonLen for Option<T> {
    const MAX_JSON_LEN: usize = crate::__private::max(&[4, T::MAX_JSON_LEN]);
}

/// `{"Ok":..}` or `{"Err":..}`.
impl<T: MaxJsonLen, E: MaxJsonLen> MaxJsonLen for Result<T, E> {
    const MAX_JSON_LEN: usize = crate::__private::max(&[
        7usize.saturating_add(T::MAX_JSON_LEN),
        8usize.saturating_add(E::MAX_JSON_LEN),
    ]);
}

impl<T: MaxJsonLen + ?Sized> MaxJsonLen for Box<T> {
    const MAX_JSON_LEN: usize = T::MAX_JSON_LEN;
}

impl<T: MaxJsonLen, const N: usize> MaxJsonLen for [T; N] {
    const MAX_JSON_LEN: usize = __private::array(N, T::MAX_JSON_LEN);
}

macro_rules! tuples {
    ($($name:ident)+) => {
        impl<$($name: MaxJsonLen),+> MaxJsonLen for ($($name,)+) {
            const MAX_JSON_LEN: usize = __private::delimited(&[$($name::MAX_JSON_LEN),+]);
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

/// Quotes, and six bytes per byte of UTF-8 (a control character's escape).
impl<const N: usize> MaxJsonLen for BoundedString<N> {
    const MAX_JSON_LEN: usize = 2usize.saturating_add(N.saturating_mul(6));
}

impl<T: MaxJsonLen, const N: usize> MaxJsonLen for BoundedVec<T, N> {
    const MAX_JSON_LEN: usize = __private::array(N, T::MAX_JSON_LEN);
}

impl<T: MaxJsonLen, const N: usize> MaxJsonLen for BoundedBTreeSet<T, N> {
    const MAX_JSON_LEN: usize = __private::array(N, T::MAX_JSON_LEN);
}

/// Each entry is `key:value`; serde_json quotes keys that aren't strings, so
/// a key counts two bytes more than its own bound.
impl<K: MaxJsonLen, V: MaxJsonLen, const N: usize> MaxJsonLen for BoundedBTreeMap<K, V, N> {
    const MAX_JSON_LEN: usize =
        __private::array(N, K::MAX_JSON_LEN.saturating_add(3).saturating_add(V::MAX_JSON_LEN));
}

#[cfg(feature = "near-sdk")]
mod near {
    use super::MaxJsonLen;

    fixed! {
        // At most 64 characters, none of which JSON escapes.
        near_sdk::AccountId => 2 + 64,
        // Decimal strings.
        near_sdk::NearToken => 2 + 39,
        near_sdk::Gas => 2 + 20,
        near_sdk::json_types::U128 => 2 + 39,
        near_sdk::json_types::I128 => 2 + 40,
        near_sdk::json_types::U64 => 2 + 20,
        near_sdk::json_types::I64 => 2 + 20,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::MaxJsonLen;

    fn exact<T: serde::Serialize + MaxJsonLen>(value: &T) {
        assert_eq!(
            serde_json::to_vec(value).unwrap().len(),
            T::MAX_JSON_LEN,
            "{}",
            serde_json::to_string(value).unwrap()
        );
    }

    #[derive(serde::Serialize, MaxJsonLen)]
    struct Order {
        id: u64,
        #[serde(rename = "n\"ote")]
        note: BoundedString<2>,
        #[serde(skip)]
        _cache: Vec<u8>,
        tags: BoundedVec<i8, 2>,
    }

    #[derive(serde::Serialize, MaxJsonLen)]
    #[serde(rename_all = "camelCase")]
    enum Event {
        OrderPlaced(Order),
        Cancelled { order_id: u64 },
        Cleared,
        Pair(u8, bool),
    }

    #[derive(serde::Serialize, MaxJsonLen)]
    #[serde(tag = "kind", rename_all = "SCREAMING_SNAKE_CASE")]
    enum Tagged {
        LongName { amount: u128 },
        Unit,
    }

    #[derive(serde::Serialize, MaxJsonLen)]
    #[serde(tag = "t", content = "c")]
    enum Adjacent {
        A(i128),
        B,
    }

    #[derive(serde::Serialize, MaxJsonLen)]
    #[serde(untagged)]
    enum Either {
        Small(u8),
        Big(Option<u64>),
    }

    #[derive(serde::Serialize, MaxJsonLen)]
    #[serde(transparent)]
    struct Id(u32);

    #[derive(serde::Serialize, MaxJsonLen)]
    #[allow(dead_code)]
    struct Kept(u16, #[serde(skip)] u8);

    #[derive(serde::Serialize, MaxJsonLen)]
    #[serde(tag = "type", rename = "Payment")]
    struct Tagged2 {
        amount: u64,
    }

    #[derive(serde::Serialize, MaxJsonLen)]
    struct Pair(i16, Id);

    fn order() -> Order {
        Order {
            id: u64::MAX,
            note: BoundedString::try_from("\u{1}\u{2}").unwrap(),
            _cache: vec![1; 9],
            tags: BoundedVec::try_from(vec![i8::MIN, i8::MIN]).unwrap(),
        }
    }

    #[test]
    fn bounds_match_the_longest_encodings() {
        exact(&order());
        exact(&Event::OrderPlaced(order()));
        exact(&Tagged::LongName { amount: u128::MAX });
        exact(&Adjacent::A(i128::MIN));
        exact(&Either::Big(Some(u64::MAX)));
        exact(&Id(u32::MAX));
        exact(&Pair(i16::MIN, Id(u32::MAX)));
        exact(&Kept(u16::MAX, 0));
        exact(&Tagged2 { amount: u64::MAX });
        exact(&[Some(u16::MAX); 3]);
        exact(&(i32::MIN, (), '\u{1}'));
        exact(&Result::<u8, i64>::Err(i64::MIN));
        exact(
            &BoundedBTreeMap::<u8, bool, 2>::try_from(BTreeMap::from([(100, false), (200, false)])).unwrap(),
        );
        for e in [Event::Cancelled { order_id: u64::MAX }, Event::Cleared, Event::Pair(255, false)] {
            assert!(serde_json::to_vec(&e).unwrap().len() <= Event::MAX_JSON_LEN);
        }
        assert!(serde_json::to_vec(&Tagged::Unit).unwrap().len() <= Tagged::MAX_JSON_LEN);
        assert!(serde_json::to_vec(&Adjacent::B).unwrap().len() <= Adjacent::MAX_JSON_LEN);
        assert!(serde_json::to_vec(&Either::Small(u8::MAX)).unwrap().len() <= Either::MAX_JSON_LEN);
    }

    #[cfg(feature = "near-sdk")]
    #[test]
    fn near_sdk_types_encode_within_their_bounds() {
        use near_sdk::json_types::{I128, U128};
        exact(&U128(u128::MAX));
        exact(&I128(i128::MIN));
        exact(&near_sdk::NearToken::from_yoctonear(u128::MAX));
        exact(&near_sdk::Gas::from_gas(u64::MAX));
        exact(&"a".repeat(64).parse::<near_sdk::AccountId>().unwrap());
    }
}
