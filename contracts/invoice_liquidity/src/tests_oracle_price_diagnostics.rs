//! Issues #1365/#1366 — verified-price provenance and per-source health.
//!
//! Both `get_verified_price_with_provenance` (#1365) and
//! `get_oracle_price_source_health` (#1366) are views over the same
//! `oracle_registry::compute_verified_price` pass `get_verified_price`
//! itself uses, so this suite cross-checks all three against each other
//! for the same inputs, in addition to each issue's own acceptance
//! criteria.
#![cfg(test)]

use super::*;
use crate::oracle_registry::{
    OracleFeedType, PriceSelectionMode, PriceSourceStatus,
};
use crate::test::setup;
use soroban_sdk::{contract, contractimpl, testutils::Address as _, Address, Env};

/// A minimal price-reporting oracle: `get_price(token)` returns whatever
/// was last set via `set_price`. Mirrors `tests_price_deviation.rs`'s
/// `MockPriceOracle` (duplicated locally, matching this codebase's
/// per-test-file convention).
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

fn deploy_price_oracle(t: &crate::test::TestEnv, price: i128) -> Address {
    let id = t.env.register_contract(None, MockPriceOracle);
    MockPriceOracleClient::new(&t.env, &id).set_price(&price);
    id
}

fn advance_past_rate_limit_cooldown(env: &Env) {
    let mut info = env.ledger().get();
    info.sequence_number += 150;
    info.timestamp += 150 * 5;
    env.ledger().set(info);
}

fn add_price_source(t: &crate::test::TestEnv, oracle: &Address) {
    t.contract.add_price_source(&OracleFeedType::Price, oracle);
    advance_past_rate_limit_cooldown(&t.env);
}

fn record_stale_health(t: &crate::test::TestEnv, feed: OracleFeedType, oracle: &Address) {
    let seq = t.env.ledger().sequence();
    t.env.as_contract(&t.contract.address, || {
        crate::oracle_registry::record_oracle_health(
            &t.env,
            feed,
            &t.token.address,
            oracle,
            seq.saturating_sub(1_000),
            10,
        );
    });
}

// ── #1365: provenance ──────────────────────────────────────────────────────

#[test]
fn provenance_matches_get_verified_price_for_a_single_source() {
    let t = setup();
    let oracle = deploy_price_oracle(&t, 999_999_999);
    add_price_source(&t, &oracle);

    let price = t
        .contract
        .get_verified_price(&OracleFeedType::Price, &t.token.address);
    let before_ledger = t.env.ledger().sequence();
    let before_ts = t.env.ledger().timestamp();
    let provenance = t
        .contract
        .get_verified_price_with_provenance(&OracleFeedType::Price, &t.token.address);

    assert_eq!(provenance.price, price, "both views agree on the price");
    assert_eq!(provenance.mode, PriceSelectionMode::DirectSingleSource);
    assert_eq!(provenance.contributing_sources.len(), 1);
    assert_eq!(provenance.contributing_sources.get(0).unwrap(), oracle);
    assert_eq!(provenance.rejected_sources.len(), 0);
    assert_eq!(
        provenance.max_deviation_bps_applied, None,
        "nothing to cross-check with a single source"
    );
    assert_eq!(provenance.observation_ledger, before_ledger);
    assert_eq!(provenance.observation_timestamp, before_ts);
}

#[test]
fn provenance_reports_direct_median_mode_with_contributing_and_rejected_sources() {
    let t = setup();
    let oracle_a = deploy_price_oracle(&t, 100);
    let oracle_b = deploy_price_oracle(&t, 102);
    let oracle_outlier = deploy_price_oracle(&t, 1_000);
    add_price_source(&t, &oracle_a);
    add_price_source(&t, &oracle_b);
    add_price_source(&t, &oracle_outlier);

    let price = t
        .contract
        .get_verified_price(&OracleFeedType::Price, &t.token.address);
    let provenance = t
        .contract
        .get_verified_price_with_provenance(&OracleFeedType::Price, &t.token.address);

    assert_eq!(provenance.price, price);
    assert_eq!(provenance.price, 101);
    assert_eq!(provenance.mode, PriceSelectionMode::DirectMedian);
    assert_eq!(provenance.contributing_sources.len(), 2);
    assert_eq!(provenance.rejected_sources.len(), 1);
    assert_eq!(provenance.rejected_sources.get(0).unwrap(), oracle_outlier);
    assert!(provenance.max_deviation_bps_applied.is_some());

    // Fallback use is explicit: a rejected source never also appears among
    // the contributing ones.
    for i in 0..provenance.contributing_sources.len() {
        assert_ne!(provenance.contributing_sources.get(i).unwrap(), oracle_outlier);
    }
}

#[test]
fn provenance_errors_match_get_verified_price_errors() {
    let t = setup();

    let result = t
        .contract
        .try_get_verified_price_with_provenance(&OracleFeedType::Price, &t.token.address);
    assert_eq!(result, Err(Ok(ContractError::NoPriceSource)));

    let oracle_a = deploy_price_oracle(&t, 100);
    let oracle_b = deploy_price_oracle(&t, 200);
    add_price_source(&t, &oracle_a);
    add_price_source(&t, &oracle_b);

    let result = t
        .contract
        .try_get_verified_price_with_provenance(&OracleFeedType::Price, &t.token.address);
    assert_eq!(result, Err(Ok(ContractError::AllPriceSourcesRejected)));
}

#[test]
fn provenance_rejects_a_tripped_circuit_the_same_way_get_verified_price_does() {
    let t = setup();
    let oracle = deploy_price_oracle(&t, 100);
    add_price_source(&t, &oracle);
    for _ in 0..crate::oracle_registry::MAX_CONSECUTIVE_STALE_QUERIES {
        record_stale_health(&t, OracleFeedType::Price, &oracle);
    }

    let result = t
        .contract
        .try_get_verified_price_with_provenance(&OracleFeedType::Price, &t.token.address);
    assert_eq!(result, Err(Ok(ContractError::OracleCircuitOpen)));
}

