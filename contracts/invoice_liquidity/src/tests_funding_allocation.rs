//! Issue #1362 — funding allocation summary for each invoice.
//!
//! `get_funding_allocation` combines an invoice's own funding totals with
//! its recorded funder contributions. This suite pins: reconciliation with
//! `amount_funded`/remaining across no-contribution, partial, and fully
//! funded invoices; the lead-LP tie rule (strictly-greatest contribution,
//! first-in-list wins a tie) including an exact-tie case; order preserved
//! as recorded; and that the view never mutates funding/invoice state.
#![cfg(test)]

use super::*;
use soroban_sdk::{
    testutils::Address as _,
    token::{Client as TokenClient, StellarAssetClient},
    Address, Env,
};

const AMOUNT: i128 = 10_000_000;
const DISCOUNT_RATE: u32 = 300;
const DUE_DATE_OFFSET: u64 = 60 * 60 * 24 * 30;

struct F {
    env: Env,
    contract: InvoiceLiquidityContractClient<'static>,
    token: TokenClient<'static>,
    token_id: Address,
    freelancer: Address,
    payer: Address,
    lp_a: Address,
    lp_b: Address,
    lp_c: Address,
}

fn setup() -> F {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let usdc_id = env.register_stellar_asset_contract_v2(admin.clone());
    let usdc_addr = usdc_id.address();
    let token = TokenClient::new(&env, &usdc_addr);
    let token_admin = StellarAssetClient::new(&env, &usdc_addr);

    let freelancer = Address::generate(&env);
    let payer = Address::generate(&env);
    let lp_a = Address::generate(&env);
    let lp_b = Address::generate(&env);
    let lp_c = Address::generate(&env);

    let contract_id = env.register(InvoiceLiquidityContract, ());
    let contract = InvoiceLiquidityContractClient::new(&env, &contract_id);

    token_admin.mint(&payer, &(AMOUNT * 100));
    for lp in [&lp_a, &lp_b, &lp_c] {
        token_admin.mint(lp, &(AMOUNT * 100));
    }
    token_admin.mint(&contract.address, &(AMOUNT * 100));

    let xlm_admin = Address::generate(&env);
    let xlm_id = env.register_stellar_asset_contract_v2(xlm_admin);
    let eurc_admin = Address::generate(&env);
    let eurc_id = env.register_stellar_asset_contract_v2(eurc_admin);

    contract.initialize(&admin, &usdc_addr, &eurc_id.address(), &xlm_id.address());

    let mut info = env.ledger().get();
    info.timestamp = 1_700_000_000;
    env.ledger().set(info);

    F {
        env,
        contract,
        token,
        token_id: usdc_addr,
        freelancer,
        payer,
        lp_a,
        lp_b,
        lp_c,
    }
}

fn submit(t: &F) -> u64 {
    t.contract.submit_invoice(
        &t.freelancer,
        &t.payer,
        &AMOUNT,
        &(t.env.ledger().timestamp() + DUE_DATE_OFFSET),
        &DISCOUNT_RATE,
        &t.token_id,
        &ReferralCode::None,
    )
}

#[test]
fn unfunded_invoice_has_no_contributions_and_no_lead_lp() {
    let t = setup();
    let id = submit(&t);

    let summary = t.contract.get_funding_allocation(&id);
    assert_eq!(summary.invoice_id, id);
    assert_eq!(summary.total_funded, 0);
    assert_eq!(summary.remaining_to_fund, AMOUNT);
    assert_eq!(summary.contributions.len(), 0);
    assert_eq!(summary.lead_lp, None);
    assert!(!summary.truncated);
}

#[test]
fn partially_funded_invoice_reconciles_total_and_remaining() {
    let t = setup();
    let id = submit(&t);
    let partial = AMOUNT / 4;
    t.contract.fund_invoice(&t.lp_a, &id, &partial, &false);

    let summary = t.contract.get_funding_allocation(&id);
    assert_eq!(summary.total_funded, partial);
    assert_eq!(summary.remaining_to_fund, AMOUNT - partial);
    assert_eq!(summary.contributions.len(), 1);
    assert_eq!(summary.contributions.get(0).unwrap(), (t.lp_a.clone(), partial));
    assert_eq!(summary.lead_lp, Some(t.lp_a.clone()));
}

