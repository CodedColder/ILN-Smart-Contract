//! Issue #1367 — differential test for direct vs TWAP-aware invoice price
//! selection.
//!
//! `get_verified_price` (the "direct" path) and `get_twap_aware_price` (the
//! "TWAP-aware" path) share the same health gate and spot-median logic but
//! diverge in exactly one documented way: when TWAP is enabled but too few
//! in-window samples exist, `get_verified_price` silently falls back to the
//! spot median while `get_twap_aware_price` returns
//! `InsufficientTwapObservations` (see `tests_oracle_registry.rs`'s #1193
//! suite for the individual cases). This suite builds a small, independent
//! reference model of that selection logic and checks it against both real
//! functions — for the exact selected price *and* the exact rejection
//! reason, not just success/failure — across the state combinations named
//! in the issue: stale/missing direct sources, unavailable TWAP, deviation
//! at and around the configured threshold, and circuit open/closed. It also
//! checks the model's prediction that none of this affects a real
//! `fund_invoice` attempt, since funding's own oracle gate is keyed to
//! `OracleFeedType::Identity`, never `Price`.
#![cfg(test)]

use super::*;
use crate::errors::ContractError;
use crate::oracle_registry::{self, OracleFeedType};
use crate::test::{setup, TestEnv};
use soroban_sdk::{
    contract, contractimpl,
    testutils::{Address as _, Ledger as _},
    Address, Env,
};
// `super::*` brings in lib.rs's `soroban_sdk::Vec` — shadow it back to
// `std::vec::Vec` for the plain reference-model math below (mirrors
// tests_event_topics.rs's own fix for the same shadowing).
use std::vec::Vec;

// Duplicated locally per this crate's per-test-file mock convention
// (mirrors tests_oracle_price_diagnostics.rs's MockPriceOracle).
#[contract]
struct MockPriceOracle;

#[contractimpl]
impl MockPriceOracle {
    pub fn set_price(env: Env, price: i128) {
        env.storage()
            .instance()
            .set(&soroban_sdk::symbol_short!("price"), &price);
    }

    pub fn get_price(env: Env, _token: Address) -> i128 {
        env.storage()
            .instance()
            .get(&soroban_sdk::symbol_short!("price"))
            .unwrap_or(0)
    }
}

fn deploy_price_oracle(t: &TestEnv, price: i128) -> Address {
    let id = t.env.register_contract(None, MockPriceOracle);
    MockPriceOracleClient::new(&t.env, &id).set_price(&price);
    id
}

fn add_price_source(t: &TestEnv, oracle: &Address) {
    t.contract.add_price_source(&OracleFeedType::Price, oracle);
    // add_price_source is rate-limited; keep each call independent.
    let mut info = t.env.ledger().get();
    info.sequence_number += 150;
    info.timestamp += 150 * 5;
    t.env.ledger().set(info);
}

/// A single stale health snapshot for (Price, token) — below the trip
/// threshold, so the circuit stays closed. Calls `record_oracle_health`
/// directly (the storage-level primitive, not `check_oracle_health`'s
/// cross-contract query) so no oracle contract needs to actually respond.
fn record_one_stale_observation(t: &TestEnv) {
    let stale_ts = t.env.ledger().sequence().saturating_sub(1_000);
    let fake_oracle = Address::generate(&t.env);
    t.env.as_contract(&t.contract.address, || {
        oracle_registry::record_oracle_health(
            &t.env,
            OracleFeedType::Price,
            &t.token.address,
            &fake_oracle,
            stale_ts,
            10,
        );
    });
}

/// Trips the (Price, token) circuit breaker via
/// `MAX_CONSECUTIVE_STALE_QUERIES` consecutive stale observations from the
/// same oracle address, mirroring
/// `tests_oracle_registry.rs::test_circuit_trips_after_max_consecutive_stale_queries`
/// but via the direct storage primitive instead of `check_oracle_health`.
fn trip_price_circuit(t: &TestEnv) {
    let stale_ts = t.env.ledger().sequence().saturating_sub(1_000);
    let fake_oracle = Address::generate(&t.env);
    t.env.as_contract(&t.contract.address, || {
        for _ in 0..oracle_registry::MAX_CONSECUTIVE_STALE_QUERIES {
            oracle_registry::record_oracle_health(
                &t.env,
                OracleFeedType::Price,
                &t.token.address,
                &fake_oracle,
                stale_ts,
                10,
            );
        }
    });
}