// ── #1366: per-source health ─────────────────────────────────────────────

#[test]
fn health_reports_each_source_status_matching_the_aggregate_result() {
    let t = setup();
    let oracle_a = deploy_price_oracle(&t, 100);
    let oracle_b = deploy_price_oracle(&t, 102);
    let oracle_outlier = deploy_price_oracle(&t, 1_000);
    add_price_source(&t, &oracle_a);
    add_price_source(&t, &oracle_b);
    add_price_source(&t, &oracle_outlier);

    let price = t
        .contract
        .get_verified_price(&OracleFeedType::Price, &t.token.address);
    let health = t
        .contract
        .get_oracle_price_source_health(&OracleFeedType::Price, &t.token.address);

    assert_eq!(health.accepted_median, Some(price));
    assert_eq!(health.sources.len(), 3);
    assert_eq!(health.median_inputs.len(), 2);

    let mut reachable = 0;
    let mut excluded = 0;
    for i in 0..health.sources.len() {
        let diag = health.sources.get(i).unwrap();
        match diag.status {
            PriceSourceStatus::Reachable => {
                reachable += 1;
                assert!(diag.reported_price.is_some());
                // Aggregate health does not hide an unavailable source or
                // imply that every source contributed: every Reachable
                // source must also be one of the explicit median inputs.
                let mut found = false;
                for j in 0..health.median_inputs.len() {
                    if health.median_inputs.get(j).unwrap() == diag.source {
                        found = true;
                    }
                }
                assert!(found, "every Reachable source is in median_inputs");
            }
            PriceSourceStatus::Excluded => {
                excluded += 1;
                assert_eq!(diag.reported_price, Some(1_000));
                assert_eq!(diag.source, oracle_outlier);
            }
            PriceSourceStatus::Stale | PriceSourceStatus::Invalid => {
                panic!("no source should be Stale/Invalid in this scenario");
            }
        }
    }
    assert_eq!(reachable, 2);
    assert_eq!(excluded, 1);
}

#[test]
fn health_marks_an_unresponsive_source_invalid_without_trapping() {
    let t = setup();
    let real_oracle = deploy_price_oracle(&t, 100);
    // Never deployed as a contract at all -- `query_price`'s
    // `try_invoke_contract` must degrade this to `None`/`Invalid`, not panic.
    let bogus_oracle = Address::generate(&t.env);
    add_price_source(&t, &real_oracle);
    add_price_source(&t, &bogus_oracle);

    let health = t
        .contract
        .get_oracle_price_source_health(&OracleFeedType::Price, &t.token.address);

    assert_eq!(health.sources.len(), 2);
    // Only one source actually responded, so `get_verified_price`'s
    // single-source (unchecked) path applies.
    assert_eq!(health.accepted_median, Some(100));
    assert_eq!(health.median_inputs.len(), 1);
    assert_eq!(health.median_inputs.get(0).unwrap(), real_oracle);

    let mut saw_invalid = false;
    for i in 0..health.sources.len() {
        let diag = health.sources.get(i).unwrap();
        if diag.source == bogus_oracle {
            assert_eq!(diag.status, PriceSourceStatus::Invalid);
            assert_eq!(diag.reported_price, None);
            saw_invalid = true;
        }
    }
    assert!(saw_invalid);
}

#[test]
fn health_marks_every_source_stale_when_the_feed_circuit_is_open() {
    let t = setup();
    let oracle = deploy_price_oracle(&t, 100);
    add_price_source(&t, &oracle);
    for _ in 0..crate::oracle_registry::MAX_CONSECUTIVE_STALE_QUERIES {
        record_stale_health(&t, OracleFeedType::Price, &oracle);
    }
    assert!(t
        .contract
        .is_oracle_circuit_tripped(&OracleFeedType::Price, &t.token.address));

    let health = t
        .contract
        .get_oracle_price_source_health(&OracleFeedType::Price, &t.token.address);

    assert_eq!(health.accepted_median, None, "no price is accepted while the circuit is open");
    assert_eq!(health.median_inputs.len(), 0);
    assert_eq!(health.sources.len(), 1);
    assert_eq!(health.sources.get(0).unwrap().status, PriceSourceStatus::Stale);
    assert_eq!(health.sources.get(0).unwrap().reported_price, None);
}

#[test]
fn health_returns_an_explicit_empty_result_for_an_unregistered_feed() {
    let t = setup();
    let health = t
        .contract
        .get_oracle_price_source_health(&OracleFeedType::Price, &t.token.address);

    assert_eq!(health.sources.len(), 0);
    assert_eq!(health.accepted_median, None);
    assert_eq!(health.median_inputs.len(), 0);
}

#[test]
fn health_view_does_not_mutate_price_or_source_configuration() {
    let t = setup();
    let oracle_a = deploy_price_oracle(&t, 100);
    let oracle_b = deploy_price_oracle(&t, 102);
    add_price_source(&t, &oracle_a);
    add_price_source(&t, &oracle_b);

    let sources_before = t.contract.get_price_sources(&OracleFeedType::Price);
    let first = t
        .contract
        .get_oracle_price_source_health(&OracleFeedType::Price, &t.token.address);
    let second = t
        .contract
        .get_oracle_price_source_health(&OracleFeedType::Price, &t.token.address);
    let sources_after = t.contract.get_price_sources(&OracleFeedType::Price);

    assert_eq!(first, second, "repeated reads are identical");
    assert_eq!(sources_before, sources_after, "source configuration is untouched");
}
