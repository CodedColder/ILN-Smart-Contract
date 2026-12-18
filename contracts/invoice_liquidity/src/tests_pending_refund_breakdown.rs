//! Issue #1364 — pending refund liabilities by recipient and token, broken
//! down by reason.
//!
//! `get_pending_refund_breakdown` is a companion to the existing
//! `get_pending_payout`/`claim_pending_payout` aggregate (both left
//! unchanged). This suite pins: the breakdown always sums to the aggregate;
//! multiple reasons for the same recipient/token coexist and are both
//! cleared together by a single claim; an untouched pair returns an empty
//! breakdown rather than trapping; and the view never mutates escrow state.
#![cfg(test)]

use super::*;
use crate::token_safety::PayoutReason;
use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, Ledger},
    Address, Env,
};

const AMOUNT: i128 = 1_000_000_000;
const DISCOUNT_RATE: u32 = 300;
const DUE_DATE_OFFSET: u64 = 60 * 60 * 24 * 30;
const CONTRACT_BUFFER: i128 = AMOUNT * 100;

fn discount(amount: i128) -> i128 {
    amount * DISCOUNT_RATE as i128 / 10_000
}

// ----------------------------------------------------------------
// Minimal SEP-41/SAC-shaped token with a settable `authorized` flag, so a
// recipient can be frozen to force `pay_or_escrow`'s escrow path.
// ----------------------------------------------------------------

#[contracttype]
enum FreezableKey {
    Balance(Address),
    Authorized(Address),
}

fn fb_balance(env: &Env, id: &Address) -> i128 {
    env.storage()
        .persistent()
        .get(&FreezableKey::Balance(id.clone()))
        .unwrap_or(0)
}

#[contract]
pub struct FreezableToken;

#[contractimpl]
impl FreezableToken {
    pub fn decimals(_env: Env) -> u32 {
        7
    }

    pub fn authorized(env: Env, id: Address) -> bool {
        env.storage()
            .persistent()
            .get(&FreezableKey::Authorized(id))
            .unwrap_or(true)
    }

    pub fn set_authorized(env: Env, id: Address, flag: bool) {
        env.storage()
            .persistent()
            .set(&FreezableKey::Authorized(id), &flag);
    }

    pub fn balance(env: Env, id: Address) -> i128 {
        fb_balance(&env, &id)
    }

    pub fn mint(env: Env, to: Address, amount: i128) {
        let b = fb_balance(&env, &to);
        env.storage()
            .persistent()
            .set(&FreezableKey::Balance(to), &(b + amount));
    }

    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        from.require_auth();
        let fb = fb_balance(&env, &from);
        assert!(fb >= amount, "freezable-token: insufficient balance");
        env.storage()
            .persistent()
            .set(&FreezableKey::Balance(from), &(fb - amount));
        let tb = fb_balance(&env, &to);
        env.storage()
            .persistent()
            .set(&FreezableKey::Balance(to), &(tb + amount));
    }
}

// ----------------------------------------------------------------
// Fixture
// ----------------------------------------------------------------

struct T {
    env: Env,
    contract: InvoiceLiquidityContractClient<'static>,
    token: Address,
    mock: FreezableTokenClient<'static>,
    admin: Address,
    freelancer: Address,
    payer: Address,
    lp: Address,
}

fn setup() -> T {
    let env = Env::default();
    env.mock_all_auths();

    let token = env.register_contract(None, FreezableToken);
    let mock = FreezableTokenClient::new(&env, &token);

    let admin = Address::generate(&env);
    let freelancer = Address::generate(&env);
    let payer = Address::generate(&env);
    let lp = Address::generate(&env);

    let contract_id = env.register_contract(None, InvoiceLiquidityContract);
    let contract = InvoiceLiquidityContractClient::new(&env, &contract_id);

    let eurc = Address::generate(&env);
    let xlm = Address::generate(&env);
    contract.initialize(&admin, &token, &eurc, &xlm);

    mock.mint(&payer, &(AMOUNT * 10));
    mock.mint(&lp, &(AMOUNT * 10));
    mock.mint(&contract.address, &CONTRACT_BUFFER);

    let mut info = env.ledger().get();
    info.timestamp = 1_700_000_000;
    info.sequence_number += crate::constants::DEFAULT_RATE_LIMIT_LEDGERS as u32;
    env.ledger().set(info);

    T {
        env,
        contract,
        token,
        mock,
        admin,
        freelancer,
        payer,
        lp,
    }
}

fn submit(t: &T) -> u64 {
    t.contract.submit_invoice(
        &t.freelancer,
        &t.payer,
        &AMOUNT,
        &(t.env.ledger().timestamp() + DUE_DATE_OFFSET),
        &DISCOUNT_RATE,
        &t.token,
        &ReferralCode::None,
    )
}

fn advance_past_due(t: &T) {
    let mut info = t.env.ledger().get();
    info.timestamp += DUE_DATE_OFFSET + 1;
    t.env.ledger().set(info);
}

#[test]
fn breakdown_is_empty_for_an_untouched_recipient_and_does_not_trap() {
    let t = setup();
    let never_touched = Address::generate(&t.env);
    let breakdown = t.contract.get_pending_refund_breakdown(&never_touched, &t.token);
    assert_eq!(breakdown.len(), 0);
    assert_eq!(t.contract.get_pending_payout(&never_touched, &t.token), 0);
}

