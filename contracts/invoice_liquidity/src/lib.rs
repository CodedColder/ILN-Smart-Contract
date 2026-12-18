#![no_std]
// Soroban's contractimpl/contractargs macros generate client functions that
// mirror the contract's public interface — these may exceed the 7-argument
// threshold when the source function itself has many arguments.
#![allow(clippy::too_many_arguments)]

#[cfg(test)]
extern crate std;

pub mod access;
pub mod config;
pub mod errors;
pub mod events;
pub mod invoice;
pub mod multisig;
pub mod nft;
pub mod rate_logic;
pub mod storage;
pub mod top_payers;
pub mod twap_accumulator;
use access::*;
use access::{check_rate_limit, lock_reentrancy, unlock_reentrancy};
pub mod constants;
use constants::{
    ADMIN_CHANGE_COOLDOWN_LEDGERS, DEFAULT_RATE_LIMIT_LEDGERS, ECONOMIC_PARAM_COOLDOWN_LEDGERS,
    MAX_DISCOUNT_RATE, MAX_FEE_TIERS, MAX_PROTOCOL_FEE_BPS, QUEUE_DELAY_LEDGERS,
    UPGRADE_COOLDOWN_LEDGERS,
};
pub mod oracle_interface;
pub mod oracle_registry;
pub mod token_safety;
pub mod twap;
use insurance_pool::InsurancePoolInterfaceClient;
use oracle_registry::OracleFeedType;
use twap_accumulator::{get_twap, record_observation, TWAPError};

pub use crate::invoice::{
    AppealRecord, EvidenceRecord, EvidenceStatus, FundQueueTtlMargins, Invoice, InvoiceEvidenceView,
    InvoiceParams, InvoiceStatus, LpFundRequest, ReferralCode, ReputationProfile, ReputationScore,
    TopPayerEntry,
};
pub use crate::nft::InvoiceNftMetadata;
pub use crate::storage::{
    DataKey, InitializationState, LegacyFieldStatus, MigrationStatus, SchemaVersionStatus,
};
pub use config::{Config, ConfigError};
pub use errors::ContractError;
pub use events::RollbackRehearsalReport;
use soroban_sdk::{
    contract, contractimpl, token::Client as TokenClient, vec, Address, BytesN, Env, IntoVal,
    Symbol, Vec,
};

use crate::storage::get_admin;
use events::{
    AdminChanged, AppealResolved, ContractInitialized, ContractPaused, ContractUnpaused,
    ContractUpgraded, DefaultAppealed, DisputeResolved, DisputeUpheldPayerRefund,
    DistributionContractUpdated, FundQueueRecovered, FundQueueResolutionAttempted, FundQueueResolved,
    FundQueueTieBroken, FundRequested, RollbackRehearsalCompleted, TokenDecimalsCorrected,
    InsuranceClaimAttempted, InvoiceCancelled, InvoiceDefaulted, InvoiceDisputed, InvoiceExpired,
    InvoiceFunded, InvoicePaid, InvoicePartiallyPaid, InvoiceSubmitted, InvoiceTokenChanged,
    InvoiceTransferred, InvoiceUpdated, LPPositionTransferred, ParameterUpdated,
    PriceOracleUpdated, SignerRotationCancelled, SignerRotationFinalized,
    SignerRotationScheduled, TokenAdded, TokenRemoved,
};
use invoice::get_last_pause_timestamp;
use invoice::{
    add_invoice_to_lp, add_invoice_to_submitter, add_volume, get_appeal, get_contract_stats,
    get_dispute, get_evidence, get_evidence_commitment, get_fund_queue, get_fund_queue_opened_at,
    get_invoice_funders, get_lp_invoices,
    get_lp_score, get_max_invoice_amount, get_min_payer_reputation, get_payer_score,
    get_pre_default_payer_score, get_queue_resolution, get_reputation, get_submitter_invoices,
    get_token_volume, get_token_volume_cap, increment_invoices_defaulted, increment_invoices_paid,
    increment_invoices_submitted, increment_total_funded, increment_total_invoices,
    increment_total_paid, invoice_exists, is_paused, next_invoice_id,
    remove_evidence_commitment, remove_invoice_from_lp, remove_invoice_from_submitter, save_appeal,
    save_dispute, save_evidence, save_evidence_commitment,
    save_fund_queue, save_invoice, save_invoice_funders, save_pre_default_payer_score,
    save_queue_resolution, set_lp_score, set_max_invoice_amount, set_min_payer_reputation,
    set_paused, set_payer_score, set_reputation, set_token_volume_cap, try_load_invoice,
    try_set_fund_queue_opened_at, clear_fund_queue_state, get_queue_resolved_at,
    reopen_fund_queue, ContractStats, DisputeRecord, ProtocolStatus, StorageKey,
};
// 30-day window in seconds for a payer to file an appeal after a default.
const APPEAL_WINDOW_SECONDS: u64 = 30 * 24 * 60 * 60;

/// True when a 32-byte evidence commitment digest is all zeroes — i.e. it
/// commits to nothing and must be rejected (Issue #1165).
fn is_zero_digest(env: &Env, digest: &BytesN<32>) -> bool {
    digest == &BytesN::from_array(env, &[0u8; 32])
}

// ----------------------------------------------------------------
// CONSTANTS
// ----------------------------------------------------------------

/// Minimum invoice duration: 24 hours (in seconds)
const MIN_INVOICE_DURATION: u64 = 24 * 60 * 60;

/// Maximum invoice duration: 365 days (in seconds)
const MAX_INVOICE_DURATION: u64 = 365 * 24 * 60 * 60;

/// Default oracle freshness window: ~24 hours at one ledger per 5 seconds.
/// Governance can override this per-contract via set_max_oracle_age().
pub const DEFAULT_MAX_ORACLE_AGE_LEDGERS: u64 = 17_280;

// ----------------------------------------------------------------
// ORACLE TYPES (Issue #93)
// ----------------------------------------------------------------

use soroban_sdk::contracttype;

/// Response returned by the oracle's get_payer_data() entry point.
/// Combines identity verification with a freshness timestamp so the
/// contract can reject stale data without a second round-trip.
#[contracttype]
#[derive(Clone, Debug)]
pub struct OracleVerificationResponse {
    /// Whether the payer has passed oracle identity/creditworthiness checks.
    pub is_verified: bool,
    /// Ledger sequence number at which this data was last updated by the oracle.
    /// fund_invoice() rejects responses where current_ledger - timestamp ≥ max_oracle_age_ledgers.
    pub timestamp: u32,
}

// ----------------------------------------------------------------
// CONTRACT
// ----------------------------------------------------------------

#[contract]
pub struct InvoiceLiquidityContract;

#[allow(clippy::too_many_arguments)]
#[contractimpl]
impl InvoiceLiquidityContract {
    // ------------------------------------------------------------
    // initialize (multi-token aware)
    // ------------------------------------------------------------
    /// Access: Deployer/Admin — the supplied `admin` must authorize the call.
    ///
    /// Issue #1162: deployment separates WASM install from initialization, so
    /// an exposed-but-uninitialized instance could otherwise be claimed by an
    /// arbitrary first caller, who would name itself admin and gain control
    /// over fees, approved tokens, oracle settings, pause state, upgrades and
    /// migrations. This entry point therefore (a) requires the intended admin
    /// to authorize, (b) fails closed on *any* prior initialization signal via
    /// `storage::is_initialized`, and (c) writes the authoritative
    /// `Initialized` marker *before* touching any other state so a repeated or
    /// competing call fails deterministically once setup starts.
    pub fn initialize(
        env: Env,
        admin: Address,
        usdc_token: Address,
        eurc_token: Address,
        xlm_token: Address,
    ) -> Result<(), ContractError> {
        // `initialize` performs no authorization, so this guard is the only
        // protection for the admin role. It must key off a value that
        // `initialize` itself writes (`Admin`); `InvoiceCount` is never
        // written by the contract, so checking it alone let anyone re-run
        // `initialize` and replace the admin (Issue #1159, [AUTH-8]).
        if env.storage().instance().has(&crate::storage::DataKey::Admin)
            || env
                .storage()
                .instance()
                .has(&crate::storage::DataKey::InvoiceCount)
        {
            return Err(ContractError::AlreadyInitialized);
        }

        // The intended initializer must authorize the call. If the deployer
        // and the administrator are different identities, the administrator
        // signs this invocation — being able to deploy an instance is not the
        // same as being allowed to initialize it.
        admin.require_auth();

        // Checks-effects-interactions: write the marker first so any
        // duplicate or competing call fails before it can mutate state.
        env.storage()
            .instance()
            .set(&crate::storage::DataKey::Initialized, &true);

        env.storage()
            .instance()
            .set(&crate::storage::DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&crate::storage::DataKey::FeeRate, &0_u32);
        env.storage()
            .instance()
            .set(&crate::storage::DataKey::MaxDiscountRate, &5000_u32);

        if !env.storage().instance().has(&StorageKey::NextInvoiceId) {
            env.storage()
                .instance()
                .set(&StorageKey::NextInvoiceId, &1_u64);
        }

        // Initialize config with token addresses
        let initial_config = crate::config::Config {
            high_rep_threshold: 70,
            bonus_bps: 100,
            min_discount_rate_bps: 100,
            decay_rate_bps: 50,
            decay_period_ledgers: 10000,
            dispute_timeout_ledgers: 10000,
            xlm_sac_address: xlm_token.clone(),
            usdc_sac_address: usdc_token.clone(),
            eurc_sac_address: eurc_token.clone(),
            price_oracle: None,
            max_oracle_age_ledgers: DEFAULT_MAX_ORACLE_AGE_LEDGERS,
        };
        crate::storage::set_config(&env, &initial_config);

        // approve first token (USDC: 6 decimals)
        // approve initial tokens
        env.storage().persistent().set(
            &crate::storage::DataKey::ApprovedToken(usdc_token.clone()),
            &true,
        );

        env.storage().persistent().set(
            &crate::storage::DataKey::ApprovedToken(eurc_token.clone()),
            &true,
        );
        env.storage().persistent().set(
            &crate::storage::DataKey::TokenDecimals(usdc_token.clone()),
            &6_u32,
        );
        // Issue #1070: every approved token must have registered decimals.
        // EURC was previously approved without an entry and silently fell
        // back to 6 at validation time; 6 is persisted here so behavior is
        // unchanged but explicit.
        env.storage().persistent().set(
            &crate::storage::DataKey::TokenDecimals(eurc_token.clone()),
            &6_u32,
        );

        // approve native XLM SAC (7 decimals)
        env.storage().persistent().set(
            &crate::storage::DataKey::ApprovedToken(xlm_token.clone()),
            &true,
        );
        env.storage().persistent().set(
            &crate::storage::DataKey::TokenDecimals(xlm_token.clone()),
            &7_u32,
        );

        let mut list: Vec<Address> = Vec::new(&env);
        list.push_back(usdc_token);
        list.push_back(xlm_token);
        list.push_back(eurc_token);

        env.storage()
            .persistent()
            .set(&crate::storage::DataKey::TokenList, &list);

        // Issue #1166: post-condition. All authority and bootstrap-token state
        // must be present *together*. If any write above is ever reordered or
        // made fallible and leaves the instance inconsistent, this fails and —
        // because a returned `Err` rolls the whole invocation back — an
        // instance that carries partial authority or token state can never be
        // committed. The event below is therefore only published on a fully
        // consistent (and durably committed) initialization.
        if !crate::storage::initialization_is_consistent(&env) {
            return Err(ContractError::InitializationInconsistent);
        }

        env.events().publish(
            (Symbol::new(&env, "initialized"), admin.clone()),
            ContractInitialized {
                admin,
                usdc_token: list.get(0).unwrap(),
                xlm_token: list.get(1).unwrap(),
                eurc_token: list.get(2).unwrap(),
                timestamp: env.ledger().timestamp(),
            },
        );

        Ok(())
    }

    // ------------------------------------------------------------
    // Initialization state view (Issue #1166)
    // ------------------------------------------------------------
    /// Access: Anyone
    ///
    /// Read-only snapshot of the initialization signals, so operators and
    /// indexers can verify an instance is not left in a partial state. See
    /// [`crate::storage::InitializationState`].
    pub fn get_initialization_state(
        env: Env,
    ) -> crate::storage::InitializationState {
        crate::storage::get_initialization_state(&env)
    }

    // ------------------------------------------------------------
    // Migration status view (Issue #1371)
    // ------------------------------------------------------------
    /// Access: Anyone
    ///
    /// Read-only migration preflight for deployment tooling: the deployed
    /// schema version, the next supported migration (if any), and whether
    /// the v3 `TokenDecimals` backfill has completed. Never writes storage
    /// and never calls `migrate()`. See [`crate::storage::MigrationStatus`].
    pub fn get_migration_status(env: Env) -> crate::storage::MigrationStatus {
        crate::storage::get_migration_status(&env)
    }

    // ------------------------------------------------------------
    // Version view
    // ------------------------------------------------------------
    /// Access: Anyone
    pub fn get_version(env: Env) -> soroban_sdk::String {
        soroban_sdk::String::from_str(&env, crate::constants::CONTRACT_VERSION)
    }

    // ------------------------------------------------------------
/// `set_admin` contract entry point — rotate the contract administrator.
///
/// # Authorization (Issue #1183 audit)
/// The incumbent administrator (stored at `DataKey::Admin`) must authorize the
/// call: `require_admin` loads that address and invokes `require_auth` on it, so
/// only the current admin can hand the role over. There is no separate
/// authorization on `new_admin` — the incoming address is not required to sign.
///
/// # Rate limiting
/// Guarded by `ADMIN_CHANGE_COOLDOWN_LEDGERS` (720 ledgers ≈ 1 h).
/// The **first-ever** call is always allowed (no prior record). A call made
/// before the cooldown elapses returns `RateLimited`. Because a rejected call
/// returns an `Err`, Soroban rolls the whole invocation back — including the
/// rate-limit write and the admin-action log entry — so a rejected attempt does
/// **not** consume the cooldown and is not recorded as an executed action.
///
/// # Self / duplicate / "invalid" addresses
/// Rotating to the *same* address (`new_admin == current`) is accepted: it is a
/// state no-op that still emits `admin_changed` (old == new) and consumes the
/// cooldown. Soroban `Address` values have no invalid/zero representation, so
/// there is no address-format check to perform — every address value the caller
/// supplies is structurally valid, and correctness of the handover is the
/// operator's responsibility (`RR-1183-1`).
///
/// # Effects
/// On success: records the action in the admin audit log, overwrites
/// `DataKey::Admin`, and emits `admin_changed { old_admin, new_admin,
/// timestamp }`.
///
/// # Errors
/// * `Unauthorized` — caller is not the current admin, or the contract is not
///   initialized.
/// * `RateLimited` — a prior successful `set_admin` is still within its cooldown.
///
/// Access: current admin only
pub fn set_admin(env: Env, new_admin: Address) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(&env, "set_admin", ADMIN_CHANGE_COOLDOWN_LEDGERS)?;
        record_admin_action(&env, "set_admin");
        // Issue #1167: read the outgoing admin through the checked helper so a
        // missing Admin key returns `Unauthorized` rather than trapping the
        // host. `require_admin` above already guarantees the key is present.
        let old_admin: Address = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        env.storage().instance().set(&StorageKey::Admin, &new_admin);
        env.events().publish(
            (Symbol::new(&env, "admin_changed"),),
            AdminChanged {
                old_admin,
                new_admin,
                timestamp: env.ledger().timestamp(),
            },
        );
        Ok(())
    }

/// `update_fee_rate` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `rate` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn update_fee_rate(env: Env, rate: u32) -> Result<(), ContractError> {
        require_admin(&env)?;
        validate_fee_rate(rate)?;
        check_rate_limit(&env, "update_fee_rate", ECONOMIC_PARAM_COOLDOWN_LEDGERS)?;
        record_admin_action(&env, "update_fee_rate");

        let old_rate: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::FeeRate)
            .unwrap_or(0);
        env.storage().instance().set(&StorageKey::FeeRate, &rate);
        let updated_by = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        let pn = Symbol::new(&env, "protocol_fee_rate_bps");
        env.events().publish(
            (
                Symbol::new(&env, "parameter_updated"),
                pn.clone(),
                updated_by.clone(),
            ),
            ParameterUpdated {
                param_name: pn,
                old_value: old_rate as i128,
                new_value: rate as i128,
                updated_by,
            },
        );
        Ok(())
    }

/// `update_max_discount` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `rate` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn update_max_discount(env: Env, rate: u32) -> Result<(), ContractError> {
        require_admin(&env)?;
        validate_max_discount(rate)?;
        check_rate_limit(&env, "update_max_discount", ECONOMIC_PARAM_COOLDOWN_LEDGERS)?;
        record_admin_action(&env, "update_max_discount");

        let old_rate: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MaxDiscountRate)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&StorageKey::MaxDiscountRate, &rate);
        let updated_by = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        let pn = Symbol::new(&env, "max_discount_rate_bps");
        env.events().publish(
            (
                Symbol::new(&env, "parameter_updated"),
                pn.clone(),
                updated_by.clone(),
            ),
            ParameterUpdated {
                param_name: pn,
                old_value: old_rate as i128,
                new_value: rate as i128,
                updated_by,
            },
        );
        Ok(())
    }

/// Update reputation decay parameters. Admin or governance only.
///
/// # Arguments
/// * `env` — host environment
/// * `rate_bps` — see signature
/// * `period_ledgers` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn update_decay_params(
        env: Env,
        rate_bps: u32,
        period_ledgers: u64,
    ) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(&env, "update_decay_params", ECONOMIC_PARAM_COOLDOWN_LEDGERS)?;
        record_admin_action(&env, "update_decay_params");
        let admin = get_admin(&env).ok_or(ContractError::Unauthorized)?;

        let mut config = crate::storage::get_config(&env).ok_or(ContractError::Unauthorized)?;
        let old_rate = config.decay_rate_bps;
        let old_period = config.decay_period_ledgers;

        config.decay_rate_bps = rate_bps;
        config.decay_period_ledgers = period_ledgers;
        crate::storage::set_config(&env, &config);

        let pn_rate = Symbol::new(&env, "decay_rate_bps");
        env.events().publish(
            (
                Symbol::new(&env, "parameter_updated"),
                pn_rate.clone(),
                admin.clone(),
            ),
            ParameterUpdated {
                param_name: pn_rate,
                old_value: old_rate as i128,
                new_value: rate_bps as i128,
                updated_by: admin.clone(),
            },
        );

        let pn_period = Symbol::new(&env, "decay_period_ledgers");
        env.events().publish(
            (
                Symbol::new(&env, "parameter_updated"),
                pn_period.clone(),
                admin.clone(),
            ),
            ParameterUpdated {
                param_name: pn_period,
                old_value: old_period as i128,
                new_value: period_ledgers as i128,
                updated_by: admin,
            },
        );

        Ok(())
    }

/// `set_distribution_contract` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `distribution_contract` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn set_distribution_contract(
        env: Env,
        distribution_contract: Address,
    ) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(
            &env,
            "set_distribution_contract",
            DEFAULT_RATE_LIMIT_LEDGERS,
        )?;
        record_admin_action(&env, "set_distribution_contract");

        let old_distribution_contract: Option<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::DistributionContract);
        env.storage()
            .instance()
            .set(&StorageKey::DistributionContract, &distribution_contract);

        let updated_by = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        env.events().publish(
            (
                Symbol::new(&env, "distribution_contract_updated"),
                updated_by.clone(),
            ),
            DistributionContractUpdated {
                old_distribution_contract,
                new_distribution_contract: distribution_contract,
                updated_by,
            },
        );
        Ok(())
    }

/// `set_price_oracle` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `oracle` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn set_price_oracle(env: Env, oracle: Address) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(&env, "set_price_oracle", DEFAULT_RATE_LIMIT_LEDGERS)?;
        record_admin_action(&env, "set_price_oracle");
        let admin = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        let old_oracle = crate::storage::get_config(&env).and_then(|c| c.price_oracle);
        crate::config::set_price_oracle(&env, &admin, oracle.clone())
            .map_err(|_| ContractError::Unauthorized)?;

        env.events().publish(
            (Symbol::new(&env, "price_oracle_updated"), admin.clone()),
            PriceOracleUpdated {
                old_oracle,
                new_oracle: oracle,
                updated_by: admin,
            },
        );
        Ok(())
    }

    /// Access: Anyone
    pub fn get_price_oracle(env: Env) -> Option<Address> {
        crate::storage::get_config(&env).and_then(|config| config.price_oracle)
    }

