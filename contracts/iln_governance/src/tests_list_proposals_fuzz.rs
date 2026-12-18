#![cfg(test)]

//! Issue #1375 — fuzz governance list filters with extreme proposal
//! identifiers.
//!
//! `list_proposals`'s own page/cursor arithmetic (`lib.rs:3021`-ish, see
//! its body) is: `count == 0 || page_size == 0` -> empty; `page_size`
//! clamped to 20; `cursor` of `0`/`1` -> empty; otherwise `(cursor -
//! 1).min(count)` as the descending scan's start id. This suite pins that
//! behavior against a pure reference re-implementation of the same logic,
//! fuzzing `cursor`/`page_size`/`status` over extreme values (zero, `u64`/
//! `u32` maxima, values at and around the real proposal count) against a
//! fixed, known proposal set with mixed statuses.

use super::*;
use proptest::prelude::*;
use soroban_sdk::{
    contract, contractimpl, testutils::Address as _, token::StellarAssetClient, Address, BytesN,
    Env, Vec,
};

/// Minimal stand-in for the real ILN/distribution contracts `initialize`
/// requires an address for, duplicated locally from `test.rs`'s own
/// `MockIln` (per this crate's per-file test-fixture convention — it is
/// not `pub`, so a sibling test module cannot reuse it directly).
#[contract]
pub struct MockIln;

#[contractimpl]
impl MockIln {
    pub fn update_fee_rate(_env: Env, _rate: u32) {}
}

struct Fx {
    env: Env,
    contract: GovContractClient<'static>,
    proposer: Address,
}

fn setup() -> Fx {
    let env = Env::default();
    env.mock_all_auths();

    let token_admin = Address::generate(&env);
    let token_id = env.register_stellar_asset_contract_v2(token_admin);
    let token_addr = token_id.address();
    let gov_token_admin = StellarAssetClient::new(&env, &token_addr);

    let proposer = Address::generate(&env);
    let admin = Address::generate(&env);
    gov_token_admin.mint(&proposer, &1_000);

    let iln_contract = env.register_contract(None, MockIln);
    let dist_contract = env.register_contract(None, MockIln);

    let contract_id = env.register_contract(None, GovContract);
    let contract = GovContractClient::new(&env, &contract_id);

    let rep_contract_id = env.register_contract(None, reputation_bonus::ReputationBonusContract);
    let rep_contract =
        reputation_bonus::ReputationBonusContractClient::new(&env, &rep_contract_id);
    rep_contract.init(&contract_id);
    rep_contract.set_config(&reputation_bonus::config::Config {
        high_rep_threshold: 70,
        bonus_bps: 100,
        min_discount_rate_bps: 50,
    });

    contract.initialize(
        &iln_contract,
        &dist_contract,
        &rep_contract_id,
        &token_addr,
        &admin,
        &10_000,
    );

    let mut ledger = env.ledger().get();
    ledger.timestamp = 1_700_000_000;
    env.ledger().set(ledger);

    Fx {
        env,
        contract,
        proposer,
    }
}

fn dummy_hash(env: &Env, byte: u8) -> BytesN<32> {
    BytesN::from_array(env, &[byte; 32])
}

/// Creates `count` proposals (ids `1..=count`), vetoing every third one so
/// the fixture has a genuine mix of statuses rather than only `Active`.
/// Vetoing requires a 1-of-1 veto multisig configured with `admin` -- the
/// same minimal setup `test.rs`'s own `setup_veto_multisig` uses.
fn populate(t: &Fx, count: u32) -> std::vec::Vec<ProposalStatus> {
    let admin = Address::generate(&t.env);
    let signers = soroban_sdk::vec![&t.env, admin.clone()];
    t.contract.configure_veto_multisig(&signers, &1);

    let mut statuses = std::vec::Vec::new();
    for i in 0..count {
        let id = t.contract.create_proposal(
            &t.proposer,
            &ProposalAction::UpdateFeeRate(100 + i),
            &dummy_hash(&t.env, (i % 250) as u8),
            &0i128,
        );
        assert_eq!(id, (i + 1) as u64, "proposal ids are allocated sequentially from 1");

        if i % 3 == 2 {
            t.contract.veto_proposal(&admin, &id, &dummy_hash(&t.env, 0xEE));
            statuses.push(ProposalStatus::Vetoed);
        } else {
            statuses.push(ProposalStatus::Active);
        }
    }
    statuses
}

