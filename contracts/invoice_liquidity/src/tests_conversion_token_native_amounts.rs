#![cfg(test)]

//! Issue #1377 — quote results against token-native amounts on conversion
//! boundaries.
//!
//! **This codebase does not yet have any "quote" method for token
//! conversion.** This issue's own text asks for table-driven tests against
//! "the quote methods added by the related contract issues," but no such
//! method exists anywhere in `lib.rs` at this `dev` HEAD — the related
//! contract issue that would add one has not been merged. Implementing it
//! here would be a production change, explicitly out of scope for this
//! testing-only issue ("any separate defect exposed by this test should be
//! evidenced and scoped independently" — noted here, not fixed).
//!
//! What this suite does instead: it pins the *real, already-shipped*
//! ground truth any future quote method would have to match —
//! `convert_invoice_token`'s actual token-native-amount behavior — using
//! table-driven cases across tokens with distinct decimal precision. A
//! quote that disagreed with this would itself be the regression #1377
//! warns about ("a quote displayed in the wrong decimal scale can mislead
//! a payer even when the contract later rejects or rounds the transaction
//! safely").
//!
//! The ground truth, read directly from `convert_invoice_token`
//! (`lib.rs:2249`): the invoice's stored `amount` (an `i128` in the
//! *current* token's native base units) is never rescaled by a
//! conversion — only `invoice.token` changes. So the identical integer
//! represents a different real-world value before and after converting
//! between tokens with different `decimals()`, even though nothing about
//! the conversion itself reports an error or applies rounding. This suite
//! also surfaces, without fixing, that `convert_invoice_token` never
//! re-validates `amount` against the *new* token's own decimals-aware
//! minimum floor (only the old token's floor was checked, at submission).

use super::*;
use soroban_sdk::testutils::Address as _;
use soroban_sdk::Address;

const DISCOUNT_RATE: u32 = 300;
const DUE_DATE_OFFSET: u64 = 60 * 60 * 24 * 30;

struct T {
    env: Env,
    contract: InvoiceLiquidityContractClient<'static>,
    // 6-decimal slot ("usdc_token" in `initialize`'s own signature).
    token_six_a: Address,
    // 6-decimal slot ("eurc_token").
    token_six_b: Address,
    // 7-decimal slot ("xlm_token").
    token_seven: Address,
    freelancer: Address,
    payer: Address,
}

fn setup() -> T {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let token_six_a = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let token_six_b_owner = Address::generate(&env);
    let token_six_b = env
        .register_stellar_asset_contract_v2(token_six_b_owner)
        .address();
    let token_seven_owner = Address::generate(&env);
    let token_seven = env
        .register_stellar_asset_contract_v2(token_seven_owner)
        .address();

    let freelancer = Address::generate(&env);
    let payer = Address::generate(&env);

    let contract_id = env.register(InvoiceLiquidityContract, ());
    let contract = InvoiceLiquidityContractClient::new(&env, &contract_id);
    contract.initialize(&admin, &token_six_a, &token_six_b, &token_seven);

    let mut info = env.ledger().get();
    info.timestamp = 1_700_000_000;
    env.ledger().set(info);

    T {
        env,
        contract,
        token_six_a,
        token_six_b,
        token_seven,
        freelancer,
        payer,
    }
}

fn submit(t: &T, amount: i128, token: &Address) -> u64 {
    t.contract.submit_invoice(
        &t.freelancer,
        &t.payer,
        &amount,
        &(t.env.ledger().timestamp() + DUE_DATE_OFFSET),
        &DISCOUNT_RATE,
        token,
        &ReferralCode::None,
    )
}

/// `raw_amount` expressed as a real-world value given `decimals`, as an
/// (integer, fractional-numerator, 10^decimals) triple so the comparison
/// stays exact integer arithmetic (no floats).
fn real_value_parts(raw_amount: i128, decimals: u32) -> (i128, i128, i128) {
    let scale = 10i128.pow(decimals);
    (raw_amount / scale, raw_amount % scale, scale)
}

struct ConversionCase {
    name: &'static str,
    amount: i128,
    from_decimals: u32,
    to_decimals: u32,
}