/// Update the maximum oracle data age in ledgers. Admin / governance only.
///
/// # Arguments
/// * `env` — host environment
/// * `max_age_ledgers` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn set_max_oracle_age(env: Env, max_age_ledgers: u64) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(&env, "set_max_oracle_age", DEFAULT_RATE_LIMIT_LEDGERS)?;
        record_admin_action(&env, "set_max_oracle_age");
        let admin = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        let old_max_age = crate::storage::get_config(&env)
            .map(|c| c.max_oracle_age_ledgers)
            .unwrap_or(DEFAULT_MAX_ORACLE_AGE_LEDGERS);
        crate::config::set_max_oracle_age(&env, &admin, max_age_ledgers)
            .map_err(|_| ContractError::Unauthorized)?;

        let pn = Symbol::new(&env, "max_oracle_age_ledgers");
        env.events().publish(
            (
                Symbol::new(&env, "parameter_updated"),
                pn.clone(),
                admin.clone(),
            ),
            ParameterUpdated {
                param_name: pn,
                old_value: old_max_age as i128,
                new_value: max_age_ledgers as i128,
                updated_by: admin,
            },
        );
        Ok(())
    }

    /// Return the configured maximum oracle data age in ledgers.
    /// Access: Anyone
    pub fn get_max_oracle_age(env: Env) -> u64 {
        crate::storage::get_config(&env)
            .map(|c| c.max_oracle_age_ledgers)
            .unwrap_or(DEFAULT_MAX_ORACLE_AGE_LEDGERS)
    }

    // ── Issue #532: governance-controlled oracle registry ─────────

    /// Register (or update) the default oracle for `feed_type`, applying to
    /// every token without a more specific per-token override.
    /// Access: Admin only (governance-controlled via cross-contract proposal
    /// execution, same pattern as `update_fee_rate` / `add_token`).
    pub fn register_oracle(
        env: Env,
        feed_type: OracleFeedType,
        oracle: Address,
    ) -> Result<(), ContractError> {
        oracle_registry::register_oracle(&env, feed_type, oracle)
    }

    /// Remove the default oracle for `feed_type`.
    /// Access: Admin only.
    pub fn remove_oracle(env: Env, feed_type: OracleFeedType) -> Result<(), ContractError> {
        oracle_registry::remove_oracle(&env, feed_type)
    }

    /// Register (or update) a per-token override oracle for `feed_type`.
    /// Access: Admin only.
    pub fn register_token_oracle(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
        oracle: Address,
    ) -> Result<(), ContractError> {
        oracle_registry::register_token_oracle(&env, feed_type, token, oracle)
    }

    /// Remove a per-token override oracle for `feed_type`.
    /// Access: Admin only.
    pub fn remove_token_oracle(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> Result<(), ContractError> {
        oracle_registry::remove_token_oracle(&env, feed_type, token)
    }

    /// Resolve the oracle address that would be queried for `feed_type` +
    /// `token` (per-token override, then feed-type default, then — for
    /// `Identity` only — the legacy `price_oracle` config field).
    /// Access: Anyone
    pub fn get_oracle_for_token(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> Option<Address> {
        oracle_registry::get_oracle_for_token(env, feed_type, token)
    }

    /// Return the last recorded health snapshot for `feed_type` + `token`,
    /// or `None` if that oracle has never been queried.
    /// Access: Anyone
    pub fn get_oracle_health(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> Option<oracle_registry::OracleHealthStatus> {
        oracle_registry::get_oracle_health(env, feed_type, token)
    }

    /// Actively query the oracle resolved for `feed_type` + `token` (using
    /// `payer`'s record) and record + return its current health status.
    /// Unlike `fund_invoice`'s inline check, this never errors on stale or
    /// unverified data — it only reports the observation — making it safe
    /// for off-chain monitors/keepers to poll independent of funding activity.
    /// It also drives Issue #1048's half-open circuit-breaker auto-recovery:
    /// each healthy observation from a tripped oracle advances its recovery
    /// streak (a `fund_invoice` call cannot, since it rejects before querying
    /// while the breaker is open).
    /// Access: Anyone
    pub fn check_oracle_health(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
        payer: Address,
    ) -> Option<oracle_registry::OracleHealthStatus> {
        oracle_registry::check_oracle_health(env, feed_type, token, payer)
    }

    /// Issue #1049: permissionless, never-erroring diagnostic for the Identity
    /// verification gate. It runs the *same* shared decision logic as
    /// `fund_invoice` (multi-oracle quorum, then the legacy single-oracle
    /// path: circuit breaker, timestamp monotonicity, duplicate-update cap,
    /// ledger freshness, verified flag) — but reports the outcome instead of
    /// erroring, so its side effects actually commit: the
    /// `oracle_stale_data_rejected` and `oracle_feeder_disagreement` failure
    /// events and the recorded oracle health. `fund_invoice` still returns
    /// `Err` on every failing outcome, and Soroban rolls back events for an
    /// `Err`-returning invocation, which is why those failures need this
    /// committed diagnostic to be observable on chain.
    ///
    /// Returns `IdentityVerificationOutcome::Verified` when the payer passes
    /// the gate (or when no oracle is resolvable — the historical fail-open).
    /// The recorded health also drives Issue #1048's half-open circuit-breaker
    /// auto-recovery, exactly like `check_oracle_health`.
    /// Access: Anyone
    pub fn check_oracle_verification(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
        payer: Address,
    ) -> oracle_registry::IdentityVerificationOutcome {
        oracle_registry::check_oracle_verification(env, feed_type, token, payer)
    }

    /// Issue #1055: the whole recorded oracle configuration + health state for
    /// `feed_type` + `token` in a single call — the resolved oracle, the last
    /// health snapshot, the circuit-breaker flag, in-progress recovery, the
    /// registered Identity quorum + threshold, and the registered price
    /// sources. This is the one call an off-chain `/health` probe should use to
    /// answer "is this feed's oracle gating healthy?".
    ///
    /// Cheap by construction: it makes **no** cross-contract calls and writes
    /// nothing — every field is a local read of already-recorded state — so it
    /// is safe to poll frequently and while the contract is paused. For the
    /// *live* per-feeder health of a multi-oracle Identity quorum (which the
    /// single-oracle health snapshot never records), use
    /// `check_identity_quorum_health`.
    /// Access: Anyone
    pub fn get_oracle_status(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> oracle_registry::OracleStatusView {
        oracle_registry::get_oracle_status(env, feed_type, token)
    }

    /// Whether the oracle circuit breaker for `feed_type` + `token` is
    /// currently tripped (from `MAX_CONSECUTIVE_STALE_QUERIES` consecutive
    /// stale responses) and therefore excluded from `fund_invoice`'s
    /// oracle-gated resolution. A tripped breaker is cleared either by
    /// governance's `reset_oracle_circuit` fast path or automatically once
    /// the tripping oracle demonstrates a sustained run of healthy
    /// observations (Issue #1048).
    /// Access: Anyone
    pub fn is_oracle_circuit_tripped(env: Env, feed_type: OracleFeedType, token: Address) -> bool {
        oracle_registry::is_oracle_circuit_tripped(&env, feed_type, &token)
    }

    /// Issue #1048: the in-progress half-open recovery of a tripped breaker
    /// for `feed_type` + `token` — the tripping oracle plus the length and
    /// start ledger of its current healthy-observation streak — or `None`
    /// when nothing is recovering. Lets operators observe whether a breaker
    /// is on track to auto-recover or is stuck (feeding the
    /// `oracle_circuit_recovered` event).
    /// Access: Anyone
    pub fn get_circuit_recovery_state(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> Option<oracle_registry::CircuitRecoveryState> {
        oracle_registry::get_circuit_recovery_state(env, feed_type, token)
    }

    /// Reset a tripped oracle circuit breaker for `feed_type` + `token`. This
    /// explicit, governance-gated call is the fast path; a breaker also
    /// auto-recovers (Issue #1048) once the tripping oracle serves a sustained
    /// run of fresh, advancing responses — never on a single fresh query, so
    /// a flapping oracle can't quietly resume being trusted.
    /// Access: Admin only (governance-controlled via cross-contract proposal
    /// execution, same pattern as `register_oracle` / `remove_oracle`).
    pub fn reset_oracle_circuit(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> Result<(), ContractError> {
        oracle_registry::reset_oracle_circuit(&env, feed_type, token)
    }

    // ── Issue #price-deviation: multi-source price deviation checking ──

    /// Register `oracle` as an additional price source for `feed_type`.
    /// Distinct from `register_oracle`/`register_token_oracle` (the
    /// single-oracle model for boolean payer verification): multiple price
    /// sources can be registered per feed type so `get_verified_price` can
    /// cross-check them against each other.
    /// Access: Admin only (governance-controlled via cross-contract proposal
    /// execution, same pattern as `register_oracle`).
    pub fn add_price_source(
        env: Env,
        feed_type: OracleFeedType,
        oracle: Address,
    ) -> Result<(), ContractError> {
        oracle_registry::add_price_source(&env, feed_type, oracle)
    }

    /// Remove `oracle` from `feed_type`'s price source list.
    /// Access: Admin only.
    pub fn remove_price_source(
        env: Env,
        feed_type: OracleFeedType,
        oracle: Address,
    ) -> Result<(), ContractError> {
        oracle_registry::remove_price_source(&env, feed_type, oracle)
    }

    /// The currently registered price sources for `feed_type`.
    /// Access: Anyone
    pub fn get_price_sources(env: Env, feed_type: OracleFeedType) -> soroban_sdk::Vec<Address> {
        oracle_registry::get_price_sources(env, feed_type)
    }

    /// Update the governance-configurable maximum deviation (basis points)
    /// a price source may differ from the cross-source median before being
    /// rejected as an outlier. Default is
    /// [`oracle_registry::DEFAULT_MAX_PRICE_DEVIATION_BPS`] (5%) until set.
    /// Access: Admin only.
    pub fn set_max_price_deviation_bps(env: Env, bps: u32) -> Result<(), ContractError> {
        oracle_registry::set_max_price_deviation_bps(&env, bps)
    }

    /// The currently configured maximum price deviation, in basis points.
    /// Access: Anyone
    pub fn get_max_price_deviation_bps(env: Env) -> u32 {
        oracle_registry::get_max_price_deviation_bps(env)
    }

    // ── Issue #1047: multi-oracle Identity quorum ──────────────────────

    /// Register `oracle` as an Identity feeder in `feed_type`'s multi-oracle
    /// quorum list. When the list is non-empty, `fund_invoice`'s
    /// oracle-gated path queries every registered feeder and requires the
    /// configured quorum (`set_identity_quorum`) to agree the payer is
    /// verified; disagreement fails closed. An empty list preserves the
    /// prior single-oracle behavior.
    /// Access: Admin only (governance-controlled via cross-contract proposal
    /// execution, same pattern as `register_oracle` / `add_price_source`).
    pub fn add_identity_oracle(
        env: Env,
        feed_type: OracleFeedType,
        oracle: Address,
    ) -> Result<(), ContractError> {
        oracle_registry::add_identity_oracle(&env, feed_type, oracle)
    }

    /// Remove `oracle` from `feed_type`'s Identity-oracle quorum list.
    /// Access: Admin only.
    pub fn remove_identity_oracle(
        env: Env,
        feed_type: OracleFeedType,
        oracle: Address,
    ) -> Result<(), ContractError> {
        oracle_registry::remove_identity_oracle(&env, feed_type, oracle)
    }

    /// The currently registered Identity oracles for `feed_type`.
    /// Access: Anyone
    pub fn get_identity_oracles(env: Env, feed_type: OracleFeedType) -> soroban_sdk::Vec<Address> {
        oracle_registry::get_identity_oracles(env, feed_type)
    }

    /// Set the number of registered Identity oracles that must agree the payer
    /// is verified before oracle-gated funding proceeds (the `N` in `N`-of-`M`).
    /// Must be in `[1, MAX_IDENTITY_ORACLES_PER_FEED]`.
    /// Access: Admin only.
    pub fn set_identity_quorum(env: Env, quorum: u32) -> Result<(), ContractError> {
        oracle_registry::set_identity_quorum(&env, quorum)
    }

    /// The currently configured Identity verification quorum. Defaults to
    /// [`oracle_registry::DEFAULT_IDENTITY_QUORUM`] (1) until set.
    /// Access: Anyone
    pub fn get_identity_quorum(env: Env) -> u32 {
        oracle_registry::get_identity_quorum(env)
    }

    /// Issue #1055: the *live* health of the registered Identity quorum for
    /// `feed_type` + `token` — one `FeederHealth` observation per registered
    /// feeder (index-aligned with `feeders`), the count that agreed, the
    /// configured threshold, and whether the quorum is currently met.
    ///
    /// This fills the observability gap the single-oracle health snapshot
    /// leaves: the quorum path never writes `OracleHealth`, so `get_oracle_health`
    /// (and `get_oracle_status`) report `None` in quorum mode no matter how
    /// often verification runs. Here each feeder is probed and reported as
    /// `Verified` / `Unverified` / `Stale` / `Unreachable`, using the **same**
    /// predicate the funding gate applies, so a silently degraded feeder is
    /// visible before it makes funding fail closed.
    ///
    /// Permissionless and never-erroring — an unreachable feeder is reported,
    /// not propagated. Writes and emits nothing; the fan-out is bounded by
    /// `MAX_IDENTITY_ORACLES_PER_FEED`. When no feeder is registered the list
    /// is empty and `quorum_met` is `false` (the single-oracle chain governs).
    /// Access: Anyone
    pub fn check_identity_quorum_health(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
        payer: Address,
    ) -> oracle_registry::IdentityQuorumHealth {
        oracle_registry::check_identity_quorum_health(env, feed_type, token, payer)
    }

    /// Query every registered price source for `feed_type` + `token` and
    /// return a cross-validated price. With zero sources, errors; with
    /// exactly one, returns it unchecked (documented single-source risk —
    /// see `oracle_registry`'s module docs); with two or more, rejects any
    /// source deviating from the cross-source median beyond
    /// `get_max_price_deviation_bps()` and returns the median of the
    /// survivors.
    ///
    /// Issue #816: when TWAP is enabled for `feed_type` (see
    /// `set_twap_enabled`) and enough in-window samples exist, returns the
    /// windowed TWAP average instead of the spot median. Disabled by
    /// default, preserving existing behavior.
    /// Access: Anyone
    pub fn get_verified_price(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> Result<i128, ContractError> {
        oracle_registry::get_verified_price(env, feed_type, token)
    }

    /// Issue #1365: `get_verified_price`, plus provenance for the returned
    /// price — selected source IDs, direct-vs-TWAP mode, observation
    /// ledger/time, and the deviation rule applied (if any). See
    /// `oracle_registry::VerifiedPriceProvenance`. Returns the exact same
    /// price/errors as `get_verified_price` for the same inputs.
    ///
    /// Access: Anyone
    pub fn get_verified_price_with_provenance(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> Result<oracle_registry::VerifiedPriceProvenance, ContractError> {
        oracle_registry::get_verified_price_with_provenance(env, feed_type, token)
    }

    /// Issue #1366: per-source diagnostic (reachable, stale, invalid, or
    /// excluded) for every registered `Price` source for `feed_type` +
    /// `token`, plus the median it would currently produce. Companion to
    /// the aggregate quorum health from #1055 (`get_oracle_status`); see
    /// `oracle_registry::OraclePriceSourceHealth`. Never errors.
    ///
    /// Access: Anyone
    pub fn get_oracle_price_source_health(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
    ) -> oracle_registry::OraclePriceSourceHealth {
        oracle_registry::get_oracle_price_source_health(env, feed_type, token)
    }

    // ── Issues #815/#816/#817: TWAP accumulator + per-feed opt-in ──

    /// Whether `feed_type` routes `Price` reads through the TWAP windowed
    /// average (`true`) or raw spot (`false`, default).
    /// Access: Anyone
    pub fn is_twap_enabled(env: Env, feed_type: OracleFeedType) -> bool {
        oracle_registry::is_twap_enabled(&env, feed_type)
    }

    /// Enable or disable the TWAP path for `feed_type`. Disabled by default
    /// so existing feeds behave exactly as before until explicitly opted in.
    /// Access: Admin only.
    pub fn set_twap_enabled(
        env: Env,
        feed_type: OracleFeedType,
        enabled: bool,
    ) -> Result<(), ContractError> {
        oracle_registry::set_twap_enabled(&env, feed_type, enabled)
    }

    /// The currently configured TWAP window in ledgers (default 720 ≈ 1h).
    /// Access: Anyone
    pub fn get_twap_window(env: Env) -> u64 {
        oracle_registry::get_twap_window_ledgers(&env)
    }

    /// Update the TWAP window, rejecting values outside
    /// `[MIN_TWAP_WINDOW_LEDGERS, MAX_TWAP_WINDOW_LEDGERS]` with
    /// `ContractError::InvalidTwapWindow` (Issue #817).
    /// Access: Admin only.
    pub fn set_twap_window(env: Env, window_ledgers: u64) -> Result<(), ContractError> {
        oracle_registry::set_twap_window_ledgers(&env, window_ledgers)
    }

    /// Record a price observation for `feed_type` + `token` at the current
    /// ledger timestamp.
    /// Access: Admin only.
    pub fn record_twap_sample(
        env: Env,
        feed_type: OracleFeedType,
        token: Address,
        price: i128,
    ) -> Result<(), ContractError> {
        oracle_registry::record_twap_sample(&env, feed_type, token, price)
    }

    /// Windowed TWAP average for `feed_type` + `token`, or `None` when
    /// fewer than two in-window samples exist.
    /// Access: Anyone
    pub fn get_twap_price(env: Env, feed_type: OracleFeedType, token: Address) -> Option<i128> {
        oracle_registry::get_twap_price(&env, feed_type, &token)
    }

    // ── Issue #529: insurance pool integration ────────────────────

/// Configure the deployed insurance pool contract address consulted by
///
/// # Arguments
/// * `env` — host environment
/// * `pool` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn set_insurance_pool(env: Env, pool: Address) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(&env, "set_insurance_pool", DEFAULT_RATE_LIMIT_LEDGERS)?;
        record_admin_action(&env, "set_insurance_pool");
        crate::storage::set_insurance_pool(&env, &pool);
        Ok(())
    }

    /// Return the configured insurance pool contract address, if any.
    /// Access: Anyone
    pub fn get_insurance_pool(env: Env) -> Option<Address> {
        crate::storage::get_insurance_pool(&env)
    }

/// `add_token` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `token` — see signature
/// * `decimals` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn add_token(env: Env, token: Address, decimals: u32) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(&env, "add_token", DEFAULT_RATE_LIMIT_LEDGERS)?;
        record_admin_action(&env, "add_token");

        // Issue #1167: resolve the admin via the checked helper so a missing
        // Admin key returns `Unauthorized` instead of trapping the host.
        let admin_address: Address = get_admin(&env).ok_or(ContractError::Unauthorized)?;

        // Issue #1070: the declared precision must match the token's own
        // `decimals()`; tokens that cannot report decimals are rejected.
        token_safety::validate_token_decimals(&env, &token, decimals)?;
        // Issue #1073: the token must expose SAC authorization flags, and
        // this contract and the admin must be authorized holders.
        token_safety::validate_sac_authorization(&env, &token, &admin_address)?;

        let token_client = token_client(&env, &token);
        let contract_address = env.current_contract_address();
        let test_amount: i128 = 1_000_000;
        let before_balance = token_client.balance(&contract_address);

        token_client.transfer(&admin_address, &contract_address, &test_amount);

        let after_balance = token_client.balance(&contract_address);
        let received = after_balance.checked_sub(before_balance).unwrap_or(0);
        if received != test_amount {
            if received > 0 {
                token_client.transfer(&contract_address, &admin_address, &received);
            }
            return Err(ContractError::FeeOnTransferToken);
        }

        // Return the exact test amount to the admin account after verification.
        token_client.transfer(&contract_address, &admin_address, &test_amount);

        env.storage().persistent().set(
            &crate::storage::DataKey::ApprovedToken(token.clone()),
            &true,
        );

        // Store the decimal precision for this token so amount comparisons and
        // minimum-amount checks can be scaled correctly (Issue #23).
        env.storage().persistent().set(
            &crate::storage::DataKey::TokenDecimals(token.clone()),
            &decimals,
        );

        let mut list: Vec<Address> = env
            .storage()
            .persistent()
            .get(&crate::storage::DataKey::TokenList)
            .unwrap_or(Vec::new(&env));
        if !list.contains(&token) {
            list.push_back(token.clone());
            env.storage()
                .persistent()
                .set(&crate::storage::DataKey::TokenList, &list);
        }

        env.events().publish(
            (Symbol::new(&env, "token_added"), token.clone()),
            TokenAdded { token, decimals },
        );
        Ok(())
    }

/// `remove_token` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `token` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn remove_token(env: Env, token: Address) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(&env, "remove_token", DEFAULT_RATE_LIMIT_LEDGERS)?;
        record_admin_action(&env, "remove_token");

        env.storage()
            .persistent()
            .set(&StorageKey::ApprovedToken(token.clone()), &false);

        // Keep the allowlist Vec in sync with the ApprovedToken flag.
        let list: Vec<Address> = env
            .storage()
            .persistent()
            .get(&crate::storage::DataKey::TokenList)
            .unwrap_or(Vec::new(&env));
        let mut pruned: Vec<Address> = Vec::new(&env);
        for t in list.iter() {
            if t != token {
                pruned.push_back(t);
            }
        }
        env.storage()
            .persistent()
            .set(&crate::storage::DataKey::TokenList, &pruned);

        env.events().publish(
            (Symbol::new(&env, "token_removed"), token.clone()),
            TokenRemoved { token },
        );
        Ok(())
    }

    /// Return the registered decimal precision for a token.
    ///
    /// Returns `None` when the token has never been registered via
    /// `add_token` or `initialize`. The bootstrap tokens (USDC and EURC at
    /// 6 decimals, XLM at 7) are set automatically during `initialize`;
    /// legacy deployments are backfilled by `migrate` (Issue #1070).
    ///
    /// Access: Anyone
    pub fn get_token_decimals(env: Env, token: Address) -> Option<u32> {
        env.storage()
            .persistent()
            .get(&crate::storage::DataKey::TokenDecimals(token))
    }

    /// Issue #1069: compare `token`'s registered decimals against what it
    /// reports via `decimals()` right now. `initialize`'s bootstrap tokens
    /// (USDC, EURC at 6; XLM at 7) are registered without ever being
    /// checked against the token itself — unlike `add_token`, which always
    /// validates. On Stellar Mainnet, classic-asset SACs (including real
    /// USDC/EURC) report 7 decimals, so a real deployment is likely already
    /// diverged for USDC/EURC specifically; see docs/token-safety.md's
    /// "Known limitations". This lets any off-chain monitor detect that
    /// divergence instead of it being silently assumed away. A `None` in
    /// either field of the result means that side couldn't be determined
    /// (not approved yet, or the token can't currently answer `decimals()`)
    /// — it does not by itself indicate a mismatch.
    ///
    /// Access: Anyone
    pub fn audit_token_decimals(env: Env, token: Address) -> token_safety::TokenDecimalsAudit {
        token_safety::audit_token_decimals(&env, &token)
    }

    /// Issue #1069: correct an *already-approved* token's registered
    /// decimals to match a value re-validated against the token's own
    /// `decimals()` — the same check `add_token` applies when a token is
    /// first approved. Exists for tokens approved before that validation
    /// existed, most notably `initialize`'s bootstrap tokens (see
    /// `audit_token_decimals` above for why those are likely wrong on a
    /// real deployment). Does not approve a new token, move any funds, or
    /// retroactively change any existing invoice's stored `amount` — it
    /// only changes the minimum-amount validation applied to invoices
    /// submitted *after* this call, in `token`.
    ///
    /// # Errors
    /// * `Unauthorized` if caller is not admin, or if `token` is not
    ///   currently approved.
    /// * `TokenDecimalsUnavailable` / `InvalidTokenDecimals` if `decimals`
    ///   does not match what the token itself reports.
    ///
    /// Access: Admin only
    pub fn correct_token_decimals(
        env: Env,
        token: Address,
        decimals: u32,
    ) -> Result<(), ContractError> {
        require_admin(&env)?;
        if !is_approved_token(&env, &token) {
            return Err(ContractError::Unauthorized);
        }
        check_rate_limit(&env, "correct_token_decimals", DEFAULT_RATE_LIMIT_LEDGERS)?;
        token_safety::validate_token_decimals(&env, &token, decimals)?;

        let old_decimals = env
            .storage()
            .persistent()
            .get(&crate::storage::DataKey::TokenDecimals(token.clone()));

        record_admin_action(&env, "correct_token_decimals");
        env.storage().persistent().set(
            &crate::storage::DataKey::TokenDecimals(token.clone()),
            &decimals,
        );

        let updated_by = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        env.events().publish(
            (Symbol::new(&env, "token_decimals_corrected"), token.clone()),
            TokenDecimalsCorrected {
                token,
                old_decimals: old_decimals.unwrap_or(decimals),
                new_decimals: decimals,
                updated_by,
            },
        );
        Ok(())
    }

    /// Issue #1072: amount of `token` escrowed for `recipient` because their
    /// trustline was frozen when a payout or refund was due.
    ///
    /// Access: Anyone
    pub fn get_pending_payout(env: Env, recipient: Address, token: Address) -> i128 {
        token_safety::pending_payout(&env, &recipient, &token)
    }

    /// Issue #1364: why `(recipient, token)`'s pending payout (if any) is
    /// owed, broken down by reason. Sums to `get_pending_payout(recipient,
    /// token)` exactly; `get_pending_payout`/`claim_pending_payout` are
    /// unchanged by this view. An empty `Vec` means nothing is pending for
    /// this pair. Bounded (at most 5 reasons exist); never mutates storage.
    ///
    /// Access: Anyone
    pub fn get_pending_refund_breakdown(
        env: Env,
        recipient: Address,
        token: Address,
    ) -> Vec<(token_safety::PayoutReason, i128)> {
        token_safety::pending_payout_breakdown(&env, &recipient, &token)
    }

    /// Issue #1072: withdraw an escrowed payout once `recipient`'s trustline
    /// is authorized again.
    ///
    /// # Arguments
    /// * `env` — host environment
    /// * `recipient` — address the payout was escrowed for
    /// * `token` — token the payout is denominated in
    ///
    /// # Returns
    /// * `Ok(amount)` — the amount transferred to `recipient`
    ///
    /// # Errors
    /// * `NothingToClaim` if nothing is escrowed for `(recipient, token)`
    /// * `AccountFrozen` while `recipient` is still deauthorized
    /// * `InsufficientContractBalance` if an issuer clawback left the
    ///   contract unable to cover it
    /// * `ContractPaused` / `Reentrancy`
    ///
    /// The escrow entry is left intact on every error path.
    ///
    /// Access: `recipient` (require_auth)
    pub fn claim_pending_payout(
        env: Env,
        recipient: Address,
        token: Address,
    ) -> Result<i128, ContractError> {
        lock_reentrancy(&env)?;
        if is_paused(&env) {
            unlock_reentrancy(&env);
            return Err(ContractError::ContractPaused);
        }
        recipient.require_auth();
        let amount = token_safety::claim_pending(&env, &recipient, &token)?;
        unlock_reentrancy(&env);
        Ok(amount)
    }

    // ------------------------------------------------------------
    // pause / unpause (emergency controls)
    // ------------------------------------------------------------
/// `pause` contract entry point.
///
/// # Arguments
/// * `env` — host environment
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn pause(env: Env) -> Result<(), ContractError> {
        require_admin(&env)?;
        record_admin_action(&env, "pause");

        set_paused(&env, true);
        env.events().publish(
            (Symbol::new(&env, "paused"),),
            ContractPaused {
                timestamp: env.ledger().timestamp(),
            },
        );
        Ok(())
    }

/// `unpause` contract entry point.
///
/// # Arguments
/// * `env` — host environment
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn unpause(env: Env) -> Result<(), ContractError> {
        require_admin(&env)?;
        record_admin_action(&env, "unpause");

        set_paused(&env, false);
        env.events().publish(
            (Symbol::new(&env, "unpaused"),),
            ContractUnpaused {
                timestamp: env.ledger().timestamp(),
            },
        );
        Ok(())
    }

    // ------------------------------------------------------------
    // Multi-sig admin (Issue #124 / #641)
    // ------------------------------------------------------------
    // Threshold-gated alternative to the single-admin pause/unpause/
    // remove_token/update_fee_rate/update_max_discount calls above: once
    // bootstrapped, critical admin actions can instead be routed through
    // propose_*/sign_proposal/execute_proposal, requiring `threshold`
    // distinct signers to agree. The existing single-admin entry points
    // above are unaffected — this is an additive authorization path.

    /// Bootstrap the multisig admin signer set and approval threshold.
    /// Access: Admin only (one-time; see `multisig::initialize`)
    pub fn initialize_multisig_admin(
        env: Env,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), ContractError> {
        multisig::initialize(&env, signers, threshold)
    }

    /// Returns the configured multisig admin signer set / threshold, if bootstrapped.
    /// Access: Anyone
    pub fn get_multisig_admin(env: Env) -> Option<multisig::MultisigAdmin> {
        env.storage().instance().get(&DataKey::MultisigAdmin)
    }

    /// Returns a stored multisig proposal by id, if any.
    /// Access: Anyone
    pub fn get_multisig_proposal(env: Env, proposal_id: u64) -> Option<multisig::MultisigProposal> {
        env.storage()
            .persistent()
            .get(&DataKey::MultisigProposal(proposal_id))
    }

    /// Propose pausing the contract via the multisig flow.
    /// Access: configured multisig signer only
    pub fn propose_pause(env: Env, proposer: Address) -> Result<u64, ContractError> {
        multisig::propose(&env, &proposer, multisig::AdminAction::Pause)
    }

    /// Propose unpausing the contract via the multisig flow.
    /// Access: configured multisig signer only
    pub fn propose_unpause(env: Env, proposer: Address) -> Result<u64, ContractError> {
        multisig::propose(&env, &proposer, multisig::AdminAction::Unpause)
    }

    /// Propose removing a token from the approved-token allowlist via the multisig flow.
    /// Access: configured multisig signer only
    pub fn propose_remove_token(
        env: Env,
        proposer: Address,
        token: Address,
    ) -> Result<u64, ContractError> {
        multisig::propose(&env, &proposer, multisig::AdminAction::RemoveToken(token))
    }

    /// Propose a new protocol fee rate via the multisig flow.
    /// Access: configured multisig signer only
    pub fn propose_set_fee_rate(
        env: Env,
        proposer: Address,
        rate: u32,
    ) -> Result<u64, ContractError> {
        validate_fee_rate(rate)?;
        multisig::propose(&env, &proposer, multisig::AdminAction::SetFeeRate(rate))
    }

    /// Propose a new maximum discount rate via the multisig flow.
    /// Access: configured multisig signer only
    pub fn propose_set_max_discount(
        env: Env,
        proposer: Address,
        rate: u32,
    ) -> Result<u64, ContractError> {
        validate_max_discount(rate)?;
        multisig::propose(&env, &proposer, multisig::AdminAction::SetMaxDiscount(rate))
    }

    /// Propose replacing the multisig signer set / threshold via the multisig flow.
    /// Access: configured multisig signer only
    pub fn propose_update_multisig(
        env: Env,
        proposer: Address,
        new_signers: Vec<Address>,
        new_threshold: u32,
    ) -> Result<u64, ContractError> {
        multisig::propose(
            &env,
            &proposer,
            multisig::AdminAction::UpdateMultisig(new_signers, new_threshold),
        )
    }

    /// Propose rotating `old_signer` out for `new_signer` via the multisig
    /// flow. Executing this proposal schedules the swap behind a timelock
    /// (see `finalize_signer_rotation`) rather than applying it
    /// immediately (Issue #640).
    /// Access: configured multisig signer only
    pub fn propose_rotate_signer(
        env: Env,
        proposer: Address,
        old_signer: Address,
        new_signer: Address,
    ) -> Result<u64, ContractError> {
        multisig::propose(
            &env,
            &proposer,
            multisig::AdminAction::RotateSigner(old_signer, new_signer),
        )
    }

    /// Returns the currently scheduled signer rotation, if any (Issue #640).
    /// Access: Anyone
    pub fn get_pending_signer_rotation(env: Env) -> Option<multisig::PendingRotation> {
        env.storage()
            .instance()
            .get(&DataKey::PendingSignerRotation)
    }

    /// Finalize a scheduled signer rotation once its timelock has elapsed,
    /// swapping a compromised or departing signer's key in the multisig
    /// signer set without a contract upgrade (Issue #640).
    /// Access: configured multisig signer only
    pub fn finalize_signer_rotation(env: Env, caller: Address) -> Result<(), ContractError> {
        let rotation = multisig::finalize_rotation(&env, &caller)?;
        env.events().publish(
            (Symbol::new(&env, "signer_rotation_finalized"),),
            SignerRotationFinalized {
                old_signer: rotation.old_signer,
                new_signer: rotation.new_signer,
            },
        );
        Ok(())
    }

    /// Cancel a pending signer rotation before it takes effect — the
    /// reaction mechanism the timelock exists to enable if a scheduled
    /// rotation looks malicious or mistaken (Issue #640).
    /// Access: configured multisig signer only
    pub fn cancel_signer_rotation(env: Env, caller: Address) -> Result<(), ContractError> {
        let rotation = multisig::cancel_rotation(&env, &caller)?;
        env.events().publish(
            (Symbol::new(&env, "signer_rotation_cancelled"),),
            SignerRotationCancelled {
                old_signer: rotation.old_signer,
                new_signer: rotation.new_signer,
            },
        );
        Ok(())
    }

    /// Approve a pending multisig proposal.
    /// Access: configured multisig signer only
    pub fn sign_proposal(env: Env, signer: Address, proposal_id: u64) -> Result<(), ContractError> {
        multisig::sign(&env, &signer, proposal_id)
    }

    /// Execute a multisig proposal once its approval threshold has been
    /// met, applying the action it authorized.
    /// Access: configured multisig signer only
    pub fn execute_proposal(
        env: Env,
        caller: Address,
        proposal_id: u64,
    ) -> Result<(), ContractError> {
        let action = multisig::execute(&env, &caller, proposal_id)?;
        match action {
            multisig::AdminAction::Pause => {
                set_paused(&env, true);
                env.events().publish(
                    (Symbol::new(&env, "paused"),),
                    ContractPaused {
                        timestamp: env.ledger().timestamp(),
                    },
                );
            }
            multisig::AdminAction::Unpause => {
                set_paused(&env, false);
                env.events().publish(
                    (Symbol::new(&env, "unpaused"),),
                    ContractUnpaused {
                        timestamp: env.ledger().timestamp(),
                    },
                );
            }
            multisig::AdminAction::RemoveToken(token) => {
                env.storage()
                    .persistent()
                    .set(&StorageKey::ApprovedToken(token.clone()), &false);
                let list: Vec<Address> = env
                    .storage()
                    .persistent()
                    .get(&DataKey::TokenList)
                    .unwrap_or(Vec::new(&env));
                let mut pruned: Vec<Address> = Vec::new(&env);
                for t in list.iter() {
                    if t != token {
                        pruned.push_back(t);
                    }
                }
                env.storage().persistent().set(&DataKey::TokenList, &pruned);
                env.events().publish(
                    (Symbol::new(&env, "token_removed"), token.clone()),
                    TokenRemoved { token },
                );
            }
            multisig::AdminAction::SetFeeRate(rate) => {
                validate_fee_rate(rate)?;
                let old_rate: u32 = env
                    .storage()
                    .instance()
                    .get(&StorageKey::FeeRate)
                    .unwrap_or(0);
                env.storage().instance().set(&StorageKey::FeeRate, &rate);
                let pn = Symbol::new(&env, "protocol_fee_rate_bps");
                env.events().publish(
                    (
                        Symbol::new(&env, "parameter_updated"),
                        pn.clone(),
                        caller.clone(),
                    ),
                    ParameterUpdated {
                        param_name: pn,
                        old_value: old_rate as i128,
                        new_value: rate as i128,
                        updated_by: caller.clone(),
                    },
                );
            }
            multisig::AdminAction::SetMaxDiscount(rate) => {
                validate_max_discount(rate)?;
                let old_rate: u32 = env
                    .storage()
                    .instance()
                    .get(&StorageKey::MaxDiscountRate)
                    .unwrap_or(0);
                env.storage()
                    .instance()
                    .set(&StorageKey::MaxDiscountRate, &rate);
                let pn = Symbol::new(&env, "max_discount_rate_bps");
                env.events().publish(
                    (
                        Symbol::new(&env, "parameter_updated"),
                        pn.clone(),
                        caller.clone(),
                    ),
                    ParameterUpdated {
                        param_name: pn,
                        old_value: old_rate as i128,
                        new_value: rate as i128,
                        updated_by: caller.clone(),
                    },
                );
            }
            multisig::AdminAction::UpdateMultisig(new_signers, new_threshold) => {
                if !multisig::is_valid_config(&new_signers, new_threshold) {
                    return Err(ContractError::InvalidMultisigConfig);
                }
                let updated = multisig::MultisigAdmin {
                    signers: new_signers,
                    threshold: new_threshold,
                };
                env.storage()
                    .instance()
                    .set(&DataKey::MultisigAdmin, &updated);
            }
            multisig::AdminAction::RotateSigner(old_signer, new_signer) => {
                let rotation =
                    multisig::schedule_rotation(&env, old_signer.clone(), new_signer.clone())?;
                env.events().publish(
                    (Symbol::new(&env, "signer_rotation_scheduled"),),
                    SignerRotationScheduled {
                        old_signer,
                        new_signer,
                        effective_at: rotation.effective_at,
                    },
                );
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------
    // upgrade (Issue #48, #539)
    // ------------------------------------------------------------
/// Upgrade the contract to a new WASM hash.
///
/// # Arguments
/// * `env` — host environment
/// * `new_wasm_hash` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(&env, "upgrade", UPGRADE_COOLDOWN_LEDGERS)?;
        record_admin_action(&env, "upgrade");

        let admin = get_admin(&env).ok_or(ContractError::Unauthorized)?;

        // Issue #1082: Reject the upgrade if any live persistent storage entry
        // that carries TTL-managed data (InvoiceCore, InvoiceMetadata, FundQueue,
        // FundQueueOpenedAt, QueueResolution) has a remaining TTL below the
        // minimum safety threshold.  This prevents an upgrade from silently
        // proceeding while critical data is on the verge of expiry, which would
        // cause data loss in the new WASM without any on-chain indication.
        crate::storage::validate_ttl_fields_pre_upgrade(&env)?;

        // Issue #539: Actually perform the upgrade via the Soroban deployer.
        env.deployer()
            .update_current_contract_wasm(new_wasm_hash.clone());

        env.events().publish(
            (Symbol::new(&env, "upgraded"), admin.clone()),
            ContractUpgraded {
                admin,
                new_wasm_hash,
                timestamp: env.ledger().timestamp(),
            },
        );

        Ok(())
    }

    /// Return up to `limit` most recent executed admin actions, newest
    /// first, so admin activity can be reviewed on-chain (e.g. by SCF
    /// reviewers or the community) without replaying the full event log
    /// (Issue #645). Capped at `ADMIN_ACTION_LOG_CAPACITY` entries.
    /// Access: Anyone
    pub fn get_recent_admin_actions(env: Env, limit: u32) -> Vec<AdminActionRecord> {
        access::get_recent_admin_actions(&env, limit)
    }

    // Issue #539: Return the current on-chain storage schema version.
    /// `get_storage_version` contract entry point.
///
/// Access: Anyone
pub fn get_storage_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&crate::storage::DataKey::StorageVersion)
            .unwrap_or(1)
    }

    // Issue #539: Migrate storage from an older schema version to the current
    // version. Can only be called by admin. This allows incremental storage
    // layout changes to be applied atomically after an upgrade.
    //
    // Issue #859 documented exemption (no rate limit): storage migrations are
    // one-shot, version-gated (a second call at the current version is a
    // no-op) ops that typically must run *immediately* after an upgrade —
    // clamping them to the upgrade cooldown would block time-critical
    // post-upgrade repairs. Every call is already audited via
    // `record_admin_action` and gated by `require_admin`.
    pub fn migrate(env: Env) -> Result<u32, ContractError> {
        require_admin(&env)?;
        record_admin_action(&env, "migrate");

        let current: u32 = env
            .storage()
            .instance()
            .get(&crate::storage::DataKey::StorageVersion)
            .unwrap_or(1);

        if current >= crate::constants::CURRENT_STORAGE_VERSION {
            return Ok(current);
        }

        // Add migration steps here as the storage schema evolves.
        // Example for v1 → v2:
        // if current < 2 {
        //     // migrate from v1 to v2
        // }

        // v3 (Issue #1070): submit/batch/convert no longer fall back to 6
        // decimals. Backfill the bootstrap tokens with the precision they
        // were effectively using so legacy deployments keep working. Only
        // missing entries are written; existing values are never changed.
        if current < 3 {
            if let Some(config) = crate::storage::get_config(&env) {
                for (token, decimals) in [
                    (config.usdc_sac_address, 6_u32),
                    (config.eurc_sac_address, 6_u32),
                    (config.xlm_sac_address, 7_u32),
                ] {
                    let key = crate::storage::DataKey::TokenDecimals(token);
                    if !env.storage().persistent().has(&key) {
                        env.storage().persistent().set(&key, &decimals);
                    }
                }
            }
        }

        env.storage().instance().set(
            &crate::storage::DataKey::StorageVersion,
            &crate::constants::CURRENT_STORAGE_VERSION,
        );

        env.events().publish(
            (Symbol::new(&env, "migrated"),),
            (
                current,
                crate::constants::CURRENT_STORAGE_VERSION,
                env.ledger().timestamp(),
            ),
        );

        Ok(crate::constants::CURRENT_STORAGE_VERSION)
    }

    // ------------------------------------------------------------
    // rehearse_rollback (Issue #1083)
    // ------------------------------------------------------------
    /// Dry-run rollback-safety rehearsal for the invoice storage layout.
    ///
    /// Samples the most-recent `ROLLBACK_SAMPLE_SIZE` invoice IDs and
    /// verifies that each one satisfies the *rollback-safe invariant*:
    ///
    /// ```text
    /// Invoice(id) present  OR  (InvoiceCore(id) AND InvoiceMetadata(id)) both present
    /// ```
    ///
    /// An invoice with only one half of the split format (orphaned entry)
    /// would be invisible to a v1 (pre-split) WASM after rollback.  This
    /// function detects such entries **before** a rollback is executed so
    /// the admin can repair them first.
    ///
    /// The function is **read-only** — it never modifies storage.  Calling
    /// it is safe at any time; there are no side-effects other than the
    /// emitted event.
    ///
    /// # Returns
    ///
    /// * `Ok(RollbackRehearsalReport)` — all sampled invoices satisfy the
    ///   invariant; a rollback is safe from a storage-completeness
    ///   perspective.
    /// * `Err(RollbackUnsafe)` — at least one orphaned entry was found;
    ///   **do not roll back** until entries are repaired.
    ///
    /// # Access
    ///
    /// Admin only (not rate-limited — this is a read-only diagnostic that
    /// must be callable immediately before a rollback without cooldown
    /// friction, similar to `migrate`).
    pub fn rehearse_rollback(
        env: Env,
    ) -> Result<crate::events::RollbackRehearsalReport, ContractError> {
        require_admin(&env)?;
        record_admin_action(&env, "rehearse_rollback");

        let admin = get_admin(&env).ok_or(ContractError::Unauthorized)?;

        // Run the pure storage-completeness check.
        let report = crate::storage::check_rollback_safety(&env)?;

        // Emit an auditable on-chain event regardless of outcome.
        // (check_rollback_safety only returns Ok when rollback_safe==true,
        //  so if we reach here the rehearsal passed.)
        env.events().publish(
            (Symbol::new(&env, "rollback_rehearsal"), admin.clone()),
            RollbackRehearsalCompleted {
                admin,
                report: report.clone(),
                timestamp: env.ledger().timestamp(),
            },
        );

        Ok(report)
    }

/// Update the fee tier configuration. Admin or governance only.
///
/// # Arguments
/// * `env` — host environment
/// * `tiers` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn update_fee_tiers(env: Env, tiers: Vec<(i128, u32)>) -> Result<(), ContractError> {
        require_admin(&env)?;
        // Issue #1061: reject a tier configuration larger than the declared
        // budget before it is stored. `effective_fee_rate` walks the whole list
        // on every settlement, so this keeps `mark_paid`'s per-invocation cost
        // bounded regardless of what governance supplies. Checked after
        // `require_admin` so authorization still takes precedence.
        if tiers.len() > MAX_FEE_TIERS {
            return Err(ContractError::TooManyFeeTiers);
        }
        for (_, rate) in tiers.iter() {
            validate_fee_rate(rate)?;
        }
        check_rate_limit(&env, "update_fee_tiers", ECONOMIC_PARAM_COOLDOWN_LEDGERS)?;
        record_admin_action(&env, "update_fee_tiers");
        let admin = get_admin(&env).ok_or(ContractError::Unauthorized)?;

        env.storage().instance().set(&StorageKey::FeeTiers, &tiers);

        env.events().publish(
            (Symbol::new(&env, "fee_tiers_updated"), admin.clone()),
            tiers.len(),
        );

        Ok(())
    }

    /// Return the configured fee tiers.
    /// Access: Anyone
    pub fn get_fee_tiers(env: Env) -> Vec<(i128, u32)> {
        env.storage()
            .instance()
            .get(&StorageKey::FeeTiers)
            .unwrap_or(Vec::new(&env))
    }

    /// Compute the effective fee rate (in basis points) for a given invoice amount.
    /// Falls back to the flat FeeRate when no tiers are configured.
    fn effective_fee_rate(env: &Env, invoice_amount: i128) -> u32 {
        let tiers: Vec<(i128, u32)> = env
            .storage()
            .instance()
            .get(&StorageKey::FeeTiers)
            .unwrap_or(Vec::new(env));

        if !tiers.is_empty() {
            // Tiers are stored sorted ascending by min_amount.
            // Walk backwards to find the last tier whose min_amount <= invoice_amount.
            let mut best_rate: u32 = 0;
            for i in 0..tiers.len() {
                let (min_amount, rate) = tiers.get(i).unwrap();
                if invoice_amount >= min_amount {
                    best_rate = rate;
                }
            }
            best_rate
        } else {
            env.storage()
                .instance()
                .get(&StorageKey::FeeRate)
                .unwrap_or(0)
        }
    }

    // ------------------------------------------------------------
    // get_contract_stats (read-only view)
    // ------------------------------------------------------------
    /// Access: Anyone
    pub fn get_contract_stats(env: Env) -> ContractStats {
        get_contract_stats(&env)
    }

    // ------------------------------------------------------------
    // Pause state (read-only view)
    // ------------------------------------------------------------
    /// Whether the contract is currently paused. Complements
    /// `get_protocol_status` for callers that only need the flag.
    /// Access: Anyone
    pub fn is_paused(env: Env) -> bool {
        crate::invoice::is_paused(&env)
    }

    // ------------------------------------------------------------
    // get_protocol_status (read-only view — Issue #775)
    // ------------------------------------------------------------
    /// Operationally-relevant protocol state in one call, for public
    /// incident transparency ("is it paused, and why"). Safe to expose
    /// publicly; the indexer mirrors this at `GET /protocol-status`.
    ///
    /// Access: Anyone
    pub fn get_protocol_status(env: Env) -> ProtocolStatus {
        let admin = get_admin(&env).unwrap_or_else(|| env.current_contract_address());

        let multisig: Option<multisig::MultisigAdmin> =
            env.storage().instance().get(&DataKey::MultisigAdmin);
        let (multisig_configured, multisig_threshold, multisig_signer_count) = match multisig {
            Some(m) => (true, m.threshold, m.signers.len()),
            None => (false, 0u32, 0u32),
        };

        // Count tripped oracle circuit breakers across every feed type and
        // every allowlisted token. `is_oracle_circuit_tripped` is a plain
        // storage read (sticky flag), so this stays a cheap, non-erroring view.
        let tokens: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::TokenList)
            .unwrap_or_else(|| Vec::new(&env));
        let feed_types = [
            OracleFeedType::Price,
            OracleFeedType::Identity,
            OracleFeedType::Credit,
        ];
        let mut oracle_circuits_tripped: u32 = 0;
        for feed_type in feed_types.iter() {
            for token in tokens.iter() {
                if oracle_registry::is_oracle_circuit_tripped(&env, *feed_type, &token) {
                    oracle_circuits_tripped += 1;
                }
            }
        }

        ProtocolStatus {
            paused: is_paused(&env),
            last_pause_timestamp: get_last_pause_timestamp(&env),
            admin,
            multisig_configured,
            multisig_threshold,
            multisig_signer_count,
            oracle_circuit_tripped: oracle_circuits_tripped > 0,
            oracle_circuits_tripped,
        }
    }

    // ------------------------------------------------------------
    // list_invoices_by_submitter (Paginated)
    // ------------------------------------------------------------
    /// Access: Anyone
    pub fn list_invoices_by_submitter(
        env: Env,
        submitter: Address,
        page: u32,
        page_size: u32,
    ) -> Vec<Invoice> {
        let page_size = page_size.min(50);
        let invoice_ids = get_submitter_invoices(&env, &submitter);
        let total_invoices = invoice_ids.len();

        let start = page.saturating_mul(page_size);
        if start >= total_invoices {
            return Vec::new(&env);
        }

        let end = start.saturating_add(page_size).min(total_invoices);
        let mut result = Vec::new(&env);

        for i in start..end {
            if let Some(id) = invoice_ids.get(i) {
                // Issue #1167: skip a dangling index entry rather than trapping
                // the whole read-only query via load_invoice's
                // `expect("invoice not found")`. The paginated views cannot
                // surface a ContractError, so skipping is the fail-soft path.
                if let Some(invoice) = try_load_invoice(&env, id) {
                    result.push_back(invoice);
                }
            }
        }

        result
    }

    // ------------------------------------------------------------
    // list_invoices_by_lp (Paginated)
    // ------------------------------------------------------------
    /// Access: Anyone
    pub fn list_invoices_by_lp(env: Env, lp: Address, page: u32, page_size: u32) -> Vec<Invoice> {
        let page_size = page_size.min(50);
        let invoice_ids = get_lp_invoices(&env, &lp);
        let total_invoices = invoice_ids.len();

        let start = page.saturating_mul(page_size);
        if start >= total_invoices {
            return Vec::new(&env);
        }

        let end = start.saturating_add(page_size).min(total_invoices);
        let mut result = Vec::new(&env);

        for i in start..end {
            if let Some(id) = invoice_ids.get(i) {
                // Issue #1167: skip a dangling index entry rather than trapping
                // the whole read-only query via load_invoice's
                // `expect("invoice not found")`. The paginated views cannot
                // surface a ContractError, so skipping is the fail-soft path.
                if let Some(invoice) = try_load_invoice(&env, id) {
                    result.push_back(invoice);
                }
            }
        }

        result
    }

    // ------------------------------------------------------------
    // submit_invoice (NOW TOKEN-AWARE)
    // ------------------------------------------------------------
    /// Access: Submitter only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// Starts the lifecycle in `Pending` with `amount_funded == amount_paid == 0` [ST-1].
    pub fn submit_invoice(
        env: Env,
        freelancer: Address,
        payer: Address,
        amount: i128,
        due_date: u64,
        discount_rate: u32,
        token: Address,
        referral_code: ReferralCode,
    ) -> Result<u64, ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        require_submitter(&env, &freelancer)?;

        if freelancer == payer {
            return Err(ContractError::SelfInvoice);
        }

        if discount_rate == 0 || discount_rate > crate::constants::MAX_DISCOUNT_RATE {
            return Err(ContractError::InvalidDiscountRate);
        }

        // Issue #655: staged mainnet rollout — reject invoices above the
        // governance-configured per-invoice cap. 0 = uncapped (default).
        let max_invoice_amount = get_max_invoice_amount(&env);
        if max_invoice_amount > 0 && amount > max_invoice_amount {
            return Err(ContractError::MaxInvoiceAmountExceeded);
        }

        // token validation
        if !is_approved_token(&env, &token) {
            return Err(ContractError::Unauthorized);
        }

        // Issue #1051: the amount floor is enforced solely through the token's
        // *registered* decimal precision, which fails closed with
        // `TokenDecimalsNotConfigured` when absent. The former decimals-blind
        // pre-check (`validate_invoice_terms`, hardcoded 6-decimal floor) has
        // been removed: it compared the amount against an assumed scale and so
        // weakened precision — for a 7-decimal asset it under-enforced the
        // floor by 10x — had it ever run without this token-aware check after it.
        validate_invoice_terms_with_token(&env, amount, due_date, discount_rate, &token)?;

        let id = next_invoice_id(&env)?;

        // Capture the freelancer's reputation score at submission time
        let submitter_reputation = get_payer_score(&env, &freelancer);

        let invoice = Invoice {
            id,
            freelancer: freelancer.clone(),
            payer,
            token,
            amount,
            due_date: due_date.try_into().unwrap(),
            discount_rate,
            status: InvoiceStatus::Pending,
            funder: None,
            funded_at: None,
            amount_funded: 0,
            amount_paid: 0,
            referral_code: referral_code.clone(),
            submitter_reputation,
        };

        save_invoice(&env, &invoice);

        // Update submitter index
        add_invoice_to_submitter(&env, &freelancer, id);

        // Increment total invoices counter
        increment_total_invoices(&env);

        // Increment detailed reputation invoices_submitted count
        increment_invoices_submitted(&env, &freelancer);

        env.events().publish(
            (
                Symbol::new(&env, "submitted"),
                invoice.id,
                invoice.freelancer.clone(),
                invoice.payer.clone(),
            ),
            InvoiceSubmitted {
                invoice_id: invoice.id,
                freelancer: invoice.freelancer.clone(),
                payer: invoice.payer.clone(),
                token: invoice.token.clone(),
                amount: invoice.amount,
                due_date: u64::from(invoice.due_date),
                discount_rate: invoice.discount_rate,
                referral_code: referral_code.clone(),
                status: invoice.status.clone(),
                timestamp: env.ledger().timestamp(),
            },
        );

        // Track referral count if provided
        record_referral(&env, &referral_code)?;

        Ok(id)
    }

    // ------------------------------------------------------------
    // update_invoice
    // ------------------------------------------------------------
    /// Access: Submitter only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Pending -> Pending` only; terms can change only while nothing is funded [ST-1]. The
    /// `Expired` write on the error path is rolled back [NE-4].
    pub fn update_invoice(
        env: Env,
        freelancer: Address,
        invoice_id: u64,
        amount: i128,
        due_date: u64,
        discount_rate: u32,
    ) -> Result<(), ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;
        require_submitter_by_id(&env, &freelancer, invoice_id)?;

        if invoice.status == InvoiceStatus::Pending
            && env.ledger().timestamp() >= u64::from(invoice.due_date)
        {
            invoice.status = InvoiceStatus::Expired;
            save_invoice(&env, &invoice);
            return Err(ContractError::InvoiceExpired);
        }

        match invoice.status {
            InvoiceStatus::Pending => {}
            InvoiceStatus::PartiallyFunded | InvoiceStatus::Funded => {
                return Err(ContractError::AlreadyFunded)
            }
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }

        // Issue #489 / #1051: validate with token-aware minimum so updating
        // cannot push the amount below the token-specific floor (e.g. XLM).
        // The former decimals-blind pre-check (`validate_invoice_terms`, a
        // hardcoded 6-decimal floor) has been removed: it weakened precision
        // by comparing the amount against an assumed scale instead of the
        // token's registered decimals, which fail closed.
        validate_invoice_terms_with_token(&env, amount, due_date, discount_rate, &invoice.token)?;

        invoice.amount = amount;
        invoice.due_date = due_date.try_into().unwrap();
        invoice.discount_rate = discount_rate;

        save_invoice(&env, &invoice);

        env.events().publish(
            (
                Symbol::new(&env, "updated"),
                invoice.id,
                invoice.freelancer.clone(),
                invoice.payer.clone(),
            ),
            InvoiceUpdated {
                invoice_id: invoice.id,
                freelancer: invoice.freelancer.clone(),
                payer: invoice.payer.clone(),
                token: invoice.token.clone(),
                amount: invoice.amount,
                due_date: u64::from(invoice.due_date),
                discount_rate: invoice.discount_rate,
                status: invoice.status.clone(),
            },
        );

        Ok(())
    }

    // ------------------------------------------------------------
    // convert_invoice_token
    // ------------------------------------------------------------
    /// Access: Submitter only
    pub fn convert_invoice_token(
        env: Env,
        freelancer: Address,
        invoice_id: u64,
        new_token: Address,
    ) -> Result<(), ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;
        require_submitter_by_id(&env, &freelancer, invoice_id)?;

        // Only allowed in Pending state
        if invoice.status != InvoiceStatus::Pending {
            match invoice.status {
                InvoiceStatus::PartiallyFunded | InvoiceStatus::Funded => {
                    return Err(ContractError::AlreadyFunded)
                }
                InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
                _ => return Err(ContractError::Unauthorized), // Generic unauthorized for other states
            }
        }

        // Check if invoice is expired (mirroring update_invoice logic)
        if env.ledger().timestamp() >= u64::from(invoice.due_date) {
            invoice.status = InvoiceStatus::Expired;
            save_invoice(&env, &invoice);
            return Err(ContractError::InvoiceExpired);
        }

        // New token must be in the allowlist
        if !is_approved_token(&env, &new_token) {
            return Err(ContractError::Unauthorized);
        }
        // Issue #1070: and must have registered decimals.
        token_safety::registered_token_decimals(&env, &new_token)?;

        let old_token = invoice.token.clone();
        invoice.token = new_token.clone();

        save_invoice(&env, &invoice);

        env.events().publish(
            (Symbol::new(&env, "token_changed"), invoice_id),
            InvoiceTokenChanged {
                invoice_id,
                old_token,
                new_token,
            },
        );

        Ok(())
    }

    // ------------------------------------------------------------
    // submit_invoices_batch
    // ------------------------------------------------------------
    /// Access: Submitter only (every distinct `freelancer` in the batch must authorize)
    ///
    /// # Atomicity (audited, Issue: batch partial-failure)
    /// The batch is **all-or-nothing**. Any `Err` returned from this function
    /// makes the whole contract invocation fail, and the Soroban host discards
    /// every storage write and event made earlier in the same invocation. So a
    /// failure on invoice N leaves no invoice, submitter-index entry,
    /// `total_invoices`/`invoices_submitted` increment, referral count or ID
    /// allocation from invoices `0..N`. There is no partial-success result:
    /// the call returns either one ID per input invoice (in input order) or an
    /// error. Callers must not parse a failed call for "which succeeded".
    ///
    /// # Per-invoice validation
    /// Each entry is held to the same rules as [`Self::submit_invoice`]:
    /// self-invoice, discount-rate cap, governance `max_invoice_amount` cap,
    /// approved token, token-decimals-aware amount floor, and due-date window.
    /// Errors are those of `submit_invoice`, plus `BatchTooLarge` (> 10
    /// entries) and `ContractPaused`. An empty batch is a no-op returning `[]`.
    pub fn submit_invoices_batch(
        env: Env,
        invoices: Vec<InvoiceParams>,
    ) -> Result<Vec<u64>, ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if invoices.len() > 10 {
            return Err(ContractError::BatchTooLarge);
        }

        // Read once; the cap cannot change mid-invocation.
        let max_invoice_amount = get_max_invoice_amount(&env);

        let mut authenticated_freelancers: Vec<Address> = Vec::new(&env);
        let mut ids = Vec::new(&env);
        for params in invoices.iter() {
            if !authenticated_freelancers.contains(&params.freelancer) {
                require_submitter(&env, &params.freelancer)?;
                authenticated_freelancers.push_back(params.freelancer.clone());
            }

            // Parity with `submit_invoice`: these checks were previously
            // missing from the batch path, letting a batch bypass them.
            if params.freelancer == params.payer {
                return Err(ContractError::SelfInvoice);
            }

            if params.discount_rate == 0 || params.discount_rate > crate::constants::MAX_DISCOUNT_RATE
            {
                return Err(ContractError::InvalidDiscountRate);
            }

            // Issue #655: governance per-invoice cap (0 = uncapped).
            if max_invoice_amount > 0 && params.amount > max_invoice_amount {
                return Err(ContractError::MaxInvoiceAmountExceeded);
            }

            if !is_approved_token(&env, &params.token) {
                return Err(ContractError::Unauthorized);
            }

            // Issue #1051: enforce the amount floor solely through the token's
            // registered decimal precision (fails closed). The former
            // decimals-blind pre-check (`validate_invoice_terms`, hardcoded
            // 6-decimal floor) weakened precision for non-6-decimal assets.
            validate_invoice_terms_with_token(
                &env,
                params.amount,
                params.due_date,
                params.discount_rate,
                &params.token,
            )?;

            let id = next_invoice_id(&env)?;

            // Capture the freelancer's reputation score at submission time
            let submitter_reputation = get_payer_score(&env, &params.freelancer);

            let invoice = Invoice {
                id,
                freelancer: params.freelancer.clone(),
                payer: params.payer,
                token: params.token,
                amount: params.amount,
                due_date: params.due_date.try_into().unwrap(),
                discount_rate: params.discount_rate,
                status: InvoiceStatus::Pending,
                funder: None,
                funded_at: None,
                amount_funded: 0,
                amount_paid: 0,
                referral_code: params.referral_code.clone(),
                submitter_reputation,
            };

            save_invoice(&env, &invoice);

            // Update submitter index
            add_invoice_to_submitter(&env, &params.freelancer, id);

            // Increment total invoices counter
            increment_total_invoices(&env);

            // Increment detailed reputation invoices_submitted count
            // (mirrors the same call in submit_invoice so batch submission
            // does not unfairly penalise high-volume freelancers).
            increment_invoices_submitted(&env, &params.freelancer);

            env.events().publish(
                (
                    Symbol::new(&env, "submitted"),
                    invoice.id,
                    invoice.freelancer.clone(),
                    invoice.payer.clone(),
                ),
                InvoiceSubmitted {
                    invoice_id: invoice.id,
                    freelancer: invoice.freelancer.clone(),
                    payer: invoice.payer.clone(),
                    token: invoice.token.clone(),
                    amount: invoice.amount,
                    due_date: u64::from(invoice.due_date),
                    discount_rate: invoice.discount_rate,
                    referral_code: params.referral_code.clone(),
                    status: invoice.status.clone(),
                    timestamp: env.ledger().timestamp(),
                },
            );

            // Track referral count if provided
            record_referral(&env, &params.referral_code)?;

            ids.push_back(id);
        }

        Ok(ids)
    }

    /// Access: Anyone
    pub fn get_referral_stats(env: Env, code: BytesN<32>) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::ReferralCount(code))
            .unwrap_or(0)
    }

    // ================================================================
    // Issue #34: LP Priority Queue
    //
    // Design:
    //  1. Any LP calls `join_fund_queue(lp, invoice_id)` to register intent.
    //     Their current LP reputation score is snapshotted.
    //  2. Anyone can call `resolve_fund_queue(invoice_id)` to lock in the
    //     highest-score LP as the approved funder.
    //  3. `fund_invoice` checks: if a QueueResolution exists for this invoice,
    //     only the approved LP may fund it.
    //  If no LP ever joins the queue the existing first-come-first-served
    //  behaviour is preserved unchanged.
    // ================================================================

    /// Register an LP's intent to fund an invoice.
    /// The LP's current reputation score is snapshotted for ordering.
    /// Queue is kept sorted by score (descending) for O(1) resolution.
    /// Access: LP only
    pub fn join_fund_queue(env: Env, lp: Address, invoice_id: u64) -> Result<(), ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        require_lp(&env, &lp)?;

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        // Queue resolution already happened — too late to join.
        if get_queue_resolution(&env, invoice_id).is_some() {
            return Err(ContractError::NotApprovedFunder);
        }

        let invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;
        match invoice.status {
            InvoiceStatus::Pending | InvoiceStatus::PartiallyFunded => {}
            InvoiceStatus::Funded => return Err(ContractError::AlreadyFunded),
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }
        // Issue #1021: a Pending invoice past its due date is effectively
        // expired even before `expire_invoice` is called; do not queue on it.
        if env.ledger().timestamp() > u64::from(invoice.due_date) {
            return Err(ContractError::InvoiceExpired);
        }

        let mut queue = get_fund_queue(&env, invoice_id);

        // Issue #1022: bound queue growth (fail closed).
        if queue.len() >= crate::constants::MAX_FUND_QUEUE_LEN {
            return Err(ContractError::QueueFull);
        }

        // Prevent duplicate entries.
        for i in 0..queue.len() {
            if queue.get(i).unwrap().lp == lp {
                return Err(ContractError::AlreadyInQueue);
            }
        }

        let score = get_lp_score(&env, &lp);
        let new_request = LpFundRequest {
            lp: lp.clone(),
            score,
        };

        // Insert in sorted position (descending score).
        // This maintains the invariant: queue[0] always has the highest score.
        let mut insert_pos = queue.len();
        for i in 0..queue.len() {
            if queue.get(i).unwrap().score < score {
                insert_pos = i;
                break;
            }
        }

        // Issue #1095: the queue is bounded. When full, a joiner must strictly
        // outscore the lowest-scored entry (the tail, since the queue is sorted
        // descending) and displaces it; otherwise the join is rejected.
        if queue.len() >= crate::constants::MAX_FUND_QUEUE_LEN {
            let tail = queue.last().ok_or(ContractError::QueueFull)?;
            if score <= tail.score {
                return Err(ContractError::QueueFull);
            }
            queue.pop_back();
            env.events().publish(
                (Symbol::new(&env, "fund_queue_displaced"), invoice_id),
                crate::events::FundQueueEntryDisplaced {
                    invoice_id,
                    displaced_lp: tail.lp,
                    displaced_score: tail.score,
                    new_lp: lp.clone(),
                    new_score: score,
                },
            );
        }

        queue.insert(insert_pos, new_request);
        save_fund_queue(&env, invoice_id, &queue);

        // MEV mitigation (Issue #MEV-1): record the ledger when the first LP
        // joins so that `resolve_fund_queue` can enforce a minimum maturity
        // delay before locking in the winner.
        try_set_fund_queue_opened_at(&env, invoice_id);

        env.events().publish(
            (Symbol::new(&env, "fund_requested"), invoice_id, lp.clone()),
            FundRequested {
                invoice_id,
                lp,
                score,
            },
        );

        Ok(())
    }

    /// Select the highest-reputation LP from the queue as the approved funder.
    /// Returns the winning LP address.
    /// Can be called by anyone once at least one LP has joined the queue.
    ///
    /// **Optimization Note**: The queue is maintained in sorted order (descending score)
    /// by `join_fund_queue`, so the winning score is always at index 0. The cost is
    /// O(tied_count) rather than O(1), however: Issue #708's fairness fix scans the
    /// contiguous top-score prefix (`queue[0..tied_count]`) to pick uniformly among
    /// ties. That loop is bounded by the queue length — worst case (every entry tied)
    /// it reads all `MAX_FUND_QUEUE_LEN` entries — which the
    /// `queue_resolution_tie_fanout` entry in `storage::RESOURCE_ENVELOPE` declares
    /// and `tests_benchmarks.rs` measures (Issue #1058). Access: Anyone
    pub fn resolve_fund_queue(env: Env, invoice_id: u64) -> Result<Address, ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        // Already resolved.
        if let Some(approved) = get_queue_resolution(&env, invoice_id) {
            return Ok(approved);
        }

        // Issues #1019/#1021: resolution may happen long after LPs joined.
        // Re-validate the invoice at resolution time and never lock in a
        // winner for an invoice that can no longer be funded.
        let invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;
        Self::require_queueable(&env, &invoice)?;

        let queue = get_fund_queue(&env, invoice_id);
        if queue.is_empty() {
            return Err(ContractError::NotFunded); // no one in queue
        }

        // MEV mitigation (Issue #MEV-1): enforce a minimum maturity delay so
        // that all LPs have a fair window to join before the winner is locked.
        // The delay is measured in ledger sequences (not timestamps) because
        // ledger sequence is monotonically increasing and cannot be manipulated.
        //
        // Issue #1013: fail closed, not open, when this record is missing.
        // The queue checked above is non-empty, so `try_set_fund_queue_opened_at`
        // must have run when the first LP joined — `FundQueueOpenedAt` can only
        // be absent here if it was archived (TTL lapsed) or otherwise lost, not
        // because no delay was ever required. Previously a missing record fell
        // through this gate silently, letting the queue resolve immediately
        // with no MEV-mitigation wait at all; now it is rejected instead.
        let current = env.ledger().sequence();
        let opened_at = match get_fund_queue_opened_at(&env, invoice_id) {
            Some(opened_at) => opened_at,
            None => {
                env.events().publish(
                    (Symbol::new(&env, "queue_resolve_attempt"), invoice_id),
                    FundQueueResolutionAttempted {
                        invoice_id,
                        caller_ledger: 0,
                        attempted_at_ledger: current,
                        success: false,
                    },
                );
                return Err(ContractError::QueueStateArchived);
            }
        };
        if current < opened_at.saturating_add(QUEUE_DELAY_LEDGERS) {
            // Emit an attempt event so off-chain monitors can detect MEV
            // probing even on rejected calls.
            env.events().publish(
                (Symbol::new(&env, "queue_resolve_attempt"), invoice_id),
                FundQueueResolutionAttempted {
                    invoice_id,
                    caller_ledger: opened_at,
                    attempted_at_ledger: current,
                    success: false,
                },
            );
            return Err(ContractError::QueueNotMature);
        }

        // Queue is sorted by score (descending), so the highest score is at
        // index 0 — but join_fund_queue's insertion (`score < new_score`,
        // strictly less-than) breaks ties by join order, meaning the LP who
        // joins first among equal-reputation competitors always wins
        // deterministically. That's the gameable ordering the threat model
        // (docs/threat-model.md, "Add Randomness to Queue Tie-Breaking")
        // flagged as an open recommendation (Issue #708): a would-be LP with
        // knowledge of another LP's equal reputation gains nothing from
        // reputation, only from being first to submit.
        //
        // All entries tied for the top score form a contiguous prefix
        // (queue[0..tied_count]), since the queue is sorted by score alone.
        // When there's more than one, pick uniformly among them using
        // Soroban's network-seeded PRNG instead of always taking index 0.
        //
        // Issue #1019: scores are snapshotted at join time, but resolution
        // is delayed (QUEUE_DELAY_LEDGERS and beyond), so a snapshot can be
        // stale. Re-read each LP's *current* score (queue length is capped
        // by MAX_FUND_QUEUE_LEN) and pick the winner among the current
        // maximum, so a stale high snapshot cannot win.
        let mut best_score: u32 = 0;
        for i in 0..queue.len() {
            let s = get_lp_score(&env, &queue.get(i).unwrap().lp);
            if s > best_score {
                best_score = s;
            }
        }
        let mut tied: soroban_sdk::Vec<u32> = soroban_sdk::Vec::new(&env);
        for i in 0..queue.len() {
            if get_lp_score(&env, &queue.get(i).unwrap().lp) == best_score {
                tied.push_back(i);
            }
        }
        let tied_count = tied.len();
        let winner_index: u32 = if tied_count > 1 {
            // GenRange is only implemented for u64 in this soroban-sdk
            // version — generate as u64, then narrow (safe: tied.len() is
            // bounded by MAX_FUND_QUEUE_LEN).
            tied.get(env.prng().gen_range::<u64>(0..u64::from(tied.len())) as u32)
                .unwrap()
        } else {
            tied.get(0).unwrap()
        };
        let best_entry = queue
            .get(winner_index)
            .ok_or(ContractError::QueueIndexOutOfBounds)?;
        let best_lp = best_entry.lp.clone();

        save_queue_resolution(&env, invoice_id, &best_lp);

        // Issue #1027: emit FundQueueTieBroken when the winner was drawn by
        // PRNG among two or more equally-scored LPs. Lets off-chain
        // monitors measure tie frequency and per-LP tie-win rates.
        if tied_count > 1 {
            env.events().publish(
                (Symbol::new(&env, "fund_queue_tie_broken"), invoice_id),
                FundQueueTieBroken {
                    invoice_id,
                    tied_count,
                    winner_index,
                    approved_lp: best_lp.clone(),
                },
            );
        }

        // Emit resolution attempt event (successful).
        let current_ledger = env.ledger().sequence();
        env.events().publish(
            (Symbol::new(&env, "queue_resolve_attempt"), invoice_id),
            FundQueueResolutionAttempted {
                invoice_id,
                caller_ledger: get_fund_queue_opened_at(&env, invoice_id).unwrap_or(0),
                attempted_at_ledger: current_ledger,
                success: true,
            },
        );

        env.events().publish(
            (
                Symbol::new(&env, "fund_queue_resolved"),
                invoice_id,
                best_lp.clone(),
            ),
            FundQueueResolved {
                invoice_id,
                approved_lp: best_lp.clone(),
                score: best_score,
            },
        );

        Ok(best_lp)
    }

    /// Issues #1019/#1021: an invoice can only be queued/resolved while it is
    /// still fundable. Mirrors the `fund_invoice` status gate.
    fn require_queueable(env: &Env, invoice: &invoice::Invoice) -> Result<(), ContractError> {
        match invoice.status {
            InvoiceStatus::Pending | InvoiceStatus::PartiallyFunded => {}
            InvoiceStatus::Funded => return Err(ContractError::AlreadyFunded),
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }
        if env.ledger().timestamp() > u64::from(invoice.due_date) {
            return Err(ContractError::InvoiceExpired);
        }
        Ok(())
    }

    /// Issues #1020/#1021: permissionless recovery for a stuck fund queue.
    ///
    /// * Invoice no longer fundable (cancelled, expired, past due, funded,
    ///   paid, …): delete all queue state for it (bounded storage) and
    ///   return `Ok(None)`.
    /// * Invoice fundable and the approved LP has not funded within
    ///   `QUEUE_RESOLUTION_TTL_LEDGERS` of resolution (shortened to
    ///   `QUEUE_DELAY_LEDGERS` when the invoice is within
    ///   `NEAR_EXPIRY_WINDOW_SECS` of its due date): evict the stalled
    ///   winner, drop the resolution and restart the maturity window for the
    ///   remaining LPs. Returns `Ok(Some(evicted_lp))`. Evicted LPs may
    ///   rejoin later.
    /// * Otherwise `QueueNotStalled`.
    ///
    /// Moves no funds and grants no privilege beyond removing the stalled
    /// winner's exclusive right to fund, so it is safe to leave callable by
    /// anyone. Access: Anyone
    pub fn recover_fund_queue(
        env: Env,
        invoice_id: u64,
    ) -> Result<Option<Address>, ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }
        let invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;
        let queue = get_fund_queue(&env, invoice_id);
        let resolution = get_queue_resolution(&env, invoice_id);

        if queue.is_empty() && resolution.is_none() {
            return Err(ContractError::QueueNotStalled);
        }

        if Self::require_queueable(&env, &invoice).is_err() {
            clear_fund_queue_state(&env, invoice_id);
            env.events().publish(
                (Symbol::new(&env, "fund_queue_recovered"), invoice_id),
                FundQueueRecovered {
                    invoice_id,
                    evicted_lp: resolution.clone(),
                    remaining_lps: 0,
                    purged: true,
                },
            );
            return Ok(None);
        }

        let winner = resolution.ok_or(ContractError::QueueNotStalled)?;
        let resolved_at = get_queue_resolved_at(&env, invoice_id).unwrap_or(0);
        let now_ts = env.ledger().timestamp();
        let near_expiry =
            u64::from(invoice.due_date).saturating_sub(now_ts) <= crate::constants::NEAR_EXPIRY_WINDOW_SECS;
        let grace = if near_expiry {
            QUEUE_DELAY_LEDGERS
        } else {
            crate::constants::QUEUE_RESOLUTION_TTL_LEDGERS
        };
        if env.ledger().sequence() < resolved_at.saturating_add(grace) {
            return Err(ContractError::QueueNotStalled);
        }

        let mut remaining: soroban_sdk::Vec<invoice::LpFundRequest> = soroban_sdk::Vec::new(&env);
        for i in 0..queue.len() {
            let entry = queue.get(i).unwrap();
            if entry.lp != winner {
                remaining.push_back(entry);
            }
        }
        reopen_fund_queue(&env, invoice_id, &remaining);

        env.events().publish(
            (Symbol::new(&env, "fund_queue_recovered"), invoice_id),
            FundQueueRecovered {
                invoice_id,
                evicted_lp: Some(winner.clone()),
                remaining_lps: remaining.len(),
                purged: false,
            },
        );
        Ok(Some(winner))
    }

    /// Issue #1015: report the current TTL (and margin above the pre-upgrade
    /// safety threshold) for `invoice_id`'s fund-queue-related persistent
    /// keys, so off-chain monitors can alert on TTL drift before it causes
    /// an upgrade rejection (Issue #1082) or a `QueueStateArchived` failure
    /// in `resolve_fund_queue` (Issue #1013).
    /// Access: Anyone
    pub fn get_fund_queue_ttl_margins(env: Env, invoice_id: u64) -> FundQueueTtlMargins {
        crate::invoice::get_fund_queue_ttl_margins(&env, invoice_id)
    }

    // ------------------------------------------------------------
    // fund_invoice (USES invoice.token) — now queue-aware
    // ------------------------------------------------------------
    /// Access: LP only
    ///
    /// `require_oracle_verification` — when `true`, the oracle stored in
    /// contract config is queried for the payer's verification status.
    /// If the oracle returns `false` (unverified), the call returns
    /// `ContractError::PayerUnverified`. When `false`, the oracle is not
    /// consulted and the existing behaviour is preserved.
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Pending|PartiallyFunded -> PartiallyFunded|Funded`. Requires the
    /// funding LP's signature [AUTH-2] and `fund_amount > 0` [ACC-4];
    /// `amount_funded` never exceeds `amount` [ACC-1] and always equals the
    /// sum of contributions [ACC-3]; `Funded` iff `amount_funded == amount`
    /// [ACC-5]. A failing transfer or distribution hook reverts everything
    /// [RB-2].
    pub fn fund_invoice(
        env: Env,
        funder: Address,
        invoice_id: u64,
        fund_amount: i128,
        require_oracle_verification: bool,
    ) -> Result<(), ContractError> {
        lock_reentrancy(&env)?;

        if is_paused(&env) {
            unlock_reentrancy(&env);
            return Err(ContractError::ContractPaused);
        }

        // [ACC-4]/[ACC-5]: a non-positive tranche would move a Pending
        // invoice to PartiallyFunded with `amount_funded == 0` and record a
        // zero-amount funder (Issue #1159).
        if fund_amount <= 0 {
            unlock_reentrancy(&env);
            return Err(ContractError::InvalidAmount);
        }

        require_lp(&env, &funder)?;

        // Issue #71: load the invoice once instead of `invoice_exists` + `load_invoice`
        // (which read the same persistent key twice on the hottest path).
        let mut invoice =
            try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        // ── Issue #34: priority queue check ──────────────────────
        // If a queue has been resolved, only the approved LP may fund.
        if let Some(approved) = get_queue_resolution(&env, invoice_id) {
            if approved != funder {
                return Err(ContractError::NotApprovedFunder);
            }
        }

        // Issue #19: the invoice token must still be on the governance allowlist.
        if !is_approved_token(&env, &invoice.token) {
            return Err(ContractError::Unauthorized);
        }

        // Issue #28: reject funding when the payer's reputation is below the
        // configured minimum threshold (default 0 allows everyone).
        let min_payer_reputation = get_min_payer_reputation(&env);
        if min_payer_reputation > 0 && get_payer_score(&env, &invoice.payer) < min_payer_reputation
        {
            return Err(ContractError::PayerReputationTooLow);
        }

        // Issues #92 + #93 + #532 + circuit-breaker + #1047: optional oracle
        // verification with a data-freshness guard. When
        // require_oracle_verification is true, the oracle registry is
        // consulted for the Identity feed. Two modes:
        //   * Issue #1047 (multi-oracle quorum): if governance has registered
        //     Identity feeders via `add_identity_oracle`, EVERY registered
        //     feeder is queried and the configured quorum
        //     (`set_identity_quorum`) must agree the payer is verified with
        //     fresh data. Disagreement fails closed as `PayerUnverified`.
        //   * Legacy single-oracle mode (empty quorum list): resolved per the
        //     invoice's token (per-token override, then feed-type default,
        //     then the legacy price_oracle config field) — skipping any level
        //     that's circuit-tripped from repeated staleness.
        // If nothing was ever registered, the flag is a no-op (existing
        // fail-open behavior). If everything registered is circuit-tripped,
        // funding is rejected rather than silently proceeding as if no oracle
        // existed.
        if require_oracle_verification {
            // Issue #93: the max age bound is shared by the multi-oracle quorum
            // check and the single-oracle path below.
            let max_age = crate::storage::get_config(&env)
                .map(|c| c.max_oracle_age_ledgers)
                .unwrap_or(DEFAULT_MAX_ORACLE_AGE_LEDGERS);

            // Issue #1049: run the *shared* identity gate. The exact same helper
            // backs the public, never-erroring `check_oracle_verification`
            // diagnostic — the only path whose stale / disagreement events can
            // survive into a ledger, because an `Err`-returning invocation rolls
            // every emitted event (and storage write) back. This block therefore
            // keeps returning the same errors as before, but the decision itself
            // — and the order it is reached in (quorum → circuit → monotonicity →
            // duplicate → health record → freshness → verified) — now lives in
            // one place so the two paths can never drift.
            match oracle_registry::evaluate_identity_verification(
                &env,
                OracleFeedType::Identity,
                &invoice.token,
                &invoice.payer,
                max_age,
            ) {
                oracle_registry::IdentityVerificationOutcome::Verified => {
                    // Payer is verified: either the multi-oracle quorum agreed, or
                    // the legacy single-oracle path returned fresh + verified data
                    // (or no oracle was resolvable — the historical fail-open).
                }
                // Issue #1047: feeders disagreed (or too few responded fresh +
                // verified) — fail closed.
                oracle_registry::IdentityVerificationOutcome::QuorumDisagreement => {
                    return Err(ContractError::PayerUnverified);
                }
                // Everything registered for this feed is circuit-tripped from
                // repeated staleness — reject rather than silently proceeding.
                oracle_registry::IdentityVerificationOutcome::CircuitOpen => {
                    return Err(ContractError::OracleCircuitOpen);
                }
                // Issue #1052: replayed / rolled-back data timestamp.
                oracle_registry::IdentityVerificationOutcome::TimestampRegression => {
                    return Err(ContractError::OracleTimestampRegression);
                }
                // Issue #1053: too many consecutive identical timestamps.
                oracle_registry::IdentityVerificationOutcome::DuplicateUpdate => {
                    return Err(ContractError::OracleDuplicateUpdate);
                }
                // Issue #93 / #1050: stale (or future-dated) oracle data.
                oracle_registry::IdentityVerificationOutcome::Stale => {
                    return Err(ContractError::OracleDataStale);
                }
                // Issue #92: oracle reports the payer is unverified.
                oracle_registry::IdentityVerificationOutcome::Unverified => {
                    return Err(ContractError::PayerUnverified);
                }
            }
        }

        if invoice.status == InvoiceStatus::Pending
            && env.ledger().timestamp() > u64::from(invoice.due_date)
        {
            invoice.status = InvoiceStatus::Expired;
            save_invoice(&env, &invoice);
            env.events().publish(
                (Symbol::new(&env, "expired"), invoice.id),
                InvoiceExpired {
                    invoice_id: invoice.id,
                    freelancer: invoice.freelancer.clone(),
                    status: invoice.status.clone(),
                },
            );
            return Err(ContractError::InvoiceExpired);
        }

        match invoice.status {
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Funded => return Err(ContractError::AlreadyFunded),
            InvoiceStatus::Pending | InvoiceStatus::PartiallyFunded => {} // all good
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }

        let prospective_funded = invoice
            .amount_funded
            .checked_add(fund_amount)
            .ok_or(ContractError::ArithmeticOverflow)?;
        if prospective_funded > invoice.amount {
            return Err(ContractError::OverfundingRejected);
        }

        // Issue #655: staged mainnet rollout — reject funding that would
        // push this token's cumulative funded volume past the
        // governance-configured cap (0 = uncapped). Checked against the
        // same `TokenVolume` counter `add_volume` maintains below, so
        // raising the cap via governance takes effect immediately without
        // any separate migration.
        let token_volume_cap = get_token_volume_cap(&env, &invoice.token);
        if token_volume_cap > 0 {
            let prospective_volume = get_token_volume(&env, &invoice.token)
                .checked_add(fund_amount)
                .ok_or(ContractError::ArithmeticOverflow)?;
            if prospective_volume > token_volume_cap {
                return Err(ContractError::GlobalVolumeCapExceeded);
            }
        }

        // --- Execute transfer ---
        let token = token_client(&env, &invoice.token);
        let contract_address = env.current_contract_address();

        // Handle token precision if needed
        let normalized_fund_amount = if is_xlm_token(&env, &invoice.token) {
            normalize_xlm_amount(fund_amount)
        } else if is_eurc_token(&env, &invoice.token) {
            normalize_eurc_amount(fund_amount)
        } else {
            normalize_usdc_amount(fund_amount)
        };

        let fund_discount = normalized_fund_amount
            .checked_mul(discount_rate_as_i128(invoice.discount_rate))
            .unwrap_or(0)
            / 10_000;
        let cost = normalized_fund_amount.saturating_sub(fund_discount);

        // Issue #1072: a frozen funder gets a typed error rather than an
        // opaque transfer trap. If this funding completes the invoice, the
        // freelancer must also be able to receive, so the LP never pays into
        // an invoice whose payout cannot be delivered.
        token_safety::require_authorized(&env, &invoice.token, &funder)?;
        if prospective_funded == invoice.amount {
            token_safety::require_authorized(&env, &invoice.token, &invoice.freelancer)?;
        }

        token.transfer(&funder, &contract_address, &cost);

        // --- Update contributor list ---
        let mut funders = get_invoice_funders(&env, invoice_id);
        let mut found = false;
        for i in 0..funders.len() {
            let (addr, amt) = funders
                .get(i)
                .ok_or(ContractError::FunderIndexOutOfBounds)?;
            if addr == funder {
                funders.set(i, (addr, amt.saturating_add(fund_amount)));
                found = true;
                break;
            }
        }
        if !found {
            funders.push_back((funder.clone(), fund_amount));
        }
        save_invoice_funders(&env, invoice_id, &funders);

        // --- Update invoice state ---
        invoice.amount_funded = prospective_funded;

        if invoice.amount_funded == invoice.amount {
            // Fully funded — pay out to freelancer
            let discount_amount = invoice
                .amount
                .checked_mul(discount_rate_as_i128(invoice.discount_rate))
                .unwrap_or(0)
                / 10_000;
            let freelancer_payout = invoice.amount.saturating_sub(discount_amount);

            token_safety::transfer_out_strict(
                &env,
                &invoice.token,
                &invoice.freelancer,
                freelancer_payout,
            )?;

            invoice.status = InvoiceStatus::Funded;
            invoice.funded_at = Some(env.ledger().timestamp().try_into().unwrap());
            invoice.funder = Some(funder.clone());

            // Boost LP score on successful funding
            let current_lp_score = get_lp_score(&env, &funder);
            set_lp_score(&env, &funder, current_lp_score.saturating_add(1));
        } else {
            invoice.status = InvoiceStatus::PartiallyFunded;
        }

        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        // Update LP index
        add_invoice_to_lp(&env, &funder, invoice_id);

        // Increment total funded counter if fully funded
        if invoice.status == InvoiceStatus::Funded {
            increment_total_funded(&env);
        }

        add_volume(&env, &invoice.token, fund_amount);

        notify_distribution_funding(&env, &funder, fund_amount);

        let now = env.ledger().timestamp();

        let seconds_to_due = if u64::from(invoice.due_date) > now {
            u64::from(invoice.due_date) - now
        } else {
            0
        };

        let days_to_due = seconds_to_due / (24 * 60 * 60);

        let effective_yield_bps = ((invoice.discount_rate as u64 * days_to_due) / 365) as u32;

        env.events().publish(
            (Symbol::new(&env, "funded"), invoice.id, funder.clone()),
            InvoiceFunded {
                invoice_id: invoice.id,
                funder: funder.clone(),
                freelancer: invoice.freelancer.clone(),
                payer: invoice.payer.clone(),
                token: invoice.token.clone(),
                fund_amount,
                amount_funded: invoice.amount_funded,
                invoice_amount: invoice.amount,
                due_date: u64::from(invoice.due_date),
                discount_rate: invoice.discount_rate,
                funded_at: invoice.funded_at.map(|ts| ts.into()),
                status: invoice.status.clone(),

                // NEW
                lp: funder.clone(),
                effective_yield_bps,
                timestamp: now,
            },
        );

        unlock_reentrancy(&env);
        Ok(())
    }

    // ------------------------------------------------------------
    // get_funding_allocation (read-only view)
    // ------------------------------------------------------------
    /// Issue #1362: combines the invoice's own funding totals with its
    /// recorded funder contributions (`InvoiceFunders`) so a caller doesn't
    /// have to separately query funders and reconcile them against
    /// `amount_funded`/`amount` by hand. Never mutates funding or invoice
    /// state.
    ///
    /// # Errors
    /// * `InvoiceNotFound` — no such invoice.
    ///
    /// Access: Anyone
    pub fn get_funding_allocation(
        env: Env,
        invoice_id: u64,
    ) -> Result<invoice::FundingAllocationSummary, ContractError> {
        let invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;
        let funders = get_invoice_funders(&env, invoice_id);

        // Issue #1362: the contract's canonical lead-LP tie rule — see
        // `nft.rs`'s `sync_nft_state`, which this mirrors exactly (strictly
        // greatest contribution wins; `>` not `>=`, so a later equal amount
        // never displaces an earlier funder).
        let lead_lp = if funders.is_empty() {
            None
        } else {
            let mut lead = funders.get(0).unwrap().0;
            let mut max_amt = funders.get(0).unwrap().1;
            for i in 1..funders.len() {
                let (addr, amt) = funders.get(i).unwrap();
                if amt > max_amt {
                    max_amt = amt;
                    lead = addr;
                }
            }
            Some(lead)
        };

        let truncated = funders.len() > invoice::MAX_FUNDING_ALLOCATION_ENTRIES;
        let visible_count = funders.len().min(invoice::MAX_FUNDING_ALLOCATION_ENTRIES);
        let mut contributions = Vec::new(&env);
        for i in 0..visible_count {
            contributions.push_back(funders.get(i).unwrap());
        }

        Ok(invoice::FundingAllocationSummary {
            invoice_id,
            total_funded: invoice.amount_funded,
            remaining_to_fund: invoice.amount.saturating_sub(invoice.amount_funded),
            contributions,
            lead_lp,
            truncated,
        })
    }

    // ------------------------------------------------------------
    // transfer_invoice
    // ------------------------------------------------------------
    /// Access: Submitter only
    pub fn transfer_invoice(
        env: Env,
        invoice_id: u64,
        new_freelancer: Address,
    ) -> Result<(), ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        require_submitter_by_id(&env, &invoice.freelancer, invoice_id)?;

        match invoice.status {
            InvoiceStatus::Pending => {}
            InvoiceStatus::PartiallyFunded | InvoiceStatus::Funded => {
                return Err(ContractError::AlreadyFunded)
            }
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }

        let old_freelancer = invoice.freelancer.clone();
        invoice.freelancer = new_freelancer.clone();

        save_invoice(&env, &invoice);

        // Update submitter index
        remove_invoice_from_submitter(&env, &old_freelancer, invoice_id);
        add_invoice_to_submitter(&env, &new_freelancer, invoice_id);

        env.events().publish(
            (Symbol::new(&env, "transferred"), invoice_id),
            InvoiceTransferred {
                invoice_id,
                old_freelancer,
                new_freelancer,
                status: invoice.status.clone(),
            },
        );

        Ok(())
    }

    // ------------------------------------------------------------
    // transfer_lp_position
    /// Access: Current LP only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Funded -> Funded`; signed by the current funder [AUTH-7]; amounts
    /// unchanged [ACC-3]. Only the completing LP's position moves [NE-8].
    pub fn transfer_lp_position(
        env: Env,
        invoice_id: u64,
        new_lp: Address,
    ) -> Result<(), ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;
        match invoice.status {
            InvoiceStatus::Funded => {}
            InvoiceStatus::Pending | InvoiceStatus::PartiallyFunded => {
                return Err(ContractError::NotFunded)
            }
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }

        let current_lp = invoice.funder.clone().ok_or(ContractError::Unauthorized)?;

        current_lp.require_auth();

        if current_lp == new_lp {
            return Err(ContractError::Unauthorized);
        }

        let mut funders = get_invoice_funders(&env, invoice_id);
        for i in 0..funders.len() {
            let (addr, amt) = funders.get(i).unwrap();
            if addr == current_lp {
                funders.set(i, (new_lp.clone(), amt));
            }
        }
        save_invoice_funders(&env, invoice_id, &funders);

        invoice.funder = Some(new_lp.clone());
        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        remove_invoice_from_lp(&env, &current_lp, invoice_id);
        add_invoice_to_lp(&env, &new_lp, invoice_id);

        env.events().publish(
            (Symbol::new(&env, "lp_position_transferred"), invoice_id),
            LPPositionTransferred {
                invoice_id,
                old_lp: current_lp,
                new_lp,
                status: invoice.status.clone(),
            },
        );

        Ok(())
    }

    // ------------------------------------------------------------
    // cancel_invoice
    // ------------------------------------------------------------
    /// Access: Submitter only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Pending|PartiallyFunded -> Cancelled` (terminal) [ST-5]; freelancer
    /// only [AUTH-1]; partial funders are refunded exactly what they paid.
    /// Cumulative fields are kept as history [NE-1].
    pub fn cancel_invoice(env: Env, invoice_id: u64) -> Result<(), ContractError> {
        lock_reentrancy(&env)?;

        if is_paused(&env) {
            unlock_reentrancy(&env);
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            unlock_reentrancy(&env);
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        require_submitter_by_id(&env, &invoice.freelancer, invoice_id)?;

        match invoice.status {
            InvoiceStatus::Pending => {}
            InvoiceStatus::PartiallyFunded => {
                let funders = get_invoice_funders(&env, invoice_id);
                // CEI: update state before external token transfers
                invoice.status = InvoiceStatus::Cancelled;
                save_invoice(&env, &invoice);
                for i in 0..funders.len() {
                    let (funder_addr, fund_amt) = funders.get(i).unwrap();
                    let fund_discount = fund_amt
                        .checked_mul(discount_rate_as_i128(invoice.discount_rate))
                        .unwrap_or(0)
                        / 10_000;
                    let refund = fund_amt.saturating_sub(fund_discount);
                    token_safety::pay_or_escrow(
                        &env,
                        &invoice.token,
                        &funder_addr,
                        refund,
                        invoice_id,
                        token_safety::PayoutReason::CancellationRefund,
                    )?;
                }
            }
            InvoiceStatus::Funded => return Err(ContractError::AlreadyFunded),
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }

        invoice.status = InvoiceStatus::Cancelled;

        save_invoice(&env, &invoice);

        env.events().publish(
            (Symbol::new(&env, "cancelled"), invoice_id),
            InvoiceCancelled {
                invoice_id,
                freelancer: invoice.freelancer.clone(),
                status: invoice.status.clone(),
            },
        );

        unlock_reentrancy(&env);
        Ok(())
    }

    // ------------------------------------------------------------
    // expire_invoice
    // ------------------------------------------------------------
    /// Access: Anyone
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Pending -> Expired` (terminal) once `now > due_date`; permissionless
    /// but state-gated, and never applies to a funded invoice [ST-4].
    pub fn expire_invoice(env: Env, invoice_id: u64) -> Result<(), ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        if env.ledger().timestamp() <= u64::from(invoice.due_date) {
            return Err(ContractError::NotYetDefaulted);
        }

        match invoice.status {
            InvoiceStatus::Pending => {
                invoice.status = InvoiceStatus::Expired;
                save_invoice(&env, &invoice);
                env.events().publish(
                    (Symbol::new(&env, "expired"), invoice.id),
                    InvoiceExpired {
                        invoice_id: invoice.id,
                        freelancer: invoice.freelancer.clone(),
                        status: invoice.status.clone(),
                    },
                );
                Ok(())
            }
            InvoiceStatus::PartiallyFunded | InvoiceStatus::Funded => {
                Err(ContractError::AlreadyFunded)
            }
            InvoiceStatus::Paid => Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => Err(ContractError::AlreadyCancelled),
        }
    }

    // ------------------------------------------------------------
    // mark_paid (USES invoice.token)
    // ------------------------------------------------------------
    /// Access: Payer only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Funded -> Funded|Paid`; payer only [AUTH-3]; `amount_paid` never
    /// exceeds `amount` [ACC-2]; settlement (status `Paid`, LP payouts
    /// bounded by `amount - fee`, distribution accrual) happens exactly once
    /// [SET-1][SET-3] and is reverted atomically on any failure [RB-2].
    pub fn mark_paid(env: Env, invoice_id: u64, amount: i128) -> Result<(), ContractError> {
        lock_reentrancy(&env)?;

        if is_paused(&env) {
            unlock_reentrancy(&env);
            return Err(ContractError::ContractPaused);
        }

        if amount <= 0 {
            unlock_reentrancy(&env);
            return Err(ContractError::InvalidAmount);
        }

        // Issue #71: single load instead of `invoice_exists` + `load_invoice`.
        let mut invoice =
            try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        require_payer_by_id(&env, invoice_id)?;

        match invoice.status {
            InvoiceStatus::Pending | InvoiceStatus::PartiallyFunded => {
                return Err(ContractError::NotFunded)
            }
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Funded => {}
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }

        let remaining = invoice.amount.saturating_sub(invoice.amount_paid);
        if amount > remaining {
            return Err(ContractError::OverpaymentRejected);
        }

        let funders = get_invoice_funders(&env, invoice_id);
        if funders.is_empty() {
            return Err(ContractError::NotFunded);
        }

        // Issue #841: hoist the primary-funder lookup above all state writes
        // and external transfers so the typed error path fires before any side
        // effect, not after. The invariant (funders is non-empty, checked
        // above) makes the .ok_or branch unreachable under normal execution.
        let (primary_lp, primary_lp_funded) = funders
            .get(0)
            .ok_or(ContractError::FunderIndexOutOfBounds)?;

        let token = token_client(&env, &invoice.token);
        let contract_address = env.current_contract_address();

        // Handle token precision if needed
        let normalized_amount = if is_xlm_token(&env, &invoice.token) {
            normalize_xlm_amount(amount)
        } else if is_eurc_token(&env, &invoice.token) {
            normalize_eurc_amount(amount)
        } else {
            normalize_usdc_amount(amount)
        };

        // CEI: state update before external call
        invoice.amount_paid = invoice
            .amount_paid
            .checked_add(amount)
            .ok_or(ContractError::ArithmeticOverflow)?;

        // Issue #1072: typed error for a frozen payer.
        token_safety::require_authorized(&env, &invoice.token, &invoice.payer)?;

        // Payer sends partial/full amount to the contract
        token.transfer(&invoice.payer, &contract_address, &normalized_amount);

        // If not fully paid, save and emit partial event
        if invoice.amount_paid < invoice.amount {
            save_invoice(&env, &invoice);
            crate::nft::sync_nft_state(&env, invoice_id)?;
            env.events().publish(
                (
                    Symbol::new(&env, "partially_paid"),
                    invoice.id,
                    invoice.payer.clone(),
                ),
                InvoicePartiallyPaid {
                    invoice_id: invoice.id,
                    payer: invoice.payer.clone(),
                    amount_paid_now: amount,
                    total_amount_paid: invoice.amount_paid,
                    remaining_amount: invoice.amount.saturating_sub(invoice.amount_paid),
                },
            );
            unlock_reentrancy(&env);
            return Ok(());
        }

        // --- FULL PAYMENT LOGIC ---
        // Calculate protocol fee using tiered fee rate if configured
        let fee_rate = Self::effective_fee_rate(&env, invoice.amount);
        let protocol_fee = invoice.amount.checked_mul(fee_rate as i128).unwrap_or(0) / 10_000;

        if protocol_fee > 0 {
            // Issue #1167: the fee recipient is the admin; resolve it through
            // the checked helper so a missing Admin key returns `Unauthorized`
            // instead of trapping mid-settlement.
            let admin: Address = get_admin(&env).ok_or(ContractError::Unauthorized)?;
            // Issue #1072: a frozen fee recipient must not block settlement.
            token_safety::pay_or_escrow(
                &env,
                &invoice.token,
                &admin,
                protocol_fee,
                invoice_id,
                token_safety::PayoutReason::SettlementFeePayout,
            )?;
        }

        let distribute_amount = invoice.amount.saturating_sub(protocol_fee);

        // primary_lp / primary_lp_funded were hoisted above the state
        // writes at the top of this function (Issue #841). The clone here
        // preserves the previous ownership shape.
        let primary_lp = primary_lp.clone();

        // LP payout after settlement distribution. A genuine multiplication
        // overflow here must surface as an error, not silently collapse to a
        // corrupting zero payout (Issue #619).
        let primary_lp_payout = distribute_amount
            .checked_mul(primary_lp_funded)
            .ok_or(ContractError::ArithmeticOverflow)?
            / invoice.amount;

        // LP earnings. Protocol-fee deduction plus integer-division
        // truncation can make primary_lp_payout fall slightly below
        // primary_lp_funded when distribute_amount is close to
        // invoice.amount — use checked_sub (never a bare `-`) so this can
        // never panic in debug builds or silently wrap to an enormous value
        // in release builds. The LP simply earns zero on that edge, never a
        // negative or wrapped amount (Issue #619).
        let lp_earned = primary_lp_payout
            .checked_sub(primary_lp_funded)
            .unwrap_or(0);

        // CEI: update state before external token transfers
        // CEI: update state before external token transfers
        invoice.status = InvoiceStatus::Paid;

        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        // Distribute proportionally to funders. Loop bound is 0..funders.len()
        // so the .ok_or branch is unreachable under normal execution; the
        // typed error only fires if the underlying invariant is broken,
        // in which case the Soroban runtime reverts this entire invocation
        // and rolls back the preceding save_invoice.
        for i in 0..funders.len() {
            let (funder_addr, fund_amt) = funders
                .get(i)
                .ok_or(ContractError::FunderIndexOutOfBounds)?;
            let funder_share =
                distribute_amount.checked_mul(fund_amt).unwrap_or(0) / invoice.amount;
            // Issue #1072: one frozen funder must not block the payer or the
            // other funders; their share is escrowed instead.
            token_safety::pay_or_escrow(
                &env,
                &invoice.token,
                &funder_addr,
                funder_share,
                invoice_id,
                token_safety::PayoutReason::SettlementPayout,
            )?;
        }

        // Increment total paid counter
        increment_total_paid(&env);

        let paid_on_time = env.ledger().timestamp() <= u64::from(invoice.due_date);
        notify_distribution_settlement(&env, &invoice.freelancer, &invoice.payer, paid_on_time);

        // --- Update payer reputation ---
        let current_score = get_payer_score(&env, &invoice.payer);
        set_payer_score(&env, &invoice.payer, current_score.saturating_add(1));

        // Increment detailed reputation invoices_paid count for both payer and freelancer
        increment_invoices_paid(&env, &invoice.payer);
        increment_invoices_paid(&env, &invoice.freelancer);

        env.events().publish(
            (
                Symbol::new(&env, "paid"),
                invoice.id,
                invoice.payer.clone(),
                primary_lp.clone(),
            ),
            InvoicePaid {
                invoice_id: invoice.id,
                payer: invoice.payer.clone(),
                lp: primary_lp,
                freelancer: invoice.freelancer.clone(),
                token: invoice.token.clone(),
                amount_paid: invoice.amount,
                lp_earned,
                lp_payout: primary_lp_payout,
                settlement_timestamp: env.ledger().timestamp(),
                paid_on_time,
                status: invoice.status.clone(),
            },
        );

        unlock_reentrancy(&env);
        Ok(())
    }

    // ----------------------------------------------------------------
    // claim_yield
    // ----------------------------------------------------------------
    /// Access: LP only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// Read-only: non-zero only for a fully funded and fully paid invoice
    /// [SET-4]; signed by the current funder [AUTH-7]; moves no funds [NE-6].
    pub fn claim_yield(env: Env, invoice_id: u64) -> Result<i128, ContractError> {
        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        // Only the funder can query their own yield
        if let Some(ref funder) = invoice.funder {
            require_lp_by_id(&env, funder, invoice_id)?;
        } else {
            return Err(ContractError::NothingToClaim);
        }

        match invoice.status {
            InvoiceStatus::Pending | InvoiceStatus::PartiallyFunded | InvoiceStatus::Funded => {
                Ok(0)
            }
            InvoiceStatus::Defaulted => Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => Err(ContractError::AlreadyCancelled),
            InvoiceStatus::Paid => {
                let yield_amount = invoice
                    .amount
                    .checked_mul(discount_rate_as_i128(invoice.discount_rate))
                    .unwrap_or(0)
                    / 10_000;
                Ok(yield_amount)
            }
        }
    }

    // ----------------------------------------------------------------
    // claim_default
    // ----------------------------------------------------------------
    /// Access: LP only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Funded -> Defaulted` at/after `due_date`; caller must be a recorded
    /// funder [AUTH-6]. Refunds and the insurance claim happen at most once
    /// [SET-2]; a failing refund reverts the default and leaves the pool
    /// untouched, a failing insurance claim is tolerated [RB-3]. Refunds are
    /// paid from ILN's pooled balance [NE-2]; partial payments are not
    /// returned [NE-3].
    pub fn claim_default(env: Env, funder: Address, invoice_id: u64) -> Result<(), ContractError> {
        lock_reentrancy(&env)?;

        if is_paused(&env) {
            unlock_reentrancy(&env);
            return Err(ContractError::ContractPaused);
        }

        require_lp(&env, &funder)?;

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        let funders = get_invoice_funders(&env, invoice_id);
        let mut is_funder = false;
        for i in 0..funders.len() {
            if funders.get(i).unwrap().0 == funder {
                is_funder = true;
                break;
            }
        }

        if !is_funder {
            return Err(ContractError::Unauthorized);
        }

        let now = env.ledger().timestamp();
        if now < u64::from(invoice.due_date) {
            return Err(ContractError::NotYetDefaulted);
        }

        match invoice.status {
            InvoiceStatus::Funded => {}
            InvoiceStatus::Pending | InvoiceStatus::PartiallyFunded => {
                return Err(ContractError::NotFunded)
            }
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Disputed => return Err(ContractError::InvoiceDisputed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
        }


        // CEI: update state before external token transfers
        invoice.status = InvoiceStatus::Defaulted;
        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        let mut total_refunded: i128 = 0;

        for i in 0..funders.len() {
            let (funder_addr, fund_amt) = funders.get(i).unwrap();
            let fund_discount = fund_amt
                .checked_mul(discount_rate_as_i128(invoice.discount_rate))
                .unwrap_or(0)
                / 10_000;
            let refund = fund_amt.saturating_sub(fund_discount);
            token_safety::pay_or_escrow(
                &env,
                &invoice.token,
                &funder_addr,
                refund,
                invoice_id,
                token_safety::PayoutReason::DefaultRefund,
            )?;
            total_refunded = total_refunded.saturating_add(refund);
        }

        // Issue #529: on top of the principal refund above, an LP enrolled in
        // the insurance pool gets an additional payout for this default. The
        // pool itself credits the LP directly (it transfers tokens from its
        // own balance), so this contract only needs to trigger the claim and
        // report the outcome - it never holds or forwards the payout.
        //
        // Handled via try_* so a paused/empty/unreachable pool degrades
        // gracefully: claim_default still completes (refund + status update
        // already happened above, in the same atomic invocation) rather than
        // reverting the whole default over an optional insurance top-up.
        if let Some(pool_addr) = crate::storage::get_insurance_pool(&env) {
            let pool_client = InsurancePoolInterfaceClient::new(&env, &pool_addr);
            let enrolled = matches!(pool_client.try_is_enrolled(&funder), Ok(Ok(true)));
            if enrolled {
                let (compensated, payout) = match pool_client.try_claim(&invoice_id, &funder) {
                    Ok(Ok(payout)) => (true, payout),
                    _ => (false, 0),
                };
                env.events().publish(
                    (
                        Symbol::new(&env, "insurance_claim_attempted"),
                        invoice.id,
                        funder.clone(),
                    ),
                    InsuranceClaimAttempted {
                        invoice_id: invoice.id,
                        lp: funder.clone(),
                        compensated,
                        payout,
                    },
                );
            }
        }

        // --- Update payer reputation ---
        // Snapshot the score BEFORE applying the penalty so appeal_default()
        // can restore it exactly if the appeal is upheld.
        let current_score = get_payer_score(&env, &invoice.payer);
        save_pre_default_payer_score(&env, invoice_id, current_score);

        if current_score > 5 {
            set_payer_score(&env, &invoice.payer, current_score - 5);
        } else {
            set_payer_score(&env, &invoice.payer, 0);
        }

        // Increment detailed reputation invoices_defaulted count for the payer
        increment_invoices_defaulted(&env, &invoice.payer);

        env.events().publish(
            (Symbol::new(&env, "defaulted"), invoice.id, funder.clone()),
            InvoiceDefaulted {
                invoice_id: invoice.id,
                funder,
                freelancer: invoice.freelancer.clone(),
                payer: invoice.payer.clone(),
                token: invoice.token.clone(),
                amount: invoice.amount,
                due_date: u64::from(invoice.due_date),
                defaulted_at: now,
                discount_amount: total_refunded,
                status: invoice.status.clone(),
            },
        );

        unlock_reentrancy(&env);
        Ok(())
    }

    // ================================================================
    // Issue #36: appeal_default — payer contests an unfair default
    //
    // Flow:
    //   1. Payer calls `appeal_default(invoice_id, evidence_hash)`.
    //   2. Invoice transitions to `Appealed` status.
    //   3. Admin/governance calls `resolve_appeal(invoice_id, upheld)`.
    //      - upheld=true  → default reversed, score restored.
    //      - upheld=false → invoice remains Defaulted.
    // ================================================================

    /// File an appeal against an unfair default marking.
    ///
    /// * `invoice_id`    – the defaulted invoice
    /// * `evidence_hash` – SHA-256 hash of off-chain evidence provided by the payer
    /// Access: Payer only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Defaulted -> Appealed`, at most once per invoice; payer only
    /// [AUTH-4]; no funds move.
    pub fn appeal_default(
        env: Env,
        invoice_id: u64,
        evidence_hash: BytesN<32>,
    ) -> Result<(), ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        // Only the payer may appeal.
        require_payer_by_id(&env, invoice_id)?;

        // Check AlreadyAppealed BEFORE status check: after the first appeal the
        // status is `Appealed` (not `Defaulted`), so the status guard would fire
        // with the wrong error code if checked first.
        if get_appeal(&env, invoice_id).is_some() {
            return Err(ContractError::AlreadyAppealed);
        }

        // Invoice must be in Defaulted state.
        if invoice.status != InvoiceStatus::Defaulted {
            return Err(ContractError::NotDefaulted);
        }

        let now = env.ledger().timestamp();

        // Appeal must be filed within the appeal window after default.
        // A default can only occur after due_date, so we measure from due_date.
        if now > u64::from(invoice.due_date).saturating_add(APPEAL_WINDOW_SECONDS) {
            return Err(ContractError::AppealWindowClosed);
        }

        // Use the pre-default score snapshot saved by claim_default().
        // Fall back to the current score if somehow missing (shouldn't happen).
        let pre_default_score = get_pre_default_payer_score(&env, invoice_id)
            .unwrap_or_else(|| get_payer_score(&env, &invoice.payer));

        save_appeal(
            &env,
            invoice_id,
            &AppealRecord {
                evidence_hash: evidence_hash.clone(),
                appealed_at: now.try_into().unwrap(),
                pre_default_score,
            },
        );

        invoice.status = InvoiceStatus::Appealed;
        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        env.events().publish(
            (
                Symbol::new(&env, "default_appealed"),
                invoice_id,
                invoice.payer.clone(),
            ),
            DefaultAppealed {
                invoice_id,
                payer: invoice.payer.clone(),
                evidence_hash,
                appealed_at: now,
            },
        );

        Ok(())
    }

    /// Resolve a pending appeal (admin / governance only).
    ///
    /// * `upheld=true`  → reverse the default, restore pre-default score, status → Defaulted (reversed).
    ///   In practice the status transitions back to Defaulted with score restored so the LP
    ///   can still collect principal they were already refunded. The key effect is reputation repair.
    /// * `upheld=false` → reject the appeal; invoice remains Defaulted (status reverts from Appealed).
    /// Access: Admin only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Appealed -> Defaulted` either way; admin only [AUTH-5]; reputation
    /// only, no funds move; the default cannot be re-claimed [SET-2].
    pub fn resolve_appeal(env: Env, invoice_id: u64, upheld: bool) -> Result<(), ContractError> {
        require_admin(&env)?;
        record_admin_action(&env, "resolve_appeal");

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        if invoice.status != InvoiceStatus::Appealed {
            return Err(ContractError::NotDefaulted);
        }

        let appeal = get_appeal(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        let now = env.ledger().timestamp();

        if upheld {
            // Restore the payer's reputation to what it was before the default.
            set_payer_score(&env, &invoice.payer, appeal.pre_default_score);

            // Decrement invoices_defaulted count since the default was reversed
            let mut profile = get_reputation(&env, &invoice.payer);
            profile.invoices_defaulted = profile.invoices_defaulted.saturating_sub(1);
            set_reputation(&env, &profile);

            // Status moves back to Defaulted — the LP still received their refund,
            // but the reputational penalty on the payer is reversed.
            invoice.status = InvoiceStatus::Defaulted;
        } else {
            // Appeal rejected; mark as Defaulted again (was temporarily Appealed).
            invoice.status = InvoiceStatus::Defaulted;
        }

        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        env.events().publish(
            (
                Symbol::new(&env, "appeal_resolved"),
                invoice_id,
                invoice.payer.clone(),
            ),
            AppealResolved {
                invoice_id,
                payer: invoice.payer.clone(),
                upheld,
                resolved_at: now,
            },
        );

        Ok(())
    }

    // ================================================================
    // Dispute Mechanism — payer raised disputes before settlement
    // ================================================================

    /// Dispute an invoice before settlement.
    ///
    /// * `invoice_id`  – the invoice to dispute
    /// * `reason_hash` – SHA-256 hash of off-chain dispute evidence
    /// Access: Payer only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Pending|PartiallyFunded|Funded -> Disputed`, at most once per
    /// invoice; payer only [AUTH-4].
    pub fn dispute_invoice(
        env: Env,
        invoice_id: u64,
        reason_hash: BytesN<32>,
    ) -> Result<(), ContractError> {
        if is_paused(&env) {
            return Err(ContractError::ContractPaused);
        }

        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        // Only the payer may dispute.
        require_payer_by_id(&env, invoice_id)?;

        // Check if already disputed.
        if get_dispute(&env, invoice_id).is_some() {
            return Err(ContractError::AlreadyDisputed);
        }

        // Only Pending, PartiallyFunded or Funded invoices can be disputed (before settlement).
        match invoice.status {
            InvoiceStatus::Pending | InvoiceStatus::PartiallyFunded | InvoiceStatus::Funded => {}
            InvoiceStatus::Paid => return Err(ContractError::AlreadyPaid),
            InvoiceStatus::Defaulted => return Err(ContractError::InvoiceDefaulted),
            InvoiceStatus::Appealed => return Err(ContractError::InvoiceAppealed),
            InvoiceStatus::Expired => return Err(ContractError::InvoiceExpired),
            InvoiceStatus::Cancelled => return Err(ContractError::AlreadyCancelled),
            InvoiceStatus::Disputed => return Err(ContractError::AlreadyDisputed),
        }

        let now_ts = env.ledger().timestamp();
        let now_ledger = env.ledger().sequence();

        save_dispute(
            &env,
            invoice_id,
            &DisputeRecord {
                reason_hash: reason_hash.clone(),
                disputed_at: now_ledger,
            },
        );

        invoice.status = InvoiceStatus::Disputed;
        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        env.events().publish(
            (
                Symbol::new(&env, "disputed"),
                invoice_id,
                invoice.payer.clone(),
            ),
            InvoiceDisputed {
                invoice_id,
                payer: invoice.payer.clone(),
                reason_hash,
                disputed_at: now_ts,
            },
        );

        Ok(())
    }

    /// Resolve a dispute (admin / governance only).
    ///
    /// * `resolution_hash` – Optional hash of resolution details
    /// * `resolution`      – Ruling: 1 = Upheld (Payer right), 2 = Rejected (Freelancer right)
    /// Access: Admin only
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// `Disputed -> Cancelled` (1) with refunds, or back to the status implied
    /// by `amount_funded` (2) [ACC-5]; admin only [AUTH-5]. An insufficient
    /// balance for the refunds reverts the whole resolution [RB-3][NE-2].
    pub fn resolve_dispute(
        env: Env,
        invoice_id: u64,
        resolution_hash: BytesN<32>,
        resolution: u32,
    ) -> Result<(), ContractError> {
        lock_reentrancy(&env)?;

        require_admin(&env)?;
        record_admin_action(&env, "resolve_dispute");

        if !invoice_exists(&env, invoice_id) {
            unlock_reentrancy(&env);
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        if invoice.status != InvoiceStatus::Disputed {
            return Err(ContractError::NotDisputed);
        }

        match resolution {
            1 => {
                // Upheld: Payer is right.
                // CEI: update state before external token transfers
                invoice.status = InvoiceStatus::Cancelled;
                save_invoice(&env, &invoice);


                // Refund LPs if it was funded. Loop bound is 0..funders.len()
                // so the .ok_or branch is unreachable under normal execution;
                // the typed error only fires if the underlying invariant is
                // broken, in which case the Soroban runtime reverts this
                // invocation and rolls back the preceding save_invoice.
                let funders = get_invoice_funders(&env, invoice_id);
                if !funders.is_empty() {
                    for i in 0..funders.len() {
                        let (funder_addr, fund_amt) = funders
                            .get(i)
                            .ok_or(ContractError::FunderIndexOutOfBounds)?;
                        let fund_discount = fund_amt
                            .checked_mul(discount_rate_as_i128(invoice.discount_rate))
                            .unwrap_or(0)
                            / 10_000;
                        let refund = fund_amt.saturating_sub(fund_discount);
                        token_safety::pay_or_escrow(
                            &env,
                            &invoice.token,
                            &funder_addr,
                            refund,
                            invoice_id,
                            token_safety::PayoutReason::DisputeRefund,
                        )?;
                    }
                }

                // Refund payer if a partial payment was made.
                if invoice.amount_paid > 0 {
                    let refund_amount = invoice.amount_paid;
                    token_safety::pay_or_escrow(
                        &env,
                        &invoice.token,
                        &invoice.payer,
                        refund_amount,
                        invoice_id,
                        token_safety::PayoutReason::DisputeRefund,
                    )?;

                    env.events().publish(
                        (
                            Symbol::new(&env, "dispute_upheld_payer_refund"),
                            invoice_id,
                            invoice.payer.clone(),
                        ),
                        DisputeUpheldPayerRefund {
                            invoice_id,
                            payer: invoice.payer.clone(),
                            amount: refund_amount,
                        },
                    );
                }
            }
            2 => {
                // Rejected: Freelancer is right.
                // Restore status based on funding level.
                if invoice.amount_funded == invoice.amount {
                    invoice.status = InvoiceStatus::Funded;
                } else if invoice.amount_funded > 0 {
                    invoice.status = InvoiceStatus::PartiallyFunded;
                } else {
                    invoice.status = InvoiceStatus::Pending;
                }
            }
            _ => return Err(ContractError::Unauthorized), // Invalid resolution
        }

        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        env.events().publish(
            (
                Symbol::new(&env, "dispute_resolved"),
                invoice_id,
                resolution_hash.clone(),
            ),
            DisputeResolved {
                invoice_id,
                resolution_hash,
                resolution,
                resolved_at: env.ledger().timestamp(),
            },
        );

        unlock_reentrancy(&env);
        Ok(())
    }

    /// Auto-resolve a dispute after the timeout has passed.
    ///
    /// * `invoice_id` – the invoice to auto-resolve
    /// Access: Anyone
    ///
    /// Lifecycle invariants (docs/invoice-lifecycle-invariants.md):
    /// Same as `resolve_dispute(2)` after `dispute_timeout_ledgers`;
    /// permissionless but time-gated [ACC-5].
    pub fn auto_resolve_dispute(env: Env, invoice_id: u64) -> Result<(), ContractError> {
        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }

        let mut invoice = try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;

        if invoice.status != InvoiceStatus::Disputed {
            return Err(ContractError::NotDisputed);
        }

        let dispute = get_dispute(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)?;
        let config = crate::storage::get_config(&env).ok_or(ContractError::Unauthorized)?;

        let now_ledger = env.ledger().sequence();

        if u64::from(now_ledger)
            < u64::from(dispute.disputed_at).saturating_add(config.dispute_timeout_ledgers)
        {
            return Err(ContractError::Unauthorized); // Or a more specific error like TimeoutNotReached
        }

        // Auto-resolve: Default to Rejected (Freelancer right) to prevent DOS.
        if invoice.amount_funded == invoice.amount {
            invoice.status = InvoiceStatus::Funded;
        } else if invoice.amount_funded > 0 {
            invoice.status = InvoiceStatus::PartiallyFunded;
        } else {
            invoice.status = InvoiceStatus::Pending;
        }

        save_invoice(&env, &invoice);
        crate::nft::sync_nft_state(&env, invoice_id)?;

        let empty_hash = BytesN::from_array(&env, &[0u8; 32]);
        env.events().publish(
            (
                Symbol::new(&env, "dispute_resolved"),
                invoice_id,
                empty_hash.clone(),
            ),
            DisputeResolved {
                invoice_id,
                resolution_hash: empty_hash,
                resolution: 2, // Rejected
                resolved_at: env.ledger().timestamp(),
            },
        );

        Ok(())
    }

    // ================================================================
    // Contract Configuration
    // ================================================================

    #[allow(clippy::too_many_arguments)]
    /// `update_config` contract entry point.
///
/// Access: Anyone
pub fn update_config(
        env: Env,
        caller: Address,
        high_rep_threshold: u32,
        bonus_bps: u32,
        min_discount_rate_bps: u32,
        decay_rate_bps: u32,
        decay_period_ledgers: u64,
        dispute_timeout_ledgers: u64,
        xlm_sac_address: Address,
        usdc_sac_address: Address,
        eurc_sac_address: Address,
    ) -> Result<(), ContractError> {
        check_rate_limit(&env, "update_config", ECONOMIC_PARAM_COOLDOWN_LEDGERS)?;
        crate::config::update_config(
            &env,
            &caller,
            high_rep_threshold,
            bonus_bps,
            min_discount_rate_bps,
            decay_rate_bps,
            decay_period_ledgers,
            dispute_timeout_ledgers,
            xlm_sac_address,
            usdc_sac_address,
            eurc_sac_address,
        )
        .map_err(|e| match e {
            crate::config::ConfigError::Unauthorized => ContractError::Unauthorized,
            crate::config::ConfigError::InvalidBonusBps => ContractError::InvalidAmount,
            crate::config::ConfigError::InvalidMinDiscountRate => ContractError::InvalidDiscountRate,
            crate::config::ConfigError::InvalidDecayRate => ContractError::InvalidDecayRate,
            crate::config::ConfigError::InvalidRepThreshold => ContractError::InvalidRepThreshold,
        })
    }

    /// `get_config` contract entry point.
///
/// Access: Anyone
pub fn get_config(env: Env) -> Result<Config, ContractError> {
        crate::storage::get_config(&env).ok_or(ContractError::Unauthorized)
    }
    // payer_score
    // ----------------------------------------------------------------
    /// Access: Anyone
    pub fn payer_score(env: Env, payer: Address) -> u32 {
        get_payer_score(&env, &payer)
    }

    // ----------------------------------------------------------------
    // lp_score  (Issue #34)
    // ----------------------------------------------------------------
    /// Access: Anyone
    pub fn lp_score(env: Env, lp: Address) -> u32 {
        get_lp_score(&env, &lp)
    }

    // ----------------------------------------------------------------
    // get_top_payers (Issue #77)
    // ----------------------------------------------------------------
    /// Return up to `limit` payers with the highest reputation scores.
    /// Reads from the maintained top-payers heap — no full-list sort required.
    /// Access: Anyone
    pub fn get_top_payers(env: Env, limit: u32) -> Vec<TopPayerEntry> {
        crate::top_payers::get_top_payers(&env, limit)
    }

    // ----------------------------------------------------------------
    // get_reputation (Issue #26)
    // ----------------------------------------------------------------
    /// Read an address's detailed reputation profile. Unknown addresses return
    /// a zeroed profile rather than panicking.
    /// Access: Anyone
    pub fn get_reputation(env: Env, address: Address) -> ReputationProfile {
        get_reputation(&env, &address)
    }

    // ----------------------------------------------------------------
    // min_payer_reputation config (Issue #28)
    // ----------------------------------------------------------------
    /// Current minimum payer reputation required to fund an invoice (0 = off).
    /// Access: Anyone
    pub fn min_payer_reputation(env: Env) -> u32 {
        get_min_payer_reputation(&env)
    }

/// Update the minimum payer reputation threshold.
///
/// # Arguments
/// * `env` — host environment
/// * `value` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn set_min_payer_reputation(env: Env, value: u32) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(
            &env,
            "set_min_payer_reputation",
            ECONOMIC_PARAM_COOLDOWN_LEDGERS,
        )?;
        record_admin_action(&env, "set_min_payer_reputation");
        let updated_by = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        let old_value = get_min_payer_reputation(&env);
        set_min_payer_reputation(&env, value);
        let pn = Symbol::new(&env, "min_payer_reputation");
        env.events().publish(
            (
                Symbol::new(&env, "parameter_updated"),
                pn.clone(),
                updated_by.clone(),
            ),
            ParameterUpdated {
                param_name: pn,
                old_value: old_value as i128,
                new_value: value as i128,
                updated_by,
            },
        );
        Ok(())
    }

    // ----------------------------------------------------------------
    // Issue #655: staged mainnet rollout caps
    // ----------------------------------------------------------------
    /// Current per-invoice amount cap (0 = uncapped).
    /// Access: Anyone
    pub fn max_invoice_amount(env: Env) -> i128 {
        get_max_invoice_amount(&env)
    }

