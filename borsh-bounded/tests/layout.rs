//! `BORSH_LAYOUT` changes when the encoding's shape changes, and only then.

// The types exist only for their layouts.
#![allow(dead_code)]

use borsh::BorshSerialize;
use borsh_bounded::{BoundedVec, MaxBorshSize};

fn layout<T: MaxBorshSize>() -> u64 {
    T::BORSH_LAYOUT
}

mod v1 {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub struct Order {
        pub id: u64,
        pub amount: u128,
    }
    #[derive(BorshSerialize, MaxBorshSize)]
    pub enum Side {
        Buy,
        Sell,
    }
}

/// The same shape as `v1`, declared again: equal layouts.
mod same {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub struct Order {
        pub id: u64,
        pub amount: u128,
    }
    #[derive(BorshSerialize, MaxBorshSize)]
    pub enum Side {
        Buy,
        Sell,
    }
}

mod field_added {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub struct Order {
        pub id: u64,
        pub amount: u128,
        pub fee: u128,
    }
}

mod field_retyped {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub struct Order {
        pub id: u64,
        pub amount: u64,
    }
}

mod fields_swapped {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub struct Order {
        pub amount: u128,
        pub id: u64,
    }
}

mod field_renamed {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub struct Order {
        pub id: u64,
        pub value: u128,
    }
}

mod field_skipped {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub struct Order {
        pub id: u64,
        pub amount: u128,
        #[borsh(skip)]
        pub cache: Vec<u8>,
    }
}

mod variants_swapped {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub enum Side {
        Sell,
        Buy,
    }
}

mod variant_added {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    pub enum Side {
        Buy,
        Sell,
        Hold,
    }
}

mod discriminants {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    #[borsh(use_discriminant = true)]
    pub enum Side {
        Buy = 1,
        Sell = 2,
    }
}

mod discriminant_changed {
    use super::*;
    #[derive(BorshSerialize, MaxBorshSize)]
    #[borsh(use_discriminant = true)]
    pub enum Side {
        Buy = 1,
        Sell = 3,
    }
}

/// Discriminants that name constants: changing a constant's value changes
/// the encoding, though the text is the same.
mod named_discriminants {
    pub mod v1 {
        use super::super::*;
        const SELL: u8 = 2;
        #[derive(BorshSerialize, MaxBorshSize)]
        #[borsh(use_discriminant = true)]
        #[repr(u8)]
        pub enum Side {
            Buy = 1,
            Sell = SELL,
        }
    }
    pub mod changed {
        use super::super::*;
        const SELL: u8 = 3;
        #[derive(BorshSerialize, MaxBorshSize)]
        #[borsh(use_discriminant = true)]
        #[repr(u8)]
        pub enum Side {
            Buy = 1,
            Sell = SELL,
        }
    }
}

/// A field with a written bound counts its type as written.
mod written_bound {
    pub mod v1 {
        use super::super::*;
        #[derive(BorshSerialize, MaxBorshSize)]
        pub struct Memo {
            #[max_borsh_size(8)]
            pub tag: [u8; 8],
        }
    }
    pub mod retyped {
        use super::super::*;
        #[derive(BorshSerialize, MaxBorshSize)]
        pub struct Memo {
            #[max_borsh_size(8)]
            pub tag: [i8; 8],
        }
    }
}

#[derive(BorshSerialize, MaxBorshSize)]
struct Holds<T> {
    item: T,
}

#[test]
fn equal_shapes_have_equal_layouts() {
    assert_eq!(layout::<v1::Order>(), layout::<same::Order>());
    assert_eq!(layout::<v1::Side>(), layout::<same::Side>());
    assert_eq!(layout::<v1::Order>(), layout::<field_skipped::Order>(), "a skipped field isn't encoded");
}

#[test]
fn struct_changes_change_the_layout() {
    let v1 = layout::<v1::Order>();
    assert_ne!(v1, layout::<field_added::Order>());
    assert_ne!(v1, layout::<field_retyped::Order>());
    assert_ne!(v1, layout::<fields_swapped::Order>());
    assert_ne!(v1, layout::<field_renamed::Order>(), "names count, so swapped same-typed fields are seen");
    assert_ne!(
        layout::<written_bound::v1::Memo>(),
        layout::<written_bound::retyped::Memo>(),
        "a written bound still counts its field's type"
    );
}

#[test]
fn enum_changes_change_the_layout() {
    let v1 = layout::<v1::Side>();
    assert_ne!(v1, layout::<variants_swapped::Side>());
    assert_ne!(v1, layout::<variant_added::Side>());
    assert_ne!(v1, layout::<discriminants::Side>());
    assert_ne!(layout::<discriminants::Side>(), layout::<discriminant_changed::Side>());
    assert_ne!(
        layout::<named_discriminants::v1::Side>(),
        layout::<named_discriminants::changed::Side>(),
        "a discriminant counts by its value"
    );
}

#[test]
fn nested_changes_reach_the_outer_type() {
    assert_ne!(layout::<Holds<v1::Order>>(), layout::<Holds<field_added::Order>>());
    assert_ne!(layout::<Option<v1::Order>>(), layout::<Option<field_added::Order>>());
    assert_ne!(layout::<BoundedVec<v1::Order, 4>>(), layout::<BoundedVec<field_added::Order, 4>>());
}

#[test]
fn built_in_types() {
    assert_ne!(layout::<u64>(), layout::<u128>());
    assert_ne!(layout::<(u8, u16)>(), layout::<(u16, u8)>());
    assert_ne!(layout::<[u8; 4]>(), layout::<[u8; 5]>());
    assert_eq!(layout::<Box<u64>>(), layout::<u64>(), "a box encodes as its contents");
    assert_eq!(
        layout::<BoundedVec<u8, 4>>(),
        layout::<BoundedVec<u8, 8>>(),
        "a capacity isn't part of the encoding"
    );
}
