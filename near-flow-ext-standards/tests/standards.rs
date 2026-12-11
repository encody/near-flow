//! The interfaces are bounded and speak each standard's JSON.

use near_flow::{BoundedString, MaxJsonLen};
use near_flow_ext_standards::{ft, mt, nft, storage};
use near_sdk::serde::{de::DeserializeOwned, Serialize};
use near_sdk::serde_json::{self, json, Value};

/// Every method's arguments and result have a bound, so a flow's budget is
/// charged at it rather than at the contract's caps.
#[test]
fn every_method_is_bounded() {
    macro_rules! bounded {
        ($($module:ident :: $method:ident),* $(,)?) => {$({
            let b = $module::__flow_bounds::$method();
            assert!(b.args.is_some(), "{}: arguments have no bound", stringify!($method));
            assert!(b.result.is_some(), "{}: the result has no bound", stringify!($method));
        })*};
    }
    use ft::{ext_ft_core, ext_ft_metadata, ext_ft_receiver};
    use mt::{ext_mt_core, ext_mt_receiver};
    use nft::{
        ext_nft_approval, ext_nft_approval_receiver, ext_nft_core, ext_nft_enumeration, ext_nft_metadata,
        ext_nft_payout, ext_nft_receiver,
    };
    use storage::ext_storage_management;
    bounded!(
        ext_storage_management::storage_deposit,
        ext_storage_management::storage_withdraw,
        ext_storage_management::storage_unregister,
        ext_storage_management::storage_balance_bounds,
        ext_storage_management::storage_balance_of,
        ext_ft_core::ft_transfer,
        ext_ft_core::ft_transfer_call,
        ext_ft_core::ft_total_supply,
        ext_ft_core::ft_balance_of,
        ext_ft_metadata::ft_metadata,
        ext_ft_receiver::ft_on_transfer,
        ext_nft_core::nft_transfer,
        ext_nft_core::nft_transfer_call,
        ext_nft_core::nft_token,
        ext_nft_metadata::nft_metadata,
        ext_nft_approval::nft_approve,
        ext_nft_approval::nft_revoke,
        ext_nft_approval::nft_revoke_all,
        ext_nft_approval::nft_is_approved,
        ext_nft_enumeration::nft_total_supply,
        ext_nft_enumeration::nft_tokens,
        ext_nft_enumeration::nft_supply_for_owner,
        ext_nft_enumeration::nft_tokens_for_owner,
        ext_nft_payout::nft_payout,
        ext_nft_payout::nft_transfer_payout,
        ext_nft_receiver::nft_on_transfer,
        ext_nft_approval_receiver::nft_on_approve,
        ext_mt_core::mt_transfer,
        ext_mt_core::mt_batch_transfer,
        ext_mt_core::mt_transfer_call,
        ext_mt_core::mt_batch_transfer_call,
        ext_mt_core::mt_token,
        ext_mt_core::mt_balance_of,
        ext_mt_core::mt_batch_balance_of,
        ext_mt_core::mt_supply,
        ext_mt_core::mt_batch_supply,
        ext_mt_receiver::mt_on_transfer,
    );
}

/// `json` decodes as `T` and encodes back to the same JSON.
fn round_trips<T: Serialize + DeserializeOwned>(json: Value) -> T {
    let value: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&value).unwrap(), json);
    value
}

/// The longest value encodes within its type's bound.
fn within_bound<T: Serialize + MaxJsonLen>(value: &T) {
    let len = serde_json::to_vec(value).unwrap().len();
    assert!(len <= T::MAX_JSON_LEN, "{len} > {}", T::MAX_JSON_LEN);
}

fn longest<const N: usize>() -> BoundedString<N> {
    // Escaped as `\"`: the longest a string of `N` bytes encodes.
    "\"".repeat(N).try_into().unwrap()
}

#[test]
fn storage_shapes() {
    round_trips::<storage::StorageBalance>(json!({ "total": "100", "available": "0" }));
    round_trips::<storage::StorageBalanceBounds>(json!({ "min": "1250000000000000000000", "max": null }));
}

#[test]
fn ft_metadata_shape_and_bound() {
    let m: ft::FungibleTokenMetadata = round_trips(json!({
        "spec": "ft-1.0.0",
        "name": "Wrapped NEAR",
        "symbol": "wNEAR",
        "icon": "data:image/svg+xml,<svg/>",
        "reference": null,
        "reference_hash": null,
        "decimals": 24,
    }));
    assert_eq!(m.decimals, 24);
    within_bound(&ft::FungibleTokenMetadata {
        spec: longest(),
        name: longest(),
        symbol: longest(),
        icon: Some(longest()),
        reference: Some(longest()),
        reference_hash: Some(longest()),
        decimals: u8::MAX,
    });
}

#[test]
fn nft_shapes() {
    let token: nft::Token = round_trips(json!({
        "token_id": "1",
        "owner_id": "alice.near",
        "metadata": {
            "title": "One", "description": null, "media": "ipfs://x", "media_hash": null,
            "copies": 1, "issued_at": null, "expires_at": null, "starts_at": null,
            "updated_at": null, "extra": null, "reference": null, "reference_hash": null,
        },
        "approved_account_ids": { "market.near": 3 },
    }));
    assert_eq!(&*token.owner_id, "alice.near");
    round_trips::<nft::Payout>(json!({ "payout": { "alice.near": "90", "artist.near": "10" } }));
    round_trips::<nft::NFTContractMetadata>(json!({
        "spec": "nft-1.0.0", "name": "N", "symbol": "N", "icon": null,
        "base_uri": null, "reference": null, "reference_hash": null,
    }));
}

#[test]
fn mt_shapes() {
    // An approval is `[owner_id, approval_id]`.
    let approvals: mt::Batch<Option<mt::Approval>> = round_trips(json!([["alice.near", 4], null]));
    assert_eq!(approvals.len(), 2);
    round_trips::<mt::Batch<Option<mt::Token>>>(json!([{ "token_id": "a", "owner_id": null }, null]));
    let too_many = json!(vec!["1"; near_flow_ext_standards::limits::MAX_TOKENS + 1]);
    assert!(serde_json::from_value::<mt::Batch<near_sdk::json_types::U128>>(too_many).is_err());
}