/// Update the maximum single-invoice amount. Intended to be raised over
///
/// # Arguments
/// * `env` — host environment
/// * `value` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn set_max_invoice_amount(env: Env, value: i128) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(
            &env,
            "set_max_invoice_amount",
            ECONOMIC_PARAM_COOLDOWN_LEDGERS,
        )?;
        let updated_by = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        let old_value = get_max_invoice_amount(&env);
        set_max_invoice_amount(&env, value);
        let pn = Symbol::new(&env, "max_invoice_amount");
        env.events().publish(
            (
                Symbol::new(&env, "parameter_updated"),
                pn.clone(),
                updated_by.clone(),
            ),
            ParameterUpdated {
                param_name: pn,
                old_value,
                new_value: value,
                updated_by,
            },
        );
        Ok(())
    }

    /// Current cumulative funded-volume cap for `token` (0 = uncapped).
    /// Access: Anyone
    pub fn token_volume_cap(env: Env, token: Address) -> i128 {
        get_token_volume_cap(&env, &token)
    }

/// Update the cumulative funded-volume cap for `token`. Intended to be
///
/// # Arguments
/// * `env` — host environment
/// * `token` — see signature
/// * `value` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * `Unauthorized` if caller is not admin; plus validation errors
///
/// Access: Admin only
pub fn set_token_volume_cap(
        env: Env,
        token: Address,
        value: i128,
    ) -> Result<(), ContractError> {
        require_admin(&env)?;
        check_rate_limit(
            &env,
            "set_token_volume_cap",
            ECONOMIC_PARAM_COOLDOWN_LEDGERS,
        )?;
        let updated_by = get_admin(&env).ok_or(ContractError::Unauthorized)?;
        let old_value = get_token_volume_cap(&env, &token);
        set_token_volume_cap(&env, &token, value);
        // Note: the target token is not carried in the event topics (kept at
        // 3, matching every other parameter_updated event in this contract)
        // — it is visible in the `set_token_volume_cap` call's own arguments
        // on-chain, and callers needing it per-event should track via
        // `token_volume_cap(token)` reads rather than topic filtering.
        let pn = Symbol::new(&env, "token_volume_cap");
        env.events().publish(
            (
                Symbol::new(&env, "parameter_updated"),
                pn.clone(),
                updated_by.clone(),
            ),
            ParameterUpdated {
                param_name: pn,
                old_value,
                new_value: value,
                updated_by,
            },
        );
        Ok(())
    }

    // ----------------------------------------------------------------
    // suggested_discount_rate
    // ----------------------------------------------------------------
    /// Access: Anyone
    pub fn suggested_discount_rate(env: Env, payer: Address) -> u32 {
        let score = get_payer_score(&env, &payer);
        let capped = score.min(100);
        let rate = 500 + (100 - capped) * 5;
        rate.max(50)
    }

    /// Returns the invoice with the given `invoice_id`.
    ///
    /// This is a read-only view method that returns the full `Invoice`
    /// struct, including submitter, payer, LP, token, amount, discount rate,
    /// due date, status, and funding state.
    ///
    /// # Errors
    ///
    /// Returns `ContractError::InvoiceNotFound` if the invoice does not exist.
    // ----------------------------------------------------------------
    // get_invoice
    // ----------------------------------------------------------------
    /// Access: Anyone
    pub fn get_invoice(env: Env, invoice_id: u64) -> Result<Invoice, ContractError> {
        if !invoice_exists(&env, invoice_id) {
            return Err(ContractError::InvoiceNotFound);
        }
        try_load_invoice(&env, invoice_id).ok_or(ContractError::InvoiceNotFound)
    }

    /// Access: Anyone
    pub fn get_invoice_count(env: Env) -> u64 {
        crate::invoice::read_next_invoice_id(&env).saturating_sub(1)
    }

    // ----------------------------------------------------------------
    // query_nft_metadata
    // ----------------------------------------------------------------