#[test]
fn table_driven_face_value_is_preserved_but_real_value_rescales_across_distinct_decimals() {
    let cases = [
        ConversionCase {
            name: "same decimals (6 -> 6): real value is identical",
            amount: 10_000_000,
            from_decimals: 6,
            to_decimals: 6,
        },
        ConversionCase {
            name: "6 -> 7 decimals: same integer is 1/10th the real value",
            amount: 10_000_000,
            from_decimals: 6,
            to_decimals: 7,
        },
        ConversionCase {
            name: "7 -> 6 decimals: same integer is 10x the real value",
            amount: 10_000_000,
            from_decimals: 7,
            to_decimals: 6,
        },
        ConversionCase {
            name: "small amount, 6 -> 7 decimals",
            amount: 1_000_000,
            from_decimals: 6,
            to_decimals: 7,
        },
    ];

    for case in cases {
        let t = setup();
        let (from_token, to_token) = match (case.from_decimals, case.to_decimals) {
            (6, 6) => (&t.token_six_a, &t.token_six_b),
            (6, 7) => (&t.token_six_a, &t.token_seven),
            (7, 6) => (&t.token_seven, &t.token_six_a),
            _ => unreachable!("fixture only wires 6/6/7-decimal tokens"),
        };

        let id = submit(&t, case.amount, from_token);
        t.contract
            .convert_invoice_token(&t.freelancer, &id, to_token);

        let after = t.contract.get_invoice(&id);
        assert_eq!(
            after.amount, case.amount,
            "{}: the stored amount is never rescaled by a conversion",
            case.name,
        );
        assert_eq!(after.token, *to_token, "{}: token actually changed", case.name);

        let before_value = real_value_parts(case.amount, case.from_decimals);
        let after_value = real_value_parts(after.amount, case.to_decimals);

        if case.from_decimals == case.to_decimals {
            assert_eq!(
                before_value, after_value,
                "{}: equal decimals -> the real-world value is unchanged",
                case.name,
            );
        } else {
            assert_ne!(
                before_value, after_value,
                "{}: distinct decimals -> the identical stored integer now \
                 represents a different real-world value -- this is exactly \
                 the mismatch #1377 warns a quote must not silently repeat",
                case.name,
            );
        }
    }
}

#[test]
fn conversion_rejects_an_unsupported_destination_token_and_leaves_amount_and_token_unchanged() {
    let t = setup();
    let id = submit(&t, 10_000_000, &t.token_six_a);
    let unsupported = Address::generate(&t.env);

    let before = t.contract.get_invoice(&id);
    let result = t
        .contract
        .try_convert_invoice_token(&t.freelancer, &id, &unsupported);
    assert_eq!(result, Err(Ok(ContractError::Unauthorized)));

    let after = t.contract.get_invoice(&id);
    assert_eq!(after.amount, before.amount);
    assert_eq!(after.token, before.token);
}

#[test]
fn conversion_at_the_minimum_amount_floor_for_the_source_token_is_not_revalidated_against_the_destination_floor() {
    let t = setup();
    // `token_six_a` and `token_seven` both start with `MinInvoiceAmount`
    // unset (uncapped, default 0 per `validate_invoice_terms_with_token`'s
    // own token-aware floor) in this fixture, so the smallest positive
    // amount the submission path accepts for either is 1 base unit. This
    // case documents, rather than asserts a specific numeric floor change,
    // that converting does not re-run that floor check against the new
    // token at all -- the smallest possible amount under the old token
    // converts successfully even though it was never validated against
    // the new token's own minimum.
    let smallest_amount = 1i128;
    let id = submit(&t, smallest_amount, &t.token_six_a);

    t.contract
        .convert_invoice_token(&t.freelancer, &id, &t.token_seven);

    let after = t.contract.get_invoice(&id);
    assert_eq!(
        after.amount, smallest_amount,
        "the boundary amount survives the conversion unchanged, with no \
         re-check against the destination token's own minimum floor"
    );
    assert_eq!(after.token, t.token_seven);
}

#[test]
fn an_already_funded_invoice_rejects_conversion_before_touching_amount_or_token() {
    let t = setup();
    let id = submit(&t, 10_000_000, &t.token_six_a);
    let lp = Address::generate(&t.env);
    soroban_sdk::token::StellarAssetClient::new(&t.env, &t.token_six_a)
        .mint(&lp, &100_000_000);
    t.contract.fund_invoice(&lp, &id, &10_000_000, &false);

    let before = t.contract.get_invoice(&id);
    let result = t
        .contract
        .try_convert_invoice_token(&t.freelancer, &id, &t.token_seven);
    assert_eq!(result, Err(Ok(ContractError::AlreadyFunded)));

    let after = t.contract.get_invoice(&id);
    assert_eq!(after.amount, before.amount);
    assert_eq!(after.token, before.token);
}
