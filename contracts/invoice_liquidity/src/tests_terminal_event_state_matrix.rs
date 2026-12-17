#![cfg(test)]

//! Issue #1376 — invoice events against state snapshots for every terminal
//! transition.
//!
//! #1213 already gates that each state-mutating entrypoint emits *an*
//! event; this suite is the residual scope #1376 asks for: decode every
//! field of each terminal transition's event and compare it against the
//! invoice record read back immediately after, and against the actual
//! token balance movement the transition caused. A reverted transition is
//! checked for the *absence* of any new success event and for leaving no
//! partial state change, which is the control case that would fail if the
//! event-emission guard this suite exercises ever regressed to emitting on
//! an error path.
//!
//! Covered: repayment (`mark_paid` -> `Paid`), cancellation with refund
//! (`cancel_invoice` -> `Cancelled`), expiry (`expire_invoice` ->
//! `Expired`), default with refund (`claim_default` -> `Defaulted`), and
//! dispute (`dispute_invoice` -> `Disputed`) -- the exact set #1376's own
//! "Why this matters" section names (refunds, expiry, cancellation,
//! disputes, repayment).

use super::*;
use soroban_sdk::{
    testutils::{Address as _, Events, Ledger},
    token::{Client as TokenClient, StellarAssetClient},
    xdr, Address, BytesN, Env, TryFromVal, Val,
};

const INVOICE_AMOUNT: i128 = 10_000_000;
const DISCOUNT_RATE: u32 = 300;
const DUE_DATE_OFFSET: u64 = 60 * 60 * 24 * 30;
const SETUP_TIMESTAMP: u64 = 1_700_000_000;

struct Fx {
    env: Env,
    contract: InvoiceLiquidityContractClient<'static>,
    token: TokenClient<'static>,
    admin: Address,
    freelancer: Address,
    payer: Address,
    funder: Address,
}

fn setup() -> Fx {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let usdc_id = env.register_stellar_asset_contract_v2(admin.clone());
    let usdc_addr = usdc_id.address();
    let token = TokenClient::new(&env, &usdc_addr);
    let token_admin = StellarAssetClient::new(&env, &usdc_addr);

    let freelancer = Address::generate(&env);
    let payer = Address::generate(&env);
    let funder = Address::generate(&env);

    token_admin.mint(&funder, &(INVOICE_AMOUNT * 20));
    token_admin.mint(&payer, &(INVOICE_AMOUNT * 20));

    let contract_id = env.register(InvoiceLiquidityContract, ());
    let contract = InvoiceLiquidityContractClient::new(&env, &contract_id);
    token_admin.mint(&contract.address, &(INVOICE_AMOUNT * 100));

    let eurc_id = env.register_stellar_asset_contract_v2(Address::generate(&env));
    let xlm_id = env.register_stellar_asset_contract_v2(Address::generate(&env));
    contract.initialize(&admin, &usdc_addr, &eurc_id.address(), &xlm_id.address());

    let mut ledger = env.ledger().get();
    ledger.timestamp = SETUP_TIMESTAMP;
    env.ledger().set(ledger);

    Fx {
        env,
        contract,
        token,
        admin,
        freelancer,
        payer,
        funder,
    }
}

fn submit(t: &Fx) -> u64 {
    t.contract.submit_invoice(
        &t.freelancer,
        &t.payer,
        &INVOICE_AMOUNT,
        &(t.env.ledger().timestamp() + DUE_DATE_OFFSET),
        &DISCOUNT_RATE,
        &t.token.address,
        &ReferralCode::None,
    )
}

fn reason(env: &Env, byte: u8) -> BytesN<32> {
    BytesN::from_array(env, &[byte; 32])
}

fn advance_past_due(t: &Fx, id: u64) {
    let due = u64::from(t.contract.get_invoice(&id).due_date);
    let mut ledger = t.env.ledger().get();
    ledger.timestamp = due + 10;
    t.env.ledger().set(ledger);
}

/// Scans the contract's events for the *most recent* one decodable as `T`,
/// mirroring `tests_dispute_transitions.rs`'s own `find_last_event` helper
/// (duplicated locally per this codebase's per-file convention).
fn find_last_event<T>(t: &Fx) -> Option<T>
where
    T: TryFromVal<Env, Val>,
{
    let raw = t
        .env
        .events()
        .all()
        .filter_by_contract(&t.contract.address)
        .events();
    let mut i = raw.len();
    while i > 0 {
        i -= 1;
        let ev = raw.get(i).expect("event index in range");
        let body = match &ev.body {
            xdr::ContractEventBody::V0(body) => body,
        };
        if let Ok(val) = Val::try_from_val(&t.env, &body.data) {
            if let Ok(decoded) = T::try_from_val(&t.env, &val) {
                return Some(decoded);
            }
        }
    }
    None
}