/// Get NFT metadata for an invoice
///
/// Access: Anyone
pub fn query_nft_metadata(env: Env, invoice_id: u64) -> Option<crate::nft::InvoiceNftMetadata> {
        crate::nft::query_nft_metadata(env, invoice_id)
    }

    // ----------------------------------------------------------------
    // query_nft_owner
    // ----------------------------------------------------------------
/// Get the owner of an invoice NFT
///
/// Access: Anyone
pub fn query_nft_owner(env: Env, invoice_id: u64) -> Option<Address> {
        crate::nft::query_nft_owner(env, invoice_id)
    }
}

// ----------------------------------------------------------------
// TOKEN HELPERS
// ----------------------------------------------------------------

fn token_client<'a>(env: &'a Env, token: &Address) -> TokenClient<'a> {
    TokenClient::new(env, token)
}

/// Issue #1160: every fee-setting path (direct admin, governance via
/// `update_fee_rate` / `update_fee_tiers`, multisig) shares this bound.
fn validate_fee_rate(rate: u32) -> Result<(), ContractError> {
    if rate > MAX_PROTOCOL_FEE_BPS {
        return Err(ContractError::InvalidFeeRate);
    }
    Ok(())
}

/// Issue #1160: the stored maximum discount gates `update_invoice` and
/// batch submission, so it must not exceed the hard cap `submit_invoice`
/// already enforces; a discount above 100% makes funding cost negative.
fn validate_max_discount(rate: u32) -> Result<(), ContractError> {
    if rate > MAX_DISCOUNT_RATE {
        return Err(ContractError::InvalidDiscountRate);
    }
    Ok(())
}