#[test]
fn cancellation_refund_is_tagged_and_reconciles_with_the_aggregate() {
    let t = setup();
    let id = submit(&t);
    let partial = AMOUNT / 4;
    t.contract.fund_invoice(&t.lp, &id, &partial, &false);

    t.mock.set_authorized(&t.lp, &false);
    t.contract.cancel_invoice(&id);

    let expected_refund = partial - discount(partial);
    let aggregate = t.contract.get_pending_payout(&t.lp, &t.token);
    assert_eq!(aggregate, expected_refund);

    let breakdown = t.contract.get_pending_refund_breakdown(&t.lp, &t.token);
    assert_eq!(breakdown.len(), 1);
    assert_eq!(breakdown.get(0).unwrap(), (PayoutReason::CancellationRefund, expected_refund));

    let sum: i128 = (0..breakdown.len())
        .map(|i| breakdown.get(i).unwrap().1)
        .sum();
    assert_eq!(sum, aggregate, "breakdown reconciles with the aggregate");
}

#[test]
fn settlement_fee_payout_and_settlement_payout_are_tagged_distinctly() {
    let t = setup();
    let id = submit(&t);
    t.contract.fund_invoice(&t.lp, &id, &AMOUNT, &false);

    // Freeze both the fee recipient (admin) and the funder (lp) so both
    // halves of mark_paid's settlement escrow instead of transferring.
    t.mock.set_authorized(&t.admin, &false);
    t.mock.set_authorized(&t.lp, &false);
    t.contract.mark_paid(&id, &AMOUNT);

    let admin_breakdown = t.contract.get_pending_refund_breakdown(&t.admin, &t.token);
    assert_eq!(admin_breakdown.len(), 1);
    assert_eq!(admin_breakdown.get(0).unwrap().0, PayoutReason::SettlementFeePayout);
    assert_eq!(
        admin_breakdown.get(0).unwrap().1,
        t.contract.get_pending_payout(&t.admin, &t.token)
    );

    let lp_breakdown = t.contract.get_pending_refund_breakdown(&t.lp, &t.token);
    assert_eq!(lp_breakdown.len(), 1);
    assert_eq!(lp_breakdown.get(0).unwrap().0, PayoutReason::SettlementPayout);
    assert_eq!(
        lp_breakdown.get(0).unwrap().1,
        t.contract.get_pending_payout(&t.lp, &t.token)
    );
}

#[test]
fn multiple_reasons_for_the_same_recipient_coexist_and_both_clear_on_one_claim() {
    let t = setup();

    // First: lp earns a SettlementPayout from a fully-funded, fully-paid
    // invoice while frozen.
    let id1 = submit(&t);
    t.contract.fund_invoice(&t.lp, &id1, &AMOUNT, &false);
    t.mock.set_authorized(&t.lp, &false);
    t.contract.mark_paid(&id1, &AMOUNT);

    let after_first = t.contract.get_pending_payout(&t.lp, &t.token);
    assert!(after_first > 0);

    // Second: lp also earns a DefaultRefund from a second, defaulted
    // invoice -- a genuinely different reason, same pair. Funding itself
    // requires the funder to be authorized (`fund_invoice` checks this
    // before ever transferring in), so lp is briefly unfrozen to fund this
    // invoice, then refrozen before the default refund is owed.
    t.mock.set_authorized(&t.lp, &true);
    let id2 = submit(&t);
    t.contract.fund_invoice(&t.lp, &id2, &AMOUNT, &false);
    t.mock.set_authorized(&t.lp, &false);
    advance_past_due(&t);
    t.contract.claim_default(&t.lp, &id2);

    let aggregate = t.contract.get_pending_payout(&t.lp, &t.token);
    assert!(aggregate > after_first, "the default refund adds to the same pair's total");

    let breakdown = t.contract.get_pending_refund_breakdown(&t.lp, &t.token);
    assert_eq!(breakdown.len(), 2, "two distinct reasons are both present");
    let sum: i128 = (0..breakdown.len())
        .map(|i| breakdown.get(i).unwrap().1)
        .sum();
    assert_eq!(sum, aggregate);

    let reasons: soroban_sdk::Vec<PayoutReason> = {
        let mut v = soroban_sdk::Vec::new(&t.env);
        for i in 0..breakdown.len() {
            v.push_back(breakdown.get(i).unwrap().0);
        }
        v
    };
    assert!(reasons.contains(&PayoutReason::SettlementPayout));
    assert!(reasons.contains(&PayoutReason::DefaultRefund));

    // Unfreeze and claim the whole aggregate at once -- both reason buckets
    // must clear together, since there is no partial claim.
    t.mock.set_authorized(&t.lp, &true);
    t.contract.claim_pending_payout(&t.lp, &t.token);

    assert_eq!(t.contract.get_pending_payout(&t.lp, &t.token), 0);
    let after_claim = t.contract.get_pending_refund_breakdown(&t.lp, &t.token);
    assert_eq!(after_claim.len(), 0, "every reason bucket clears on a full claim");
}

#[test]
fn the_breakdown_view_does_not_mutate_escrow_state() {
    let t = setup();
    let id = submit(&t);
    let partial = AMOUNT / 4;
    t.contract.fund_invoice(&t.lp, &id, &partial, &false);
    t.mock.set_authorized(&t.lp, &false);
    t.contract.cancel_invoice(&id);

    let before = t.contract.get_pending_payout(&t.lp, &t.token);
    let first = t.contract.get_pending_refund_breakdown(&t.lp, &t.token);
    let second = t.contract.get_pending_refund_breakdown(&t.lp, &t.token);
    let after = t.contract.get_pending_payout(&t.lp, &t.token);

    assert_eq!(first, second, "repeated reads are identical");
    assert_eq!(before, after, "the aggregate is untouched by repeated reads");
}