/// Pure reference re-implementation of `list_proposals`'s selection logic,
/// operating over a plain slice of statuses indexed by `id - 1`.
fn reference_list(
    statuses: &[ProposalStatus],
    status_filter: &Option<ProposalStatus>,
    cursor: Option<u64>,
    page_size: u32,
) -> std::vec::Vec<u64> {
    let count = statuses.len() as u64;
    let mut result = std::vec::Vec::new();
    if count == 0 || page_size == 0 {
        return result;
    }
    let actual_page_size = page_size.min(20);
    let start_id = match cursor {
        Some(c) => {
            if c <= 1 {
                return result;
            }
            (c.saturating_sub(1)).min(count)
        }
        None => count,
    };
    for id in (1..=start_id).rev() {
        let status = &statuses[(id - 1) as usize];
        let matches = match status_filter {
            Some(s) => status == s,
            None => true,
        };
        if matches {
            result.push(id);
            if result.len() as u32 == actual_page_size {
                break;
            }
        }
    }
    result
}

fn real_ids(result: &Vec<GovernanceProposal>) -> std::vec::Vec<u64> {
    (0..result.len()).map(|i| result.get(i).unwrap().id).collect()
}

#[test]
fn empty_proposal_set_returns_a_bounded_empty_result_for_any_cursor() {
    let t = setup();
    for cursor in [None, Some(0u64), Some(1), Some(2), Some(u64::MAX)] {
        let result = t.contract.list_proposals(&None, &cursor, &10);
        assert_eq!(result.len(), 0, "no proposals exist yet -- always empty, cursor={cursor:?}");
    }
}

#[test]
fn zero_page_size_is_always_empty_even_with_a_populated_set() {
    let t = setup();
    populate(&t, 5);
    let result = t.contract.list_proposals(&None, &None, &0);
    assert_eq!(result.len(), 0);
}

#[test]
fn cursor_of_zero_or_one_is_always_empty_even_with_a_populated_set() {
    let t = setup();
    populate(&t, 5);
    for cursor in [Some(0u64), Some(1u64)] {
        let result = t.contract.list_proposals(&None, &cursor, &10);
        assert_eq!(result.len(), 0, "cursor={cursor:?} must return empty per the documented boundary");
    }
}

#[test]
fn sparse_proposal_list_matches_the_reference_filter() {
    let t = setup();
    let statuses = populate(&t, 3);

    for status_filter in [None, Some(ProposalStatus::Active), Some(ProposalStatus::Vetoed)] {
        let expected = reference_list(&statuses, &status_filter, None, 10);
        let actual = real_ids(&t.contract.list_proposals(&status_filter, &None, &10));
        assert_eq!(actual, expected, "status_filter={status_filter:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    #[test]
    fn fuzz_list_proposals_against_reference_model(
        cursor_choice in prop_oneof![
            1 => Just(None),
            1 => Just(Some(0u64)),
            1 => Just(Some(1u64)),
            1 => Just(Some(2u64)),
            1 => Just(Some(23u64)), // exactly the populated count
            1 => Just(Some(24u64)), // count + 1
            1 => Just(Some(u64::MAX)),
            5 => (0u64..=40u64).prop_map(Some),
        ],
        page_size in prop_oneof![
            1 => Just(0u32),
            1 => Just(20u32),
            1 => Just(21u32),
            1 => Just(u32::MAX),
            5 => 0u32..=30u32,
        ],
        status_choice in prop_oneof![
            Just(None),
            Just(Some(0u8)),
            Just(Some(1u8)),
        ],
    ) {
        // A single, fixed, mixed-status populated set -- built fresh each
        // property-test iteration, matching this crate's own established
        // proptest convention (e.g. `tests_reputation_proptest.rs`'s
        // `setup_proptest_env` called inside the property closure).
        let t = setup();
        let statuses = populate(&t, 23);

        let status_filter = match status_choice {
            None => None,
            Some(0) => Some(ProposalStatus::Active),
            Some(_) => Some(ProposalStatus::Vetoed),
        };

        let expected = reference_list(&statuses, &status_filter, cursor_choice, page_size);
        let real = t.contract.list_proposals(&status_filter, &cursor_choice, &page_size);
        let actual = real_ids(&real);

        prop_assert_eq!(
            actual.clone(), expected,
            "cursor={:?} page_size={} status={:?}",
            cursor_choice, page_size, status_filter,
        );

        // Bounded, regardless of how extreme the inputs were.
        prop_assert!(real.len() <= 20, "page arithmetic must stay bounded at extreme inputs");

        // Every returned proposal genuinely satisfies the requested filter
        // and is drawn from the real, known id range -- independent of the
        // reference model above (defense in depth).
        let mut seen = std::collections::HashSet::new();
        for i in 0..real.len() {
            let p = real.get(i).unwrap();
            prop_assert!(p.id >= 1 && p.id <= 23, "id out of the known range: {}", p.id);
            prop_assert!(seen.insert(p.id), "duplicate id in one page: {}", p.id);
            if let Some(ref want) = status_filter {
                prop_assert_eq!(&p.status, want, "returned proposal does not match the requested filter");
            }
        }

        // Descending order is part of `list_proposals`'s documented
        // contract (most recent first).
        for window in actual.windows(2) {
            prop_assert!(window[0] > window[1], "results must be strictly descending by id");
        }
    }
}