fn discount_rate_as_i128(rate: u32) -> i128 {
    rate as i128
}

/// Compute 10^exp as i128 without std.  Used for token-decimal scaling.
/// Saturates at i128::MAX to prevent overflow for extreme inputs (max useful
/// value is 10^18 which fits comfortably inside i128).
fn ten_pow(exp: u32) -> i128 {
    let mut result: i128 = 1;
    for _ in 0..exp {
        result = result.saturating_mul(10);
    }
    result
}

// ----------------------------------------------------------------
// XLM PRECISION HANDLING
// ----------------------------------------------------------------
/// Check if a token address is the XLM SAC address
fn is_xlm_token(env: &Env, token: &Address) -> bool {
    if let Some(config) = crate::storage::get_config(env) {
        token == &config.xlm_sac_address
    } else {
        false
    }
}

/// Convert amount from XLM precision (7 decimals) to contract precision
fn normalize_xlm_amount(amount: i128) -> i128 {
    amount
}

/// Check if a token address is the USDC address
fn is_usdc_token(env: &Env, token: &Address) -> bool {
    if let Some(config) = crate::storage::get_config(env) {
        token == &config.usdc_sac_address
    } else {
        false
    }
}

/// Convert amount from USDC precision (6 decimals) to contract precision
fn normalize_usdc_amount(amount: i128) -> i128 {
    amount
}