#[test]
fn fully_funded_invoice_by_a_single_lp_reconciles_and_names_the_lead_lp() {
    let t = setup();
    let id = submit(&t);
    t.contract.fund_invoice(&t.lp_a, &id, &AMOUNT, &false);

    let summary = t.contract.get_funding_allocation(&id);
    assert_eq!(summary.total_funded, AMOUNT);
    assert_eq!(summary.remaining_to_fund, 0);
    assert_eq!(summary.contributions.len(), 1);
    assert_eq!(summary.lead_lp, Some(t.lp_a.clone()));
}

#[test]
fn multi_funder_partial_position_preserves_join_order_and_picks_the_strict_max() {
    let t = setup();
    let id = submit(&t);

    let first = AMOUNT / 5;
    let second = AMOUNT / 2; // strictly greater than `first` -> new lead
    t.contract.fund_invoice(&t.lp_a, &id, &first, &false);
    t.contract.fund_invoice(&t.lp_b, &id, &second, &false);

    let summary = t.contract.get_funding_allocation(&id);
    assert_eq!(summary.total_funded, first + second);
    assert_eq!(summary.remaining_to_fund, AMOUNT - first - second);
    assert_eq!(summary.contributions.len(), 2);
    // Join order preserved: lp_a recorded first even though lp_b contributed more.
    assert_eq!(summary.contributions.get(0).unwrap(), (t.lp_a.clone(), first));
    assert_eq!(summary.contributions.get(1).unwrap(), (t.lp_b.clone(), second));
    assert_eq!(summary.lead_lp, Some(t.lp_b.clone()));
}

#[test]
fn equal_contributions_break_the_tie_in_favor_of_the_earlier_funder() {
    let t = setup();
    let id = submit(&t);

    let equal_share = AMOUNT / 3;
    t.contract.fund_invoice(&t.lp_a, &id, &equal_share, &false);
    t.contract.fund_invoice(&t.lp_b, &id, &equal_share, &false);
    t.contract.fund_invoice(&t.lp_c, &id, &equal_share, &false);

    let summary = t.contract.get_funding_allocation(&id);
    assert_eq!(summary.total_funded, equal_share * 3);
    assert_eq!(summary.contributions.len(), 3);
    // All three tied exactly -- the canonical rule (strict `>`, never `>=`)
    // keeps the first-recorded funder, lp_a, as lead.
    assert_eq!(summary.lead_lp, Some(t.lp_a.clone()));
}

#[test]
fn a_second_tranche_from_the_same_lp_is_summed_not_duplicated() {
    let t = setup();
    let id = submit(&t);

    let first = AMOUNT / 4;
    let second = AMOUNT / 4;
    t.contract.fund_invoice(&t.lp_a, &id, &first, &false);
    t.contract.fund_invoice(&t.lp_a, &id, &second, &false);

    let summary = t.contract.get_funding_allocation(&id);
    assert_eq!(summary.total_funded, first + second);
    assert_eq!(summary.contributions.len(), 1, "same LP's tranches merge into one entry");
    assert_eq!(
        summary.contributions.get(0).unwrap(),
        (t.lp_a.clone(), first + second)
    );
}

#[test]
fn the_view_does_not_mutate_funding_or_invoice_state() {
    let t = setup();
    let id = submit(&t);
    t.contract.fund_invoice(&t.lp_a, &id, &(AMOUNT / 2), &false);

    let before = t.contract.get_invoice(&id);
    let first = t.contract.get_funding_allocation(&id);
    let second = t.contract.get_funding_allocation(&id);
    let after = t.contract.get_invoice(&id);

    assert_eq!(first, second, "repeated reads are identical");
    assert_eq!(before, after, "the invoice itself is untouched by repeated reads");
}

#[test]
fn unknown_invoice_id_is_rejected() {
    let t = setup();
    let result = t.contract.try_get_funding_allocation(&999);
    assert_eq!(result, Err(Ok(ContractError::InvoiceNotFound)));
}
