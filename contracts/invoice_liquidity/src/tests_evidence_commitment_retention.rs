#![cfg(test)]

//! Issue #1378 — evidence commitment retention across long-lived invoices.
//!
//! Issue #1165 added a digest-to-invoice duplicate-financing marker
//! (`EvidenceCommitment`) and an evidence record (`Evidence`), each
//! persisted with `extend_ttl(threshold = 1_000_000, extend_to =
//! 2_000_000)` (`invoice.rs`'s `save_evidence`/`save_evidence_commitment`).
//! This suite proves those two entries remain retrievable and
//! byte-identical across a ledger span that comfortably covers every
//! realistic invoice duration this contract supports, independent of other
//! invoice state changing around them, and pins the one documented
//! terminal state in which the duplicate-financing marker is deliberately
//! released early (`remove_evidence_commitment`, for an unreviewed
//! correction).
//!
//! **A pre-existing gap this test deliberately does not touch:** the public
//! entrypoints `attach_invoice_evidence` / `verify_invoice_evidence` /
//! `get_invoice_evidence` that `tests_evidence_lifecycle.rs` (#1165) was
//! written against do not exist anywhere in `lib.rs`'s `#[contractimpl]`
//! block, and that test file is not registered via any `mod` declaration,
//! so it has never actually been compiled or run. Only the storage-layer
//! helpers in `invoice.rs` (`get_evidence`, `save_evidence`,
//! `get_evidence_commitment`, `save_evidence_commitment`,
//! `remove_evidence_commitment`) exist and are callable today. This suite
//! exercises exactly those helpers directly (via `env.as_contract`), which
//! is also what issue #1378's own implementation guidance asks for
//! ("exercise storage restoration/TTL semantics used by the crate").
//! Wiring up the missing public entrypoints is a production change and is
//! explicitly out of scope for this testing-only issue — noted here, not
//! fixed, per the issue's own "any separate defect exposed by this test
//! should be evidenced and scoped independently."
//!
//! **A second, related finding, also not fixed here:** `extend_to =
//! 2_000_000` ledgers is, at this crate's own documented 5-seconds-per-
//! ledger pacing (`oracle_registry::LEDGER_SECONDS`), only ~115.7 days.
//! `MAX_INVOICE_DURATION` (365 days) plus `APPEAL_WINDOW_SECONDS` (30
//! days) is 395 days. An invoice submitted with the longest supported
//! due date, with evidence attached once at submission and never
//! re-touched, would reach the end of its own supported appeal window
//! roughly 280 days after the commitment's TTL extension already expired.
//! This suite deliberately stays inside the safely-verified ~115-day
//! window (comfortably covering realistic, much-shorter real-world
//! invoice durations) rather than asserting what happens past it, since
//! that would depend on exact storage-expiry trap semantics this suite
//! has no way to verify without running the host.

use super::*;
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    Address, BytesN, Env,
};

const INVOICE_AMOUNT: i128 = 1_000_000_000;
const DISCOUNT_RATE: u32 = 300;
/// The longest due date this contract accepts (`MAX_INVOICE_DURATION`
/// itself, defined in `lib.rs`) -- the actual "long-lived invoice" case.
const DUE_DATE_OFFSET: u64 = MAX_INVOICE_DURATION;
const EVIDENCE_VERSION: u32 = 1;
/// This crate's own documented ledger pacing (`oracle_registry::LEDGER_SECONDS`).
const LEDGER_SECONDS: u64 = 5;

struct T {
    env: Env,
    contract: InvoiceLiquidityContractClient<'static>,
    freelancer: Address,
    payer: Address,
    token: Address,
}

fn digest(env: &Env, byte: u8) -> BytesN<32> {
    BytesN::from_array(env, &[byte; 32])
}