/// Check if a token address is the EURC address
fn is_eurc_token(env: &Env, token: &Address) -> bool {
    if let Some(config) = crate::storage::get_config(env) {
        token == &config.eurc_sac_address
    } else {
        false
    }
}

/// Convert amount from EURC precision (6 decimals) to contract precision
fn normalize_eurc_amount(amount: i128) -> i128 {
    amount
}

/// Referral accounting (audited; see docs/referral-audit.md).
///
/// The *only* writer of `DataKey::ReferralCount`. It is called exactly once per
/// successfully created invoice, from `submit_invoice` and
/// `submit_invoices_batch`, after every validation has passed. There is no
/// entry point that sets, edits, decrements or resets a count, and the
/// `referral_code` stored on an invoice is immutable after submission.
///
/// `ReferralCode::None` is a no-op. The increment is checked and fails closed
/// with `ArithmeticOverflow` (practically unreachable for a `u64`) instead of
/// wrapping or trapping.
fn record_referral(env: &Env, referral_code: &ReferralCode) -> Result<(), ContractError> {
    if let ReferralCode::Present(code) = referral_code {
        let key = crate::storage::DataKey::ReferralCount(code.clone());
        let current: u64 = env.storage().persistent().get(&key).unwrap_or(0);
        let next = current
            .checked_add(1)
            .ok_or(ContractError::ArithmeticOverflow)?;
        env.storage().persistent().set(&key, &next);
    }
    Ok(())
}