/// Enables TWAP for the `Price` feed and records two samples 1800s apart
/// (900 ledgers at `LEDGER_SECONDS`), matching the exact pattern used by
/// `tests_oracle_registry.rs`'s #1193 suite: the trapezoidal average of
/// `price_a` and `price_b` over their shared window is `(price_a +
/// price_b) / 2` when the window fully contains both samples.
fn enable_twap_with_two_samples(t: &TestEnv, price_a: i128, price_b: i128) -> i128 {
    t.contract.set_twap_enabled(&OracleFeedType::Price, &true);
    t.contract
        .record_twap_sample(&OracleFeedType::Price, &t.token.address, &price_a);
    let mut info = t.env.ledger().get();
    info.timestamp += 1800;
    t.env.ledger().set(info);
    t.contract
        .record_twap_sample(&OracleFeedType::Price, &t.token.address, &price_b);
    (price_a + price_b) / 2
}

// ─── Reference model ─────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Prediction {
    Price(i128),
    Error(ContractError),
}

fn median_of(values: &[i128]) -> i128 {
    let mut sorted = values.to_vec();
    sorted.sort();
    let len = sorted.len();
    if len % 2 == 1 {
        sorted[len / 2]
    } else {
        (sorted[len / 2 - 1] + sorted[len / 2]) / 2
    }
}

fn deviation_bps(price: i128, reference: i128) -> u32 {
    if reference == 0 {
        return if price == 0 { 0 } else { u32::MAX };
    }
    let diff = (price - reference).abs();
    let bps = diff.saturating_mul(10_000) / reference.abs();
    bps.clamp(0, u32::MAX as i128) as u32
}

/// Reference model for `oracle_registry::compute_verified_price`'s spot
/// (non-TWAP) stage: zero sources rejects outright, one source is trusted
/// unchecked, two-or-more cross-check against the median of all queried
/// prices and exclude any source deviating past `max_deviation_bps` —
/// rejecting everything if nothing survives.
fn predict_spot_median(spot_prices: &[i128], max_deviation_bps: u32) -> Prediction {
    if spot_prices.is_empty() {
        return Prediction::Error(ContractError::NoPriceSource);
    }
    if spot_prices.len() == 1 {
        return Prediction::Price(spot_prices[0]);
    }
    let overall_median = median_of(spot_prices);
    let survivors: Vec<i128> = spot_prices
        .iter()
        .copied()
        .filter(|&p| deviation_bps(p, overall_median) <= max_deviation_bps)
        .collect();
    if survivors.is_empty() {
        return Prediction::Error(ContractError::AllPriceSourcesRejected);
    }
    Prediction::Price(median_of(&survivors))
}

/// Reference model for the "direct" path (`get_verified_price`): health
/// gate first (circuit open, then stale snapshot), then TWAP when enabled
/// *and* available, else the spot median — silently, since an
/// enabled-but-unavailable TWAP falls through to spot rather than erroring.
fn predict_direct(
    circuit_open: bool,
    health_stale: bool,
    twap_enabled: bool,
    twap_avg: Option<i128>,
    spot_prices: &[i128],
    max_deviation_bps: u32,
) -> Prediction {
    if circuit_open {
        return Prediction::Error(ContractError::OracleCircuitOpen);
    }
    if health_stale {
        return Prediction::Error(ContractError::OracleDataStale);
    }
    if twap_enabled {
        if let Some(avg) = twap_avg {
            return Prediction::Price(avg);
        }
    }
    predict_spot_median(spot_prices, max_deviation_bps)
}

/// Reference model for the "TWAP-aware" path (`get_twap_aware_price`):
/// identical health gate, but TWAP enabled + unavailable is a strict
/// `InsufficientTwapObservations` error rather than falling back to spot.
fn predict_twap_aware(
    circuit_open: bool,
    health_stale: bool,
    twap_enabled: bool,
    twap_avg: Option<i128>,
    spot_prices: &[i128],
    max_deviation_bps: u32,
) -> Prediction {
    if circuit_open {
        return Prediction::Error(ContractError::OracleCircuitOpen);
    }
    if health_stale {
        return Prediction::Error(ContractError::OracleDataStale);
    }
    if twap_enabled {
        return match twap_avg {
            Some(avg) => Prediction::Price(avg),
            None => Prediction::Error(ContractError::InsufficientTwapObservations),
        };
    }
    predict_spot_median(spot_prices, max_deviation_bps)
}

fn real_direct(t: &TestEnv) -> Prediction {
    match t
        .contract
        .try_get_verified_price(&OracleFeedType::Price, &t.token.address)
    {
        Ok(Ok(price)) => Prediction::Price(price),
        Ok(Err(e)) => Prediction::Error(e),
        Err(Ok(e)) => Prediction::Error(e),
        Err(Err(_)) => panic!("unexpected non-contract error"),
    }
}