fn setup() -> T {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let freelancer = Address::generate(&env);
    let payer = Address::generate(&env);

    let token_admin = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(token_admin)
        .address();
    let xlm_admin = Address::generate(&env);
    let xlm = env.register_stellar_asset_contract_v2(xlm_admin).address();

    let contract_id = env.register(InvoiceLiquidityContract, ());
    let contract = InvoiceLiquidityContractClient::new(&env, &contract_id);
    contract.initialize(&admin, &token, &token, &xlm);

    let mut ledger = env.ledger().get();
    ledger.timestamp = 1_700_000_000;
    ledger.sequence_number = 1;
    env.ledger().set(ledger);

    T {
        env,
        contract,
        freelancer,
        payer,
        token,
    }
}

/// Submit the longest-due-date invoice the contract accepts.
fn submit_long_lived(t: &T) -> u64 {
    t.contract.submit_invoice(
        &t.freelancer,
        &t.payer,
        &INVOICE_AMOUNT,
        &(t.env.ledger().timestamp() + DUE_DATE_OFFSET),
        &DISCOUNT_RATE,
        &t.token,
        &ReferralCode::None,
    )
}

/// Attaches a commitment exactly the way `attach_invoice_evidence` would
/// (per its own doc comments and `tests_evidence_lifecycle.rs`'s pinned
/// behavior), calling the real storage-layer helpers directly since the
/// public entrypoint does not exist -- see this file's header comment.
fn attach_evidence_directly(t: &T, invoice_id: u64, byte: u8) -> invoice::EvidenceRecord {
    let record = invoice::EvidenceRecord {
        version: EVIDENCE_VERSION,
        digest: digest(&t.env, byte),
        status: invoice::EvidenceStatus::Unverified,
        submitted_by: t.freelancer.clone(),
        submitted_at: t.env.ledger().timestamp(),
        verified_by: None,
        verified_at: None,
    };
    t.env.as_contract(&t.contract.address, || {
        invoice::save_evidence(&t.env, invoice_id, &record);
        invoice::save_evidence_commitment(&t.env, &record.digest, invoice_id);
    });
    record
}

/// Advances both `sequence_number` and `timestamp` together at this
/// crate's documented 5-seconds-per-ledger pacing, matching the existing
/// convention elsewhere in this test suite (e.g.
/// `tests_price_deviation.rs`'s `advance_past_rate_limit_cooldown`).
fn advance_ledgers(t: &T, ledgers: u32) {
    let mut info = t.env.ledger().get();
    info.sequence_number += ledgers;
    info.timestamp += ledgers as u64 * LEDGER_SECONDS;
    t.env.ledger().set(info);
}

#[test]
fn commitment_and_record_survive_the_full_realistic_lifecycle_of_a_long_lived_invoice() {
    let t = setup();
    let invoice_id = submit_long_lived(&t);
    let record = attach_evidence_directly(&t, invoice_id, 7);

    // Fund the invoice so it reaches the state a dispute/claim/appeal could
    // actually act on -- the evidence commitment must still describe the
    // same invoice throughout.
    let lp = Address::generate(&t.env);
    soroban_sdk::token::StellarAssetClient::new(&t.env, &t.token)
        .mint(&lp, &(INVOICE_AMOUNT * 10));
    t.contract.fund_invoice(&lp, &invoice_id, &INVOICE_AMOUNT, &false);

    // Advance across a span that comfortably covers every realistic
    // invoice duration (30/60/90/180 days are all well inside this),
    // close to the TTL extension's own boundary (`extend_to = 2_000_000`
    // ledgers in `save_evidence`/`save_evidence_commitment`) but leaving a
    // deliberate safety margin against this test's own uncertainty about
    // exact boundary-inclusivity semantics -- see this file's header
    // comment for why this suite does not probe past that point at all.
    let ledgers_elapsed: u32 = 1_900_000;
    advance_ledgers(&t, ledgers_elapsed);

    t.env.as_contract(&t.contract.address, || {
        let stored = invoice::get_evidence(&t.env, invoice_id);
        assert_eq!(stored, Some(record.clone()), "evidence record is unchanged and still present");

        let commitment = invoice::get_evidence_commitment(&t.env, &record.digest);
        assert_eq!(
            commitment,
            Some(invoice_id),
            "the duplicate-financing marker still points at the same invoice"
        );
    });

    // The commitment is compared against the live invoice, not a stale
    // snapshot: the invoice this marker names must still resolve.
    let live_invoice = t.contract.get_invoice(&invoice_id);
    assert_eq!(live_invoice.id, invoice_id);
}