/// Validate invoice terms using the decimal precision stored for `token`.
///
/// The minimum accepted amount is `1` whole unit in the token's own precision:
/// - 6-decimal token (USDC): minimum = 1_000_000  (= 1 USDC)
/// - 7-decimal token (XLM):  minimum = 10_000_000 (= 1 XLM)
///
/// Fails with `TokenDecimalsNotConfigured` when no decimals are registered
/// for the token. This previously fell back silently to 6 (Issue #1070).
///
/// Issue #1051: this is the *only* amount-floor entry point. The former
/// decimals-blind `validate_invoice_terms` helper (which used a hardcoded
/// 6-decimal floor) was removed so no call-site can compare amounts against an
/// assumed scale.
fn validate_invoice_terms_with_token(
    env: &Env,
    amount: i128,
    due_date: u64,
    discount_rate: u32,
    token: &Address,
) -> Result<(), ContractError> {
    let decimals = token_safety::registered_token_decimals(env, token)?;

    let min_amount: i128 = ten_pow(decimals);
    validate_invoice_terms_for_min(env, amount, min_amount, due_date, discount_rate)
}

/// Core validation logic shared by the two public entry points above.
fn validate_invoice_terms_for_min(
    env: &Env,
    amount: i128,
    min_amount: i128,
    due_date: u64,
    discount_rate: u32,
) -> Result<(), ContractError> {
    if amount < min_amount {
        return Err(ContractError::InvalidAmount);
    }

    let max_rate: u32 = env
        .storage()
        .instance()
        .get(&crate::storage::DataKey::MaxDiscountRate)
        .unwrap_or(5000);
    if discount_rate == 0 || discount_rate > max_rate {
        return Err(ContractError::InvalidDiscountRate);
    }

    // The on-chain storage representation now uses u32 timestamps.
    if due_date > u64::from(u32::MAX) {
        return Err(ContractError::InvalidDueDate);
    }

    let now = env.ledger().timestamp();

    // Validate due date is in the future
    if due_date <= now {
        return Err(ContractError::InvalidDueDate);
    }

    if due_date < now.saturating_add(MIN_INVOICE_DURATION) {
        return Err(ContractError::DueDateTooSoon);
    }

    if due_date > now.saturating_add(MAX_INVOICE_DURATION) {
        return Err(ContractError::DueDateTooFar);
    }

    Ok(())
}