fn real_twap_aware(t: &TestEnv) -> Prediction {
    let result = t.env.as_contract(&t.contract.address, || {
        oracle_registry::get_twap_aware_price(
            t.env.clone(),
            OracleFeedType::Price,
            t.token.address.clone(),
        )
    });
    match result {
        Ok(price) => Prediction::Price(price),
        Err(e) => Prediction::Error(e),
    }
}

/// Asserts the model predicts the same outcome for both the direct and
/// TWAP-aware real functions, built from identical input state (same
/// token, same circuit/health/TWAP/spot-source configuration) — the AC's
/// "direct and TWAP-aware paths receive identical input state" requirement.
fn assert_matches_both(
    t: &TestEnv,
    circuit_open: bool,
    health_stale: bool,
    twap_enabled: bool,
    twap_avg: Option<i128>,
    spot_prices: &[i128],
    max_deviation_bps: u32,
    case: &str,
) {
    let expected_direct = predict_direct(
        circuit_open,
        health_stale,
        twap_enabled,
        twap_avg,
        spot_prices,
        max_deviation_bps,
    );
    let expected_twap_aware = predict_twap_aware(
        circuit_open,
        health_stale,
        twap_enabled,
        twap_avg,
        spot_prices,
        max_deviation_bps,
    );
    assert_eq!(
        real_direct(t),
        expected_direct,
        "[{case}] get_verified_price diverged from the model"
    );
    assert_eq!(
        real_twap_aware(t),
        expected_twap_aware,
        "[{case}] get_twap_aware_price diverged from the model"
    );
}

const DEFAULT_MAX_DEVIATION_BPS: u32 = oracle_registry::DEFAULT_MAX_PRICE_DEVIATION_BPS;

// ─── Cases ───────────────────────────────────────────────────────────────

#[test]
fn case_no_sources_twap_disabled_is_rejected_on_both_paths() {
    let t = setup();
    assert_matches_both(&t, false, false, false, None, &[], DEFAULT_MAX_DEVIATION_BPS, "no sources");
}

#[test]
fn case_single_source_is_trusted_unchecked_on_both_paths() {
    let t = setup();
    let oracle = deploy_price_oracle(&t, 10_000);
    add_price_source(&t, &oracle);
    assert_matches_both(
        &t,
        false,
        false,
        false,
        None,
        &[10_000],
        DEFAULT_MAX_DEVIATION_BPS,
        "single source",
    );
}

#[test]
fn case_two_sources_exactly_at_deviation_threshold_both_survive() {
    let t = setup();
    // Average is exactly 10_000; each source deviates by exactly 500 bps
    // from it (9_500 and 10_500) — the threshold check is `dev >
    // max_deviation`, so a dev *equal* to the threshold survives.
    let oracle_a = deploy_price_oracle(&t, 9_500);
    let oracle_b = deploy_price_oracle(&t, 10_500);
    add_price_source(&t, &oracle_a);
    add_price_source(&t, &oracle_b);
    assert_matches_both(
        &t,
        false,
        false,
        false,
        None,
        &[9_500, 10_500],
        DEFAULT_MAX_DEVIATION_BPS,
        "exactly at threshold (survives)",
    );
}

#[test]
fn case_outlier_excluded_just_past_deviation_threshold() {
    let t = setup();
    // Median of {100, 102, 1_000} is 102; the outlier deviates ~87.3% —
    // far past the 500 bps (5%) threshold and excluded, surviving median
    // becomes the median of {100, 102} = 101.
    let oracle_a = deploy_price_oracle(&t, 100);
    let oracle_b = deploy_price_oracle(&t, 102);
    let oracle_outlier = deploy_price_oracle(&t, 1_000);
    add_price_source(&t, &oracle_a);
    add_price_source(&t, &oracle_b);
    add_price_source(&t, &oracle_outlier);
    assert_matches_both(
        &t,
        false,
        false,
        false,
        None,
        &[100, 102, 1_000],
        DEFAULT_MAX_DEVIATION_BPS,
        "outlier excluded",
    );
}

