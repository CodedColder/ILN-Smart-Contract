//! Issue #1371 — typed migration-status view (`get_migration_status`).
//!
//! `migrate()` and `get_storage_version()` already exist; this view adds the
//! piece deployment tooling actually needs for a preflight check: current
//! version, next supported version (if any), and whether the v3
//! `TokenDecimals` backfill has completed — without calling `migrate()` or
//! inspecting storage keys directly.
#![cfg(test)]

use super::*;
use soroban_sdk::{testutils::Address as _, Address, Env};
use crate::storage::{DataKey, LegacyFieldStatus, SchemaVersionStatus};

struct F {
    env: Env,
    contract: InvoiceLiquidityContractClient<'static>,
    contract_id: Address,
    usdc: Address,
    eurc: Address,
    xlm: Address,
}

/// Registers and initializes a fresh instance (mirrors the convention used
/// across this crate's test suites: `env.mock_all_auths()` + register +
/// `initialize`).
fn setup() -> F {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let usdc_id = env.register_stellar_asset_contract_v2(admin.clone());
    let usdc = usdc_id.address();
    let eurc_admin = Address::generate(&env);
    let eurc_id = env.register_stellar_asset_contract_v2(eurc_admin);
    let eurc = eurc_id.address();
    let xlm_admin = Address::generate(&env);
    let xlm_id = env.register_stellar_asset_contract_v2(xlm_admin);
    let xlm = xlm_id.address();

    let contract_id = env.register(InvoiceLiquidityContract, ());
    let contract = InvoiceLiquidityContractClient::new(&env, &contract_id);
    contract.initialize(&admin, &usdc, &eurc, &xlm);

    F {
        env,
        contract,
        contract_id,
        usdc,
        eurc,
        xlm,
    }
}

#[test]
fn uninitialized_contract_returns_explicit_outcome() {
    let env = Env::default();
    let contract_id = env.register(InvoiceLiquidityContract, ());
    let client = InvoiceLiquidityContractClient::new(&env, &contract_id);

    let status = client.get_migration_status();

    assert!(!status.initialized, "never-initialized instance");
    assert_eq!(
        status.legacy_token_decimals,
        LegacyFieldStatus::Unrecognized,
        "no Config yet — never assume a migration completed"
    );
}

#[test]
fn freshly_initialized_contract_has_legacy_fields_present_but_migration_available() {
    // `initialize` itself writes TokenDecimals for all three bootstrap
    // tokens (Issue #1070), but never bumps StorageVersion — so a fresh
    // deploy is a real "legacy present, migration still available" case,
    // not a corner case that only exists via direct storage manipulation.
    let f = setup();
    let status = f.contract.get_migration_status();

    assert!(status.initialized);
    assert_eq!(status.current_version, 1, "StorageVersion is never written by initialize");
    assert_eq!(status.next_version, Some(crate::constants::CURRENT_STORAGE_VERSION));
    assert_eq!(status.version_status, SchemaVersionStatus::MigrationAvailable);
    assert_eq!(status.legacy_token_decimals, LegacyFieldStatus::Present);
}

#[test]
fn after_migrate_version_is_current_with_no_next_version() {
    let f = setup();
    f.contract.migrate();

    let status = f.contract.get_migration_status();

    assert_eq!(status.current_version, crate::constants::CURRENT_STORAGE_VERSION);
    assert_eq!(status.next_version, None);
    assert_eq!(status.version_status, SchemaVersionStatus::Current);
    assert_eq!(status.legacy_token_decimals, LegacyFieldStatus::Present);
}

#[test]
fn missing_legacy_fields_reported_as_absent_not_assumed_migrated() {
    let f = setup();

    // Simulate a pre-#1070 deployment: no TokenDecimals entries at all.
    f.env.as_contract(&f.contract_id, || {
        f.env.storage().persistent().remove(&DataKey::TokenDecimals(f.usdc.clone()));
        f.env.storage().persistent().remove(&DataKey::TokenDecimals(f.eurc.clone()));
        f.env.storage().persistent().remove(&DataKey::TokenDecimals(f.xlm.clone()));
    });

    let status = f.contract.get_migration_status();
    assert_eq!(status.legacy_token_decimals, LegacyFieldStatus::Absent);
}

#[test]
fn partially_backfilled_legacy_fields_are_unrecognized_not_present() {
    let f = setup();

    // Only one of the three bootstrap tokens is missing its entry — an
    // inconsistent layout that must not be reported as a clean "Present".
    f.env.as_contract(&f.contract_id, || {
        f.env.storage().persistent().remove(&DataKey::TokenDecimals(f.eurc.clone()));
    });

    let status = f.contract.get_migration_status();
    assert_eq!(status.legacy_token_decimals, LegacyFieldStatus::Unrecognized);
}

#[test]
fn version_newer_than_this_wasm_is_reported_unsupported() {
    let f = setup();

    f.env.as_contract(&f.contract_id, || {
        f.env.storage().instance().set(
            &DataKey::StorageVersion,
            &(crate::constants::CURRENT_STORAGE_VERSION + 1),
        );
    });

    let status = f.contract.get_migration_status();
    assert_eq!(status.version_status, SchemaVersionStatus::Unsupported);
    assert_eq!(status.next_version, None, "no supported migration path forward");
}

#[test]
fn view_performs_no_writes() {
    let f = setup();

    // Calling the view repeatedly must never itself advance StorageVersion
    // (i.e. it must never call migrate() internally) or touch legacy state.
    let before = f.contract.get_storage_version();
    f.contract.get_migration_status();
    f.contract.get_migration_status();
    let after = f.contract.get_storage_version();

    assert_eq!(before, after, "get_migration_status must not write storage");
    assert_eq!(before, 1, "still pre-migration");
}