// ----------------------------------------------------------------
// FEE-TIER / SETTLEMENT-ROUNDING INVARIANTS (Issue #1179)
//
// `mark_paid` splits the settled amount into a protocol fee (to the admin)
// and a distribution (to the funding LPs). See docs/fee-tier-settlement.md
// for the verified behavior and the residual risk.
//
// INV-FEE1: `effective_fee_rate` uses the tier table whenever it is
//   non-empty and falls back to the flat `FeeRate` only when empty; the flat
//   rate is not a floor once any tier exists.
// INV-FEE2: the selected tier is the last entry in *storage order* whose
//   `min_amount <= invoice_amount` — not the greatest threshold.
//   `update_fee_tiers` does not sort the table.
// INV-FEE3: if no tier's `min_amount` is <= the amount, the effective rate is
//   0 (no fee); the lowest bracket's rate is not used as a minimum.
// INV-FEE4: the tier table is bounded by `MAX_FEE_TIERS` (20);
//   `update_fee_tiers` rejects a larger table with `TooManyFeeTiers`.
// INV-FEE5: `protocol_fee = floor(amount * rate / 10_000)`; for rate <= 10_000
//   the fee never exceeds the amount and `distribute = amount - fee >= 0`.
// INV-FEE6: with a single funder holding the whole amount,
//   `protocol_fee + funder_share == amount` exactly (contract balance
//   unchanged by settlement).
// INV-FEE7: the fee division truncates down; the discarded remainder is a
//   sub-unit amount, never rounded up.
// INV-FEE8: each `funder_share = floor(distribute * fund_amount / amount)`
//   truncates down too; `sum(shares) <= distribute`, and the difference
//   (dust, in `[0, N)`) stays in the contract — not redistributed, no sweep.
//
// Verified by tests_fee_tiers_rounding.rs. Residual risk (no on-chain fee
// ceiling, unsorted/unvalidated tables, silent overflow→0) is enumerated in
// the doc, not covered here.
// ----------------------------------------------------------------
// ----------------------------------------------------------------
// FAILED-TRANSFER / PAYOUT ROLLBACK INVARIANTS (Issue #1178)
//
// A failed token transfer on a funded payout path must leave no trace.
// See docs/failed-transfer-rollback.md for the path table and evidence.
//
// INV-FT1: Every funded payout (freelancer advance in `fund_invoice`,
//   funder/protocol-fee distributions in `mark_paid`, refunds in
//   `cancel_invoice`, `claim_default` and `resolve_dispute`, and the escrow
//   release in `claim_pending_payout`) routes through token_safety's
//   `transfer_out_strict` / `pay_or_escrow` / `claim_pending`.
// INV-FT2: Those entry points follow Checks-Effects-Interactions: the
//   terminal status / accounting write and `save_invoice` happen *before*
//   the external transfer loop (see the `// CEI:` markers), and
//   `claim_pending` clears the escrow before its transfer. On a trap the
//   Soroban host rolls the whole invocation back, so the pre-transfer writes
//   are undone together with the failed transfer — never left half-applied.
// INV-FT3: A frozen *recipient* is escrowed (no transfer, no failure); a
//   frozen *initiator* is rejected earlier with `AccountFrozen`. Neither
//   path is a failed-transfer rollback.
// INV-FT4: `ensure_spendable` may reject a payout with the typed
//   `InsufficientContractBalance` before any token call; that is a checked
//   error path, distinct from a token that traps mid-transfer.
//
// Verified by tests_failed_payout_rollback.rs (VF-1..VF-7 in the doc).
// Residual risk (non-trapping misbehaving tokens; intentional `try_*`
// graceful degradations) is enumerated in the doc, not covered here.
// ----------------------------------------------------------------
// ----------------------------------------------------------------
// APPROVED-TOKEN ALLOWLIST INVARIANTS (Issue #1176)
//
// Single source of truth for "is this token usable". See
// docs/token-allowlist-invariants.md for the full audit.
//
// INV-AL1: resolution order is (1) an explicit `DataKey::ApprovedToken`
//   flag, which is authoritative once written, then (2) the Config-wired
//   bootstrap tokens, then (3) false. Because the explicit flag wins, a
//   `false` written by `remove_token` never falls through to re-approve a
//   core token.
// INV-AL2: every gate returns `ContractError::Unauthorized` for an
//   unapproved token, and (on submission paths) does so *before* decimals
//   or amount validation, so the error is always `Unauthorized`.
// INV-AL3: the gate is applied at submission (`submit_invoice`,
//   `submit_invoices_batch`, `convert_invoice_token` target,
//   `correct_token_decimals`) and at funding (`fund_invoice`, Issue #19).
//   `mark_paid` / settlement is deliberately NOT gated, so committed
//   principal in a token removed mid-flight can still be repaid.
// INV-AL4: `add_token` (re)approves; `remove_token` sets the explicit flag
//   to false and prunes `TokenList` but leaves `TokenDecimals` intact.
// ----------------------------------------------------------------
fn is_approved_token(env: &Env, token: &Address) -> bool {
    // The explicit allowlist flag is authoritative once set — `initialize()`
    // sets it `true` for the three core tokens (USDC/EURC/XLM) and
    // `remove_token()` sets it `false`, so an explicit `false` here means
    // the token was deliberately removed and must not fall through to the
    // Config-based check below (which would otherwise re-approve a removed
    // core token unconditionally).
    if let Some(approved) = env
        .storage()
        .persistent()
        .get::<_, bool>(&crate::storage::DataKey::ApprovedToken(token.clone()))
    {
        return approved;
    }

    // No explicit flag has ever been recorded for this token — fall back to
    // the wired tokens in Config (covers state that predates the explicit
    // ApprovedToken flag).
    if let Some(config) = crate::storage::get_config(env) {
        if token == &config.usdc_sac_address
            || token == &config.eurc_sac_address
            || token == &config.xlm_sac_address
        {
            return true;
        }
    }

    false
}

fn notify_distribution_funding(env: &Env, lp: &Address, amount_usdc_equivalent: i128) {
    let Some(dist_contract) = env
        .storage()
        .instance()
        .get::<_, Address>(&crate::storage::DataKey::DistributionContract)
    else {
        return;
    };

    let args = vec![
        env,
        lp.clone().into_val(env),
        amount_usdc_equivalent.into_val(env),
    ];
    env.invoke_contract::<()>(&dist_contract, &Symbol::new(env, "accrue_lp"), args);
}

fn notify_distribution_settlement(
    env: &Env,
    freelancer: &Address,
    payer: &Address,
    settled_on_time: bool,
) {
    let Some(dist_contract) = env
        .storage()
        .instance()
        .get::<_, Address>(&crate::storage::DataKey::DistributionContract)
    else {
        return;
    };

    let args = vec![
        env,
        freelancer.clone().into_val(env),
        payer.clone().into_val(env),
        settled_on_time.into_val(env),
    ];
    env.invoke_contract::<()>(&dist_contract, &Symbol::new(env, "accrue_settlement"), args);
}

// ----------------------------------------------------------------
// TEST MODULES
// ----------------------------------------------------------------

pub(crate) mod test;
// Issue #124 / #641 / #639: multisig admin module + error-path coverage
// (AlreadySigned / ProposalExpired / ThresholdNotReached).
mod tests_insurance_integration;
mod tests_lifecycle_integration;
mod tests_min_invoice_amount;
mod tests_multisig_admin;
mod tests_new_features;
mod tests_oracle_registry;
mod tests_storage;
mod tests_storage_layout;
// Issue #MEV-1: resolve_fund_queue maturity delay
mod tests_mev_mitigation;
// Issue #1012: archival/retention tests for fund-queue state (Issues
// #1011/#1013/#1014/#1015)
mod tests_queue_archival;
// Issue #1018: property tests generalizing #1012's renewal/archival
// scenarios across arbitrary join-spacing sequences
mod tests_queue_renewal_proptest;
// Issue #1017: resolve_fund_queue must not finalize a queue's unresolved
// economic state once the invoice has already been cancelled/expired/etc.
mod tests_queue_status_gate;
// Issue #76 / #1066: execution-cost benchmarks + absolute WASM/instruction
// thresholds. Previously present but never registered, so it never ran and
// had drifted out of sync with the current contract API.
mod tests_benchmarks;
// Issue #1067: a trapped resource-limit invocation must roll back
// atomically (no partial storage writes, no stranded token transfer).
mod tests_resource_limit_failure;
// Issue #1178: a failed Soroban token transfer on any funded payout path
// (freelancer advance, funder distribution, protocol fee, cancel/default
// refunds, upheld-dispute refunds, escrow release) must roll back the whole
// invocation — invoice, funder list, volume counter and balances unchanged.
mod tests_failed_payout_rollback;
// Issue #1179: the effective-fee-rate selection (flat vs tiered) and the
// integer-truncation rounding of the settlement split must be pinned:
// tier walk order, the zero-fee floor below the lowest bracket, fee/share
// truncation, and the dust retained in the contract.
mod tests_fee_tiers_rounding;
// Issue #invoice-count: get_invoice_count underflow safety
mod tests_invoice_count;
// Issue #batch-reputation: batch_submit increments invoices_submitted
mod tests_batch_submit_reputation;
// Audit: submit_invoices_batch partial-failure / atomicity
mod tests_batch_atomicity;
// Audit: top-payer ranking determinism
mod tests_top_payers;
// Issue #pause-checks: expire_invoice and appeal_default pause guards
mod tests_pause_checks;
// Economic security regression suite (threat-model B0/B1/D1) — declared here
// so the consolidated `es_*` tests run in every required CI cargo test pass.
mod tests_economic_security;
// Issue #34 reputation-weighted queue was previously ORPHANED (file present
// but never declared), so its queue-integrity/griefing guards never ran.
mod tests_lp_priority_queue;
// Issue #848: ADR-011 reputation cross-contract consistency audit
mod tests_reputation_state_isolation;
// Issue: payer reputation history / top-payer ranking vs lifecycle events.
// Previously ORPHANED (file present but never declared), so it never ran.
mod tests_reputation_proptest;
// Issue #849: ADR-004 lazy reputation decay multi-year idle coverage
mod tests_reputation_decay_long_idle;
// Issue #850: ADR-007 NFT event emission verification
mod tests_nft_event_emission;
// Issue #851: NFT transfer reputation and insurance consistency
mod tests_nft_transfer_consistency;
// Issues #914, #915, #916, #918: Configuration parameter bounds validation
mod tests_config_parameter_bounds;
// Issues #1070–#1073: token decimals, SAC authorization, frozen accounts, clawback
mod tests_token_safety;
// Issue #1025: Benchmark extension cost at maximum depth and queue TTL / pause controls
mod tests_max_depth_extension;
// Issue #1027: Focused tests for join-order tie-breaking replacement
mod tests_tie_breaking;
// Issue #1160: custody, payout and refund accounting regressions
mod tests_custody_accounting;
// Issue #1161: privileged-control (authority matrix) regression suite
mod tests_authority_matrix;
// Issue #1362: funding allocation summary regression suite
mod tests_funding_allocation;
// Issue #1364: pending refund liability breakdown regression suite
mod tests_pending_refund_breakdown;
// Issues #1365/#1366: verified-price provenance and per-source health
mod tests_oracle_price_diagnostics;
// Issue #1378: evidence commitment retention regression suite
mod tests_evidence_commitment_retention;
// Issue #1377: conversion token-native amount regression suite
mod tests_conversion_token_native_amounts;
// Issue #1376: terminal-transition event-to-state regression suite
mod tests_terminal_event_state_matrix;