#[test]
fn case_two_sources_just_past_deviation_threshold_rejects_both() {
    let t = setup();
    // One unit past the threshold case above (9_499 / 10_501, each 501 bps
    // from their 10_000 average). Degenerate two-source case: both deviate
    // equally from their own average, so past-threshold disagreement
    // rejects both rather than picking one (documented in
    // oracle_registry.rs's module header) — a materially different
    // outcome (full rejection) from the threshold-inclusive case above
    // (a returned price), one bps apart.
    let oracle_a = deploy_price_oracle(&t, 9_499);
    let oracle_b = deploy_price_oracle(&t, 10_501);
    add_price_source(&t, &oracle_a);
    add_price_source(&t, &oracle_b);
    assert_matches_both(
        &t,
        false,
        false,
        false,
        None,
        &[9_499, 10_501],
        DEFAULT_MAX_DEVIATION_BPS,
        "just past threshold (rejects both)",
    );
}

#[test]
fn case_stale_direct_source_health_snapshot_rejects_both() {
    let t = setup();
    let oracle = deploy_price_oracle(&t, 10_000);
    add_price_source(&t, &oracle);
    record_one_stale_observation(&t);
    assert_matches_both(
        &t,
        false,
        true,
        false,
        None,
        &[10_000],
        DEFAULT_MAX_DEVIATION_BPS,
        "stale health snapshot",
    );
}

#[test]
fn case_circuit_open_rejects_both_even_with_live_sources_and_twap() {
    let t = setup();
    let oracle = deploy_price_oracle(&t, 10_000);
    add_price_source(&t, &oracle);
    let twap_avg = enable_twap_with_two_samples(&t, 20_000, 21_000);
    trip_price_circuit(&t);
    assert_matches_both(
        &t,
        true,
        false,
        true,
        Some(twap_avg),
        &[10_000],
        DEFAULT_MAX_DEVIATION_BPS,
        "circuit open",
    );
}

#[test]
fn case_twap_enabled_and_available_wins_over_spot_on_both_paths() {
    let t = setup();
    let oracle = deploy_price_oracle(&t, 10_000);
    add_price_source(&t, &oracle);
    let twap_avg = enable_twap_with_two_samples(&t, 20_000, 21_000);
    assert_matches_both(
        &t,
        false,
        false,
        true,
        Some(twap_avg),
        &[10_000],
        DEFAULT_MAX_DEVIATION_BPS,
        "twap available",
    );
}

/// The one documented divergence point: TWAP enabled but unavailable
/// (insufficient in-window samples). `get_verified_price` falls back to
/// the spot median; `get_twap_aware_price` errors outright. The model
/// predicts both distinct outcomes for the *same* input state.
#[test]
fn case_twap_enabled_unavailable_diverges_between_direct_and_twap_aware() {
    let t = setup();
    let oracle = deploy_price_oracle(&t, 10_000);
    add_price_source(&t, &oracle);
    t.contract.set_twap_enabled(&OracleFeedType::Price, &true);
    // No samples recorded: get_twap_price reads None.
    assert_eq!(
        t.contract
            .get_twap_price(&OracleFeedType::Price, &t.token.address),
        None
    );

    let expected_direct = predict_direct(false, false, true, None, &[10_000], DEFAULT_MAX_DEVIATION_BPS);
    let expected_twap_aware =
        predict_twap_aware(false, false, true, None, &[10_000], DEFAULT_MAX_DEVIATION_BPS);

    assert_eq!(expected_direct, Prediction::Price(10_000));
    assert_eq!(
        expected_twap_aware,
        Prediction::Error(ContractError::InsufficientTwapObservations)
    );
    assert_eq!(real_direct(&t), expected_direct);
    assert_eq!(real_twap_aware(&t), expected_twap_aware);
}

/// The model also predicts that none of the above affects a real funding
/// attempt: `fund_invoice`'s oracle gate is keyed to `OracleFeedType::
/// Identity`, never `Price`, so a tripped Price circuit must not block it.
#[test]
fn case_tripped_price_circuit_does_not_block_a_real_funding_attempt() {
    let t = setup();
    trip_price_circuit(&t);
    assert_eq!(
        real_direct(&t),
        Prediction::Error(ContractError::OracleCircuitOpen),
        "sanity: the Price feed really is rejected"
    );

    let now = t.env.ledger().timestamp();
    let invoice_id = t.contract.submit_invoice(
        &t.freelancer,
        &t.payer,
        &1_000_000_000,
        &(now + 60 * 60 * 24 * 30),
        &300,
        &t.token.address,
        &ReferralCode::None,
    );

    // require_oracle_verification = false: isolates the claim under test
    // (Price-feed circuit state) from Identity-feed verification entirely.
    let funded = t
        .contract
        .try_fund_invoice(&t.funder, &invoice_id, &1_000_000_000, &false);
    assert_eq!(
        funded,
        Ok(Ok(())),
        "a tripped Price-feed circuit must not block funding, which never \
         consults OracleFeedType::Price"
    );
}