#[test]
fn repayment_event_matches_post_settlement_state_and_token_movement() {
    let t = setup();
    let id = submit(&t);
    t.contract.fund_invoice(&t.funder, &id, &INVOICE_AMOUNT, &false);
    t.env.events().all(); // drop prior events

    let admin_before = t.token.balance(&t.admin);
    let lp_before = t.token.balance(&t.funder);

    t.contract.mark_paid(&id, &INVOICE_AMOUNT);

    let event = find_last_event::<InvoicePaid>(&t).expect("InvoicePaid was emitted");
    let invoice = t.contract.get_invoice(&id);

    assert_eq!(event.invoice_id, id);
    assert_eq!(event.payer, t.payer);
    assert_eq!(event.lp, t.funder);
    assert_eq!(event.freelancer, t.freelancer);
    assert_eq!(event.token, t.token.address);
    assert_eq!(event.amount_paid, INVOICE_AMOUNT);
    assert_eq!(event.status, invoice.status, "event status matches persisted status");
    assert_eq!(invoice.status, InvoiceStatus::Paid);
    assert_eq!(event.settlement_timestamp, t.env.ledger().timestamp());

    // Actual token movement: the admin received exactly the fee, the LP
    // received exactly `lp_payout`, and the event's own derived fields
    // reconcile (lp_earned = lp_payout - amount_funded, since this
    // invoice had a single funder funding the full amount).
    let admin_delta = t.token.balance(&t.admin) - admin_before;
    let lp_delta = t.token.balance(&t.funder) - lp_before;
    assert_eq!(lp_delta, event.lp_payout, "LP's real balance delta matches the event's lp_payout");
    assert_eq!(
        event.lp_earned,
        event.lp_payout - INVOICE_AMOUNT,
        "lp_earned is lp_payout minus the originally funded amount"
    );
    assert_eq!(
        admin_delta + event.lp_payout,
        INVOICE_AMOUNT,
        "fee + LP payout together account for the entire settled amount"
    );
}

#[test]
fn a_rejected_repayment_emits_no_paid_event_and_leaves_state_untouched() {
    let t = setup();
    let id = submit(&t);
    t.contract.fund_invoice(&t.funder, &id, &INVOICE_AMOUNT, &false);
    t.contract.mark_paid(&id, &INVOICE_AMOUNT);
    let before = t.contract.get_invoice(&id);
    t.env.events().all(); // drop prior events (including the real InvoicePaid above)

    // The invoice is already Paid -- a second mark_paid is rejected.
    let result = t.contract.try_mark_paid(&id, &INVOICE_AMOUNT);
    assert_eq!(result, Err(Ok(ContractError::AlreadyPaid)));

    assert_eq!(
        find_last_event::<InvoicePaid>(&t),
        None,
        "a rejected call emits no new InvoicePaid event -- the control case for this regression"
    );
    let after = t.contract.get_invoice(&id);
    assert_eq!(before, after, "invoice state is byte-for-byte unchanged by the rejected call");
}

#[test]
fn cancellation_event_matches_post_cancel_state_and_funder_refund() {
    let t = setup();
    let id = submit(&t);
    let partial = INVOICE_AMOUNT / 4;
    t.contract.fund_invoice(&t.funder, &id, &partial, &false);
    t.env.events().all();

    let funder_before = t.token.balance(&t.funder);
    t.contract.cancel_invoice(&id);

    let event = find_last_event::<InvoiceCancelled>(&t).expect("InvoiceCancelled was emitted");
    let invoice = t.contract.get_invoice(&id);

    assert_eq!(event.invoice_id, id);
    assert_eq!(event.freelancer, t.freelancer);
    assert_eq!(event.status, invoice.status);
    assert_eq!(invoice.status, InvoiceStatus::Cancelled);

    // InvoiceCancelled carries no amount field; the real refund is verified
    // directly against the contract's own documented discount formula.
    let discount = partial * DISCOUNT_RATE as i128 / 10_000;
    let expected_refund = partial - discount;
    let funder_delta = t.token.balance(&t.funder) - funder_before;
    assert_eq!(funder_delta, expected_refund, "funder's refund matches the documented discount formula");
}

#[test]
fn a_rejected_cancellation_emits_no_cancelled_event_and_leaves_state_untouched() {
    let t = setup();
    let id = submit(&t);
    t.contract.fund_invoice(&t.funder, &id, &INVOICE_AMOUNT, &false);
    let before = t.contract.get_invoice(&id);
    t.env.events().all();

    // Funded invoices cannot be cancelled.
    let result = t.contract.try_cancel_invoice(&id);
    assert_eq!(result, Err(Ok(ContractError::AlreadyFunded)));

    assert_eq!(find_last_event::<InvoiceCancelled>(&t), None);
    let after = t.contract.get_invoice(&id);
    assert_eq!(before, after);
}