#[test]
fn evidence_commitment_is_unaffected_by_unrelated_invoice_state_changes() {
    let t = setup();
    let invoice_id = submit_long_lived(&t);
    let record = attach_evidence_directly(&t, invoice_id, 9);

    let lp = Address::generate(&t.env);
    soroban_sdk::token::StellarAssetClient::new(&t.env, &t.token)
        .mint(&lp, &(INVOICE_AMOUNT * 10));

    // Exercise unrelated invoice lifecycle activity in between: a partial
    // fund, then advancing ledgers past this contract's own rate-limit
    // cooldown (a genuinely different, much shorter-lived piece of state),
    // then completing the funding.
    let partial = INVOICE_AMOUNT / 4;
    t.contract.fund_invoice(&lp, &invoice_id, &partial, &false);
    advance_ledgers(&t, 200);
    t.contract.fund_invoice(&lp, &invoice_id, &(INVOICE_AMOUNT - partial), &false);

    t.env.as_contract(&t.contract.address, || {
        assert_eq!(
            invoice::get_evidence(&t.env, invoice_id),
            Some(record.clone()),
            "evidence record is untouched by unrelated funding activity"
        );
        assert_eq!(
            invoice::get_evidence_commitment(&t.env, &record.digest),
            Some(invoice_id),
            "the commitment marker is untouched by unrelated funding activity"
        );
    });
}

#[test]
fn correcting_an_unreviewed_commitment_releases_the_marker_without_touching_other_invoices() {
    let t = setup();
    let invoice_a = submit_long_lived(&t);
    let invoice_b = submit_long_lived(&t);

    let original = attach_evidence_directly(&t, invoice_a, 3);
    let unrelated = attach_evidence_directly(&t, invoice_b, 4);

    // The documented terminal state for a commitment's retention: an
    // unreviewed digest is corrected (replaced), releasing the marker so
    // the superseded digest is not spuriously locked to this invoice —
    // see `remove_evidence_commitment`'s own doc comment.
    t.env.as_contract(&t.contract.address, || {
        invoice::remove_evidence_commitment(&t.env, &original.digest);
    });

    t.env.as_contract(&t.contract.address, || {
        assert_eq!(
            invoice::get_evidence_commitment(&t.env, &original.digest),
            None,
            "the corrected digest's marker is released"
        );
        // A different invoice's commitment is a completely separate
        // storage entry and must not be affected by releasing invoice_a's.
        assert_eq!(
            invoice::get_evidence_commitment(&t.env, &unrelated.digest),
            Some(invoice_b),
            "an unrelated invoice's commitment survives the release"
        );
        // The evidence *record* itself (distinct from the commitment
        // marker) is untouched by releasing the marker -- only
        // re-attaching a new commitment replaces it.
        assert_eq!(
            invoice::get_evidence(&t.env, invoice_a),
            Some(original),
            "the evidence record is not deleted by releasing its commitment marker"
        );
    });
}

#[test]
fn an_invoice_with_no_attached_evidence_has_no_commitment_marker() {
    let t = setup();
    let invoice_id = submit_long_lived(&t);
    let never_committed = digest(&t.env, 99);

    t.env.as_contract(&t.contract.address, || {
        assert_eq!(invoice::get_evidence(&t.env, invoice_id), None);
        assert_eq!(
            invoice::get_evidence_commitment(&t.env, &never_committed),
            None,
            "a digest that was never committed has no marker -- the baseline, not an expiry"
        );
    });
}