#[test]
fn expiry_event_matches_post_expiry_state() {
    let t = setup();
    let id = submit(&t);
    advance_past_due(&t, id);
    t.env.events().all();

    t.contract.expire_invoice(&id);

    let event = find_last_event::<InvoiceExpired>(&t).expect("InvoiceExpired was emitted");
    let invoice = t.contract.get_invoice(&id);

    assert_eq!(event.invoice_id, id);
    assert_eq!(event.freelancer, t.freelancer);
    assert_eq!(event.status, invoice.status);
    assert_eq!(invoice.status, InvoiceStatus::Expired);
}

#[test]
fn a_rejected_expiry_emits_no_expired_event() {
    let t = setup();
    let id = submit(&t);
    // Not yet due -- expire_invoice must reject.
    t.env.events().all();

    let result = t.contract.try_expire_invoice(&id);
    assert_eq!(result, Err(Ok(ContractError::NotYetDefaulted)));
    assert_eq!(find_last_event::<InvoiceExpired>(&t), None);
}

#[test]
fn default_event_matches_post_default_state_and_funder_refund() {
    let t = setup();
    let id = submit(&t);
    t.contract.fund_invoice(&t.funder, &id, &INVOICE_AMOUNT, &false);
    advance_past_due(&t, id);
    t.env.events().all();

    let funder_before = t.token.balance(&t.funder);
    t.contract.claim_default(&t.funder, &id);

    let event = find_last_event::<InvoiceDefaulted>(&t).expect("InvoiceDefaulted was emitted");
    let invoice = t.contract.get_invoice(&id);

    assert_eq!(event.invoice_id, id);
    assert_eq!(event.funder, t.funder);
    assert_eq!(event.freelancer, t.freelancer);
    assert_eq!(event.payer, t.payer);
    assert_eq!(event.token, t.token.address);
    assert_eq!(event.amount, invoice.amount);
    assert_eq!(event.due_date, u64::from(invoice.due_date));
    assert_eq!(event.defaulted_at, t.env.ledger().timestamp());
    assert_eq!(event.status, invoice.status);
    assert_eq!(invoice.status, InvoiceStatus::Defaulted);

    // NOTE: despite its name, `InvoiceDefaulted.discount_amount` is actually
    // populated from `claim_default`'s own `total_refunded` (the sum of
    // every funder's refund), not a discount/fee amount -- confirmed by
    // reading `claim_default`'s own event-construction call in `lib.rs`.
    // Documented here, not renamed (production change, out of scope for
    // this testing-only issue).
    let funder_delta = t.token.balance(&t.funder) - funder_before;
    assert_eq!(
        funder_delta, event.discount_amount,
        "the real refund matches the event's discount_amount field (really total_refunded)"
    );
    let expected_refund = INVOICE_AMOUNT - (INVOICE_AMOUNT * DISCOUNT_RATE as i128 / 10_000);
    assert_eq!(funder_delta, expected_refund, "matches the documented discount formula applied to the single funder's full contribution");
}

#[test]
fn a_rejected_default_emits_no_defaulted_event() {
    let t = setup();
    let id = submit(&t);
    t.contract.fund_invoice(&t.funder, &id, &INVOICE_AMOUNT, &false);
    t.env.events().all();

    // Not yet past due_date.
    let result = t.contract.try_claim_default(&t.funder, &id);
    assert_eq!(result, Err(Ok(ContractError::NotYetDefaulted)));
    assert_eq!(find_last_event::<InvoiceDefaulted>(&t), None);
}

#[test]
fn dispute_event_matches_post_dispute_state() {
    let t = setup();
    let id = submit(&t);
    t.env.events().all();

    t.contract.dispute_invoice(&id, &reason(&t.env, 0xAA));

    let event = find_last_event::<InvoiceDisputed>(&t).expect("InvoiceDisputed was emitted");
    let invoice = t.contract.get_invoice(&id);

    assert_eq!(event.invoice_id, id);
    assert_eq!(event.payer, t.payer);
    assert_eq!(event.reason_hash, reason(&t.env, 0xAA));
    assert_eq!(event.disputed_at, t.env.ledger().timestamp());
    assert_eq!(invoice.status, InvoiceStatus::Disputed);
}

#[test]
fn a_rejected_dispute_emits_no_disputed_event() {
    let t = setup();
    let id = submit(&t);
    t.contract.dispute_invoice(&id, &reason(&t.env, 0xAA));
    t.env.events().all();

    // Already disputed -- a second dispute is rejected.
    let result = t
        .contract
        .try_dispute_invoice(&id, &reason(&t.env, 0xBB));
    assert_eq!(result, Err(Ok(ContractError::AlreadyDisputed)));
    assert_eq!(find_last_event::<InvoiceDisputed>(&t), None);
}
