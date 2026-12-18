//! ILN Governance Contract
//!
//! Issue #59 — GovernanceProposal struct with full spec fields.
//! Issue #61 — cast_vote() with anti-double-vote protection and VoteCast event.
//! Issue #64 — delegate_votes() / undelegate_votes() with transitive delegation
//!             and cycle detection.
//! Issue #68 — veto_proposal() admin emergency block with governance-controlled
//!             disable mechanism.
//! Issue #981 — disable_veto_power() requires an active execution timelock, and
//!             the timelock cannot be lowered below that floor once the veto is gone.
//! Issue #982 — every proposal persists the timelock policy version it was
//!             created and queued under; policy drift can only lengthen its delay.

const MAX_PATH_HOPS: u32 = 32; // hard ceiling, whatever the config says

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PathStatus {
    Terminal,    // reached an address that delegates to nobody
    Cycle,       // last entry in `visited` is the repeated address
    MissingEdge, // the starting address has no delegation
    DepthLimit,  // more edges exist beyond the configured depth
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DelegationPath {
    pub visited: Vec<Address>,
    pub status: PathStatus,
}

pub fn get_delegation_path(env: Env, delegator: Address) -> DelegationPath {
    // Use the same value your internal traversal uses
    let max = Self::max_delegation_depth(&env).min(MAX_PATH_HOPS);
    let mut visited = Vec::new(&env);
    visited.push_back(delegator.clone());
    let mut current = delegator;
    let mut hops = 0u32;

    let status = loop {
        // Use your actual forward-delegation key and storage type
        let next: Option<Address> = env
            .storage()
            .persistent()
            .get(&StorageKey::Delegate(current.clone()));

        let Some(next) = next else {
            break if hops == 0 { PathStatus::MissingEdge } else { PathStatus::Terminal };
        };
        if visited.contains(&next) {
            visited.push_back(next);
            break PathStatus::Cycle;
        }
        if hops == max {
            break PathStatus::DepthLimit;
        }
        visited.push_back(next.clone());
        current = next;
        hops += 1;
    };

    DelegationPath { visited, status }
}

#![no_std]

#[cfg(test)]
extern crate std;

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, panic_with_error,
    token::Client as TokenClient, vec, Address, BytesN, Env, IntoVal, Map, Symbol, Vec,
};

/// Vote receipts only need to outlive the active voting window.
const VOTE_RECEIPT_TTL_THRESHOLD_LEDGERS: u32 = 50_000;
const VOTE_RECEIPT_TTL_LEDGERS: u32 = 69_120;
/// Default minimum quorum = 10% (1000 bps).
const DEFAULT_MIN_QUORUM_BPS: u32 = 1_000;
/// Default voting window: 3 days at ~5 s/ledger ≈ 51_840 ledgers.
/// Expressed in seconds to match `env.ledger().timestamp()`.
const VOTING_PERIOD_SECS: u64 = 259_200;
/// Default minimum token balance required to submit a proposal (1 000 stroops).
const DEFAULT_MIN_PROPOSAL_BALANCE: i128 = 1_000;
/// Issue #814: default forfeitable proposal deposit (0 = disabled, backwards
/// compatible). Governance can raise via `set_min_proposal_deposit`.
const DEFAULT_PROPOSAL_DEPOSIT: i128 = 0;
/// Issue #805: minimum number of ledgers a voter's balance checkpoint must
/// predate a proposal's creation ledger before it can back a vote on that
/// proposal (~50 s at 5 s/ledger). An atomic flash loan lives and is repaid
/// inside a single transaction, so it can never age a checkpoint past this
/// bound — closing the same-transaction first-vote snapshot exploit without
/// requiring on-chain enumeration of all token holders (infeasible in
/// Soroban). Honest holders checkpoint once via `checkpoint_balance` (also
/// recorded automatically at `create_proposal`) and are then eligible on all
/// later proposals.
const MIN_VOTE_HOLD_LEDGERS: u32 = 10;

/// Vote receipts (`HasVoted`) must outlive the voting window, otherwise an
/// expired receipt would let a voter vote twice (#1002). Assumes ledgers close
/// no slower than 5 s apiece. Checked at compile time.
const _: () = assert!((VOTE_RECEIPT_TTL_LEDGERS as u64) * 5 > VOTING_PERIOD_SECS);

/// Default maximum transitive delegation chain depth.
const DEFAULT_MAX_DELEGATION_DEPTH: u32 = 10;

/// Issue #981: minimum execution delay (in ledgers) that counts as an
/// "active" timelock — ~24 h at ~5 s/ledger. `disable_veto_power` refuses to
/// run below this floor, and once the veto is disabled `set_execution_delay`
/// cannot drop below it, so the protocol is never left with neither a veto
/// nor an execution delay (ADR-005).
pub const MIN_ACTIVE_TIMELOCK_LEDGERS: u32 = 17_280;
/// Issue #985: production floor for the execution delay once the veto is
/// retired (same value as the active-timelock floor above).
pub const MIN_PRODUCTION_EXECUTION_DELAY_LEDGERS: u32 = MIN_ACTIVE_TIMELOCK_LEDGERS;
/// Issue #995: ceiling for the execution delay (30 days at ~5 s/ledger) so a
/// mis-set delay cannot deadlock governance.
pub const MAX_EXECUTION_DELAY_LEDGERS: u32 = 518_400;
/// Issue #982: timelock policy version written at `initialize`. Contracts
/// upgraded from a pre-#982 build have no stored version and read as `0`.
const INITIAL_TIMELOCK_POLICY_VERSION: u32 = 1;

// ================================================================
// Governance error enum
// ================================================================

#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum GovernanceError {
    AlreadyInitialized = 1,
    ProposalNotFound = 2,
    VotingEnded = 3,
    ProposalNotActive = 4,
    NoVotingPower = 5,
    AlreadyVoted = 6,
    VotingOngoing = 7,
    QuorumNotReached = 8,
    ProposalRejected = 9,
    AlreadyResolved = 10,
    /// Issue #64: Delegating to self is not allowed.
    CannotDelegateToSelf = 11,
    /// Issue #64: Delegation would create a cycle.
    DelegationCyclePrevented = 12,
    TimelockNotExpired = 13,
    Unauthorized = 14,
    /// Invalid quorum basis points (must be 1..=10_000).
    InvalidQuorumBps = 15,
    /// Issue #68: caller is not the admin.
    NotAdmin = 16,
    /// Issue #68: proposal cannot be vetoed in its current status.
    NotVetoable = 17,
    /// Issue #68: admin veto power has been disabled by governance.
    VetoPowerDisabled = 18,
    /// Proposer does not hold the minimum required token balance.
    InsufficientProposerBalance = 19,
    /// Issue #531: the cross-contract execution call failed. The proposal
    /// remains in `Passed` status so `execute_proposal` can be retried.
    ExecutionFailed = 20,
    /// Delegation chain exceeds the maximum depth cap.
    MaxDelegationDepthExceeded = 21,
    /// Issue #642: veto multisig has not been configured yet.
    VetoMultisigNotConfigured = 22,
    /// Issue #642: caller is not a configured veto signer.
    NotVetoSigner = 23,
    /// Issue #642: this signer has already approved the veto for this proposal.
    VetoAlreadyApproved = 24,
    /// Issue #642: signer list/threshold combination is invalid (empty
    /// signer set, duplicate signer, or threshold outside `1..=signers.len()`).
    InvalidVetoMultisigConfig = 25,
    /// Issue #814: configured deposit amount is invalid (negative).
    InvalidProposalDeposit = 26,
    /// Issue #814: deposit for this proposal was already settled (refunded
    /// or forfeited) — prevents double-refund / double-forfeit.
    DepositAlreadySettled = 27,
    /// #844: contract called before `initialize()`.
    NotInitialized = 28,
    /// #999: the requested proposal status change is not a legal forward
    /// transition (see `ProposalStatus` lifecycle). Terminal states
    /// (`Rejected`, `Executed`, `Vetoed`) can never be left.
    InvalidStateTransition = 29,
    /// #995: the proposal's `eta_ledger` cannot be computed (arithmetic
    /// overflow) — the Passed transition fails closed instead of saturating.
    InvalidTimelock = 30,
    /// #995: requested execution delay exceeds `MAX_EXECUTION_DELAY_LEDGERS`.
    InvalidExecutionDelay = 31,
    // ── Variants referenced by merged code but dropped by a bad merge ──
    // (restored so the crate compiles; codes appended, existing codes unchanged)
    /// Issue #805: voter's balance checkpoint is younger than the holding period.
    InsufficientHoldingPeriod = 32,
    /// #1000: proposal was cancelled/superseded and can no longer execute.
    ProposalCancelled = 33,
    /// #1003: quorum inputs (total supply / quorum bps) are missing — fail closed.
    QuorumDataMissing = 34,
    /// #1004: vote tallies are negative or overflowed.
    InvalidVoteAccounting = 35,
    /// #1006: proposal storage is missing or its id does not match.
    ProposalStorageCorrupt = 36,
    /// #985: execution delay is outside the production bounds.
    ExecutionDelayOutOfBounds = 37,
    /// #989: the requested veto state transition is not allowed.
    InvalidVetoTransition = 38,
    /// #990: veto power has already been disabled.
    VetoPowerAlreadyDisabled = 39,
    /// #988: veto multisig signers have not consented to the reason hash.
    ConsentRequired = 40,
    /// #986: proposal already has a permanent execution record.
    ProposalAlreadyExecuted = 41,
    /// #998: caller is not the proposer bound at `create_proposal`.
    ProposerIdentityMismatch = 42,
    /// #1001: no snapshot ledger is recorded for this proposal.
    SnapshotLedgerMissing = 43,
    /// Issue #983: Reducing execution delay is blocked while scheduled
    /// proposals are pending in timelock, preventing delay reduction from bypassing them.
    DelayReductionBypassesScheduled = 44,
    /// Issue #984: Governance execution is currently paused.
    ContractPaused = 45,
    /// Issue #988: Signer's reason hash does not match the reason hash consented
    /// to by prior veto approvals for this proposal.
    VetoReasonMismatch = 46,
    /// Issue #981: the execution delay is below `MIN_ACTIVE_TIMELOCK_LEDGERS`.
    /// (Restored after a bad merge; code 29 is taken by `InvalidStateTransition`
    /// in the current enum, so this one is appended at 47.)
    TimelockNotActive = 47,
    /// Issue #1204: `set_min_proposal_balance` was given a non-positive
    /// threshold, which would disable the proposer holding gate entirely.
    InvalidMinProposalBalance = 48,
}

// ================================================================
// ProposalAction
// ================================================================

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum ProposalAction {
    UpdateFeeRate(u32),
    /// Add a token to the allowlist. The tuple carries the token address and
    /// its decimal precision (e.g. 6 for USDC, 7 for XLM) — required since
    /// Issue #23 introduced the token decimals registry.
    AddToken(Address, u32),
    RemoveToken(Address),
    UpdateMaxDiscountRate(u32),
    /// Issue #545: Update reputation decay parameters on the ILN contract.
    /// Tuple: (rate_bps, period_ledgers)
    UpdateDecayParams(u32, u64),
    /// Issue #544: Update distribution reward parameters.
    /// Tuple: (half_token, hundred_usdc_stroops, lp_multiplier)
    UpdateDistributionRewardParams(i128, i128, i128),
    /// Issue #533: Update fee tier configuration on the ILN contract.
    UpdateFeeTiers(Vec<FeeTierConfig>),
    /// Issue #539: Upgrade the ILN contract WASM via governance vote.
    Upgrade(BytesN<32>),
    /// Update LP reward rate (in stroops per 100 USDC volume).
    UpdateLpRewardRate(i128),
    /// Update freelancer reward rate (in stroops per settlement).
    UpdateFreelancerRewardRate(i128),
    /// Update payer reward rate (in stroops per on-time settlement).
    UpdatePayerRewardRate(i128),
    /// Update insurance pool coverage cap (in stroops).
    UpdateInsuranceCoverageCap(i128),
    /// Update insurance pool premium rates (in bps).
    UpdateInsurancePremiumRate(u32),
    /// Issue #532: register (or update) the default oracle for a feed type
    /// on the ILN contract's oracle registry.
    RegisterOracle(OracleFeedType, Address),
    /// Issue #532: remove the default oracle for a feed type from the ILN
    /// contract's oracle registry.
    RemoveOracle(OracleFeedType),
    /// Issue #532: register (or update) a per-token override oracle for a
    /// feed type on the ILN contract's oracle registry. Tuple: (feed_type,
    /// token, oracle) — takes priority over the feed-type-wide default
    /// registered via `RegisterOracle` when resolving the oracle for this
    /// exact token.
    RegisterTokenOracle(OracleFeedType, Address, Address),
    /// Issue #704: update reputation_bonus contract parameters.
    /// Tuple: (high_rep_threshold, bonus_bps, min_discount_rate_bps) —
    /// mirrors reputation_bonus::config::Config's fields.
    UpdateReputationBonusParams(u32, u32, u32),
    /// Issue #655: update the ILN contract's per-invoice size cap for a
    /// staged mainnet rollout (0 = uncapped). Raised over time as
    /// confidence in the deployment grows.
    UpdateMaxInvoiceAmount(i128),
    /// Issue #655: update the ILN contract's cumulative funded-volume cap
    /// for a given token, for a staged mainnet rollout (0 = uncapped).
    /// Tuple: (token, cap).
    UpdateTokenVolumeCap(Address, i128),
}

/// Issue #532: mirrors `invoice_liquidity::oracle_registry::OracleFeedType`.
/// Soroban contracts share no Rust types across crates — cross-contract
/// calls decode structurally (same unit-variant names, same order), the
/// same way `FeeTierConfig` below mirrors the ILN contract's fee tier
/// struct. Keep variant names/order in sync with the ILN contract's enum.
#[contracttype]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OracleFeedType {
    Price,
    Identity,
    Credit,
}

/// Issue #533: Fee tier configuration.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct FeeTierConfig {
    /// Minimum invoice amount for this tier (inclusive, in stroops).
    pub min_amount: i128,
    /// Fee rate in basis points for this tier.
    pub fee_rate_bps: u32,
}

// ================================================================
// ProposalStatus
// ================================================================

/// Proposal lifecycle (#999). Status is monotonic — it only moves forward:
///
/// ```text
/// Active ──> Passed ──> Executed
///   │           └─────> Vetoed
///   ├─────────────────> Rejected
///   └─────────────────> Vetoed
/// ```
///
/// `Rejected`, `Executed` and `Vetoed` are terminal. All writes go through
/// `GovContract::transition_status`, which enforces this table.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum ProposalStatus {
    Active,
    Passed,
    Rejected,
    Executed,
    /// Issue #68: proposal was blocked by the admin via veto_proposal().
    Vetoed,
}

// ================================================================
// BalanceCheckpoint struct
// ================================================================

/// Issue #805: a voter's proven balance and the ledger it was observed on.
///
/// A vote on a proposal created at ledger `C` may only draw on a checkpoint
/// with `ledger + MIN_VOTE_HOLD_LEDGERS <= C`, carrying
/// `min(checkpoint.balance, current_balance)` — so neither a flash-inflated
/// checkpoint nor a flash-inflated live balance can mint voting power.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct BalanceCheckpoint {
    pub balance: i128,
    pub ledger: u32,
}

// ================================================================
// GovernanceProposal struct
// ================================================================

#[contracttype]
#[derive(Clone, Debug)]
pub struct GovernanceProposal {
    pub id: u64,
    pub proposer: Address,
    pub description_hash: BytesN<32>,
    pub action_type: ProposalAction,
    pub proposed_value: i128,
    pub status: ProposalStatus,
    pub votes_for: i128,
    pub votes_against: i128,
    pub created_at: u64,
    pub voting_end: u64,
    pub eta_ledger: u32,
}

/// Issues #991/#993: single-call snapshot of the timelock / veto controls, so
/// operators and indexers can confirm the post-handoff posture (veto off,
/// timelock on) without stitching together several reads.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct TimelockStatus {
    /// Ledgers a passed proposal must wait before it can execute.
    pub execution_delay: u32,
    /// `true` while the multisig veto can still block proposals.
    pub veto_enabled: bool,
    /// Configured veto signer count (0 if unconfigured).
    pub veto_signer_count: u32,
    /// Configured veto approval threshold (0 if unconfigured).
    pub veto_threshold: u32,
}

// ================================================================
// Events
// ================================================================

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VoteCast {
    pub proposal_id: u64,
    pub voter: Address,
    pub support: bool,
    pub weight: i128,
}

/// Issue #64
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VotesDelegated {
    pub delegator: Address,
    pub delegate: Address,
}

/// Issue #64
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VotesUndelegated {
    pub delegator: Address,
}

/// Issue #980: emitted when a passed proposal is scheduled into the timelock.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct TimelockScheduled {
    pub proposal_id: u64,
    pub eta_ledger: u32,
    pub execution_delay: u32,
}

/// Issue #980: emitted when a timelocked proposal is executed.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct TimelockExecuted {
    pub proposal_id: u64,
    pub eta_ledger: u32,
    pub execution_ledger: u32,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalExecuted {
    pub proposal_id: u64,
    pub action_type: ProposalAction,
    pub proposed_value: i128,
    pub votes_for: i128,
    pub votes_against: i128,
}

/// Issue #531: emitted when a proposal's cross-contract execution call
/// fails. The proposal remains `Passed` (not `Executed`) so a subsequent
/// `execute_proposal` call can retry it.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalExecutionFailed {
    pub proposal_id: u64,
    pub action_type: ProposalAction,
}

/// Issue #1007: why a proposal transitioned `Active -> Rejected`.
#[contracttype]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RejectionReason {
    /// Total votes cast were below the configured quorum.
    QuorumNotReached,
    /// Quorum was met but `votes_for <= votes_against`.
    MajorityAgainst,
}

/// Issue #1007: emitted when voting closes and a proposal is rejected.
///
/// Soroban discards every event and storage write of a call that returns
/// `Err`, so the rejection is reported by a *successful* `execute_proposal`
/// call carrying this event rather than by `QuorumNotReached` /
/// `ProposalRejected` (those variants are retained for ABI stability).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalRejectedEvent {
    pub proposal_id: u64,
    pub reason: RejectionReason,
    pub votes_for: i128,
    pub votes_against: i128,
    /// Quorum (in votes) that applied when the proposal was rejected.
    pub quorum: i128,
}

/// Issue #68: emitted when the admin vetoes a proposal.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalVetoed {
    pub proposal_id: u64,
    pub admin: Address,
    pub reason_hash: BytesN<32>,
}

/// Emitted when a new governance proposal is created.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalCreated {
    pub proposal_id: u64,
    pub proposer: Address,
    pub action_type: ProposalAction,
    pub proposed_value: i128,
    pub voting_end: u64,
}

/// Emitted once, when the contract is initialised (Issue #538).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct GovernanceInitialized {
    pub iln_contract: Address,
    pub gov_token: Address,
    pub admin: Address,
}

/// Emitted whenever a governance-controlled numeric parameter changes
/// (Issue #538: event emission completeness audit).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct GovernanceParameterUpdated {
    pub param_name: Symbol,
    pub old_value: i128,
    pub new_value: i128,
}

/// Emitted when admin veto power is permanently disabled (Issue #68 / #538).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VetoPowerDisabled {
    pub disabled_by: Address,
}

/// Issue #990: permanent on-chain audit record of veto-power disablement.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VetoDisableRecord {
    pub authorized_by: Address,
    pub disabled_at_ledger: u32,
    /// All-zero when disabled through the legacy `disable_veto_power()` entry
    /// point (no reason supplied).
    pub reason_hash: BytesN<32>,
}

/// Issue #990: emitted when veto power is disabled.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VetoDisableRecorded {
    pub authorized_by: Address,
    pub disabled_at_ledger: u32,
    pub reason_hash: BytesN<32>,
}

/// Issue #989: per-proposal veto lifecycle (`Uninitiated -> Pending -> Executed`).
#[contracttype]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VetoStatus {
    Uninitiated = 0,
    Pending = 1,
    Executed = 2,
}

/// Issue #989: veto state-machine record for a proposal.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VetoState {
    pub status: VetoStatus,
    pub approvals_count: u32,
    pub threshold: u32,
    pub reason_hash: BytesN<32>,
}

/// Issue #989: emitted on every veto state transition.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VetoStateTransition {
    pub proposal_id: u64,
    pub previous_status: VetoStatus,
    pub new_status: VetoStatus,
    pub approvals_count: u32,
    pub threshold: u32,
}

/// Issue #982: emitted whenever the timelock policy (execution delay or
/// veto availability) changes, carrying the new policy version.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct TimelockPolicyUpdated {
    pub version: u32,
    pub execution_delay: u32,
    pub veto_enabled: bool,
}

/// Issue #982: the timelock policy a proposal was created and queued under.
///
/// Stored per proposal (bounded 1:1 with `Proposal(id)`) under
/// `StorageKey::ProposalTimelockPolicy(id)` rather than as new fields on
/// `GovernanceProposal`, so proposals persisted by an earlier build still
/// decode after an upgrade.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalTimelockPolicy {
    /// Policy version in force at `create_proposal`.
    pub created_version: u32,
    /// Execution delay (ledgers) in force at `create_proposal`.
    pub created_delay: u32,
    /// Whether the veto was enabled at `create_proposal`.
    pub created_veto_enabled: bool,
    /// `true` once `execute_proposal` has moved the proposal to `Passed`.
    pub queued: bool,
    /// Policy version in force when the proposal was queued (`Passed`).
    pub queued_version: u32,
    /// Ledger sequence at which the proposal was queued.
    pub queued_ledger: u32,
    /// Delay actually applied at queue time:
    /// `max(created_delay, delay in force at queue time)`.
    pub applied_delay: u32,
}

/// Issue #642: emitted when the veto multisig signer set / threshold is
/// (re)configured.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VetoMultisigConfigured {
    pub signers: Vec<Address>,
    pub threshold: u32,
}

/// Issue #814: emitted when a proposal deposit is escrowed at creation.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalDepositEscrowed {
    pub proposal_id: u64,
    pub proposer: Address,
    pub amount: i128,
}

/// Issue #814: emitted when a proposal deposit is refunded (Passed/Executed).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalDepositRefunded {
    pub proposal_id: u64,
    pub proposer: Address,
    pub amount: i128,
}

/// Issue #814: emitted when a proposal deposit is forfeited (Rejected/
/// expired-without-quorum / Vetoed). `sink` is the forfeiture destination
/// when one is configured, otherwise `None` (funds remain locked in the
/// governance contract, still unrecoverable by the proposer).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ProposalDepositForfeited {
    pub proposal_id: u64,
    pub proposer: Address,
    pub amount: i128,
    pub sink: Option<Address>,
}

/// Issue #642: emitted each time a configured veto signer approves a
/// pending veto that has not yet reached threshold.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct VetoApproved {
    pub proposal_id: u64,
    pub signer: Address,
    pub approvals: u32,
    pub threshold: u32,
}

/// Issue #984: emitted when governance execution is paused.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct GovernancePaused {
    pub admin: Address,
}

/// Issue #984: emitted when governance execution is unpaused.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct GovernanceUnpaused {
    pub admin: Address,
}

// ================================================================
// Storage keys
// ================================================================

#[contracttype]
pub enum StorageKey {
    IlnContract,
    GovToken,
    /// Configurable minimum participation required for proposal passing.
    /// Expressed in basis points (bps) of total supply, e.g. 1000 = 10%.
    MinQuorumBps,
    /// Issue #622: governance token total supply used as the quorum
    /// denominator. Seeded at `initialize` time and only updatable via the
    /// ILN-contract-gated `set_gov_token_total_supply` — no longer a
    /// caller-supplied `execute_proposal` argument.
    GovTokenTotalSupply,
    Proposal(u64),
    ProposalCount,
    VoteWeightSnapshot(u64, Address),
    HasVoted(u64, Address),
    /// Issue #530: `true` when vote weight is `sqrt(balance + delegated)`
    /// instead of linear. Defaults to `false` for backwards compatibility.
    QuadraticVotingEnabled,
    /// Issue #530: the actual weight applied to the tally for this voter on
    /// this proposal (post square-root transform when quadratic voting is
    /// enabled, otherwise equal to the linear balance). Recorded alongside
    /// `HasVoted` as the vote receipt.
    AppliedVoteWeight(u64, Address),
    /// Issue #64: forward delegation pointer — Delegation(X) = Y means X delegates to Y.
    Delegation(Address),
    /// Issue #64: running tally of total delegated weight pointing (transitively) at Address.
    DelegatedToMe(Address),
    ExecutionDelay,
    /// Issue #68: the admin address (set at initialise time).
    Admin,
    MaxDelegationDepth,
    /// Issue #68: when `true`, admin veto power is active; when `false`, it has been disabled.
    VetoPowerEnabled,
    /// Configurable minimum token balance a proposer must hold.
    MinProposalBalance,
    /// Issue #544: distribution contract address for reward param updates.
    DistributionContract,
    /// Issue #704: reputation_bonus contract address for
    /// UpdateReputationBonusParams execution.
    ReputationBonusContract,
    /// Issue #642: veto multisig signer set (replaces single-admin veto).
    VetoSigners,
    /// Issue #642: number of `VetoSigners` approvals required before a veto
    /// actually takes effect.
    VetoThreshold,
    /// Issue #642: signers who have already approved the pending veto of a
    /// given proposal (cleared once the veto executes).
    VetoApprovals(u64),
    /// Issue #814: governance-configurable forfeitable deposit escrowed at
    /// `create_proposal` (0 = disabled, default for backwards compatibility).
    MinProposalDeposit,
    /// Issue #814: optional forfeiture destination (treasury sink). When set,
    /// forfeited deposits are transferred there; when unset, forfeited funds
    /// stay locked in this contract (still unrecoverable by the proposer).
    ProposalDepositSink,
    /// Issue #814: escrowed deposit amount per proposal (removed on settle).
    ProposalDeposit(u64),
    /// Issue #814: `true` once a proposal's deposit has been settled
    /// (refunded or forfeited) — guards against double-refund.
    ProposalDepositSettled(u64),
    /// #1000: `(action kind) -> (created_at, proposal id)` of the most
    /// recently created proposal of that kind that has executed. One entry
    /// per action kind, so state stays bounded.
    LastExecuted(u32),
    /// Issue #805: last proven balance checkpoint per voter (see
    /// `BalanceCheckpoint`). Written by `checkpoint_balance` and (when
    /// absent) for the proposer at `create_proposal`.
    BalanceCheckpoint(Address),
    /// Issue #805: ledger sequence at which a proposal was created; the
    /// reference point for the `MIN_VOTE_HOLD_LEDGERS` eligibility rule.
    ProposalCreatedLedger(u64),
    /// Reverse delegation adjacency (delegatee -> delegators), used to
    /// enforce the delegation depth cap for every insertion order.
    Delegators(Address),
    /// Persistent double-vote guard: applied weight per (proposal, voter).
    VoteReceipt(u64, Address),
    /// Issue #1099: per-signer persistent mirror of `VetoApprovals`.
    VetoApprovalReceipt(u64, Address),
    /// Issue #989: Veto state machine record for a proposal.
    VetoState(u64),
    /// Issue #990: Record of veto power disable authorization and reason.
    VetoDisableRecord,
    /// Issue #986: Permanent execution record preventing replay of delayed proposals.
    ProposalExecutedRecord(u64),
    /// Issue #986: Global monotonic execution nonce.
    ExecutionNonce,
    /// Issue #988: Pending veto multisig consented reason hash.
    VetoReasonHash(u64),
    /// Issue #998: proposer bound at `create_proposal`, immutable thereafter.
    ProposalProposer(u64),
    /// Issue #1001: the checkpoint a voter's latest `checkpoint_balance`
    /// replaced, so an older eligible checkpoint stays usable.
    PriorBalanceCheckpoint(Address),
    /// Issue #983: Maximum eta_ledger across scheduled proposals in Passed status.
    MaxScheduledEta,
    /// Issue #984: Emergency pause state for proposal execution.
    Paused,
    /// Issue #982: current timelock policy version (absent = 0 on upgraded
    /// contracts that predate versioning).
    TimelockPolicyVersion,
    /// Issue #982: per-proposal timelock policy snapshot.
    ProposalTimelockPolicy(u64),
}

// ================================================================
// Contract
// ================================================================

#[contract]
pub struct GovContract;

#[contractimpl]
impl GovContract {
    // ── #844: helper to read the ILN contract address or return NotInitialized ──
    fn get_iln_contract(env: &Env) -> Result<Address, GovernanceError> {
        env.storage()
            .instance()
            .get(&StorageKey::IlnContract)
            .ok_or(GovernanceError::NotInitialized)
    }

    /// Same helper for the gov-token address — returns `NotInitialized` when
    /// the contract has not been initialized yet.
    fn get_gov_token(env: &Env) -> Result<Address, GovernanceError> {
        env.storage()
            .instance()
            .get(&StorageKey::GovToken)
            .ok_or(GovernanceError::NotInitialized)
    }

    /// Helper for the distribution contract address.
    fn get_distribution_contract(env: &Env) -> Result<Address, GovernanceError> {
        env.storage()
            .instance()
            .get(&StorageKey::DistributionContract)
            .ok_or(GovernanceError::NotInitialized)
    }

    /// Helper for the reputation bonus contract address.
    fn get_reputation_bonus_contract(env: &Env) -> Result<Address, GovernanceError> {
        env.storage()
            .instance()
            .get(&StorageKey::ReputationBonusContract)
            .ok_or(GovernanceError::NotInitialized)
    }

    /// #1006: load a proposal, failing closed. Ids that were never issued
    /// return `ProposalNotFound`; ids that were issued (<= `ProposalCount`)
    /// but whose entry is missing or carries a different id return
    /// `ProposalStorageCorrupt` rather than being treated as nonexistent.
    fn load_proposal(env: &Env, proposal_id: u64) -> Result<GovernanceProposal, GovernanceError> {
        let count: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::ProposalCount)
            .unwrap_or(0);
        if proposal_id == 0 || proposal_id > count {
            return Err(GovernanceError::ProposalNotFound);
        }
        let proposal: GovernanceProposal = env
            .storage()
            .persistent()
            .get(&StorageKey::Proposal(proposal_id))
            .ok_or(GovernanceError::ProposalStorageCorrupt)?;
        if proposal.id != proposal_id {
            return Err(GovernanceError::ProposalStorageCorrupt);
        }
        Ok(proposal)
    }

    /// #1000: stable discriminant per action kind (ignores payload).
    fn action_kind(action: &ProposalAction) -> u32 {
        match action {
            ProposalAction::UpdateFeeRate(_) => 0,
            ProposalAction::AddToken(..) => 1,
            ProposalAction::RemoveToken(_) => 2,
            ProposalAction::UpdateMaxDiscountRate(_) => 3,
            ProposalAction::UpdateDecayParams(..) => 4,
            ProposalAction::UpdateDistributionRewardParams(..) => 5,
            ProposalAction::UpdateFeeTiers(_) => 6,
            ProposalAction::Upgrade(_) => 7,
            ProposalAction::UpdateLpRewardRate(_) => 8,
            ProposalAction::UpdateFreelancerRewardRate(_) => 9,
            ProposalAction::UpdatePayerRewardRate(_) => 10,
            ProposalAction::UpdateInsuranceCoverageCap(_) => 11,
            ProposalAction::UpdateInsurancePremiumRate(_) => 12,
            ProposalAction::RegisterOracle(..) => 13,
            ProposalAction::RemoveOracle(_) => 14,
            ProposalAction::RegisterTokenOracle(..) => 15,
            ProposalAction::UpdateReputationBonusParams(..) => 16,
            ProposalAction::UpdateMaxInvoiceAmount(_) => 17,
            ProposalAction::UpdateTokenVolumeCap(..) => 18,
        }
    }

    // ── Initialise ────────────────────────────────────────────────

    /// `initialize` contract entry point.
///
/// Access: Anyone
pub fn initialize(
        env: Env,
        iln_contract: Address,
        distribution_contract: Address,
        reputation_bonus_contract: Address,
        gov_token: Address,
        admin: Address,
        gov_token_total_supply: i128,
    ) -> Result<(), GovernanceError> {
        if env.storage().instance().has(&StorageKey::IlnContract) {
            return Err(GovernanceError::AlreadyInitialized);
        }
        env.storage()
            .instance()
            .set(&StorageKey::IlnContract, &iln_contract);
        env.storage()
            .instance()
            .set(&StorageKey::DistributionContract, &distribution_contract);
        env.storage().instance().set(
            &StorageKey::ReputationBonusContract,
            &reputation_bonus_contract,
        );
        env.storage()
            .instance()
            .set(&StorageKey::GovToken, &gov_token);
        env.storage().instance().set(&StorageKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&StorageKey::VetoPowerEnabled, &true);
        env.storage().instance().set(
            &StorageKey::TimelockPolicyVersion,
            &INITIAL_TIMELOCK_POLICY_VERSION,
        );
        env.storage()
            .instance()
            .set(&StorageKey::MinQuorumBps, &DEFAULT_MIN_QUORUM_BPS);
        env.storage().instance().set(
            &StorageKey::MaxDelegationDepth,
            &DEFAULT_MAX_DELEGATION_DEPTH,
        );
        env.storage()
            .instance()
            .set(&StorageKey::ProposalCount, &0_u64);
        // Issue #622: total_supply used to be a caller-supplied argument to
        // execute_proposal, letting any caller inflate or deflate it to
        // manipulate quorum. soroban-sdk 21.x's token::Client has no
        // total_supply() query (SEP-41's TokenInterface/StellarAssetInterface
        // don't expose one), so a live on-chain read isn't available here —
        // instead this value is seeded at initialize time and can only be
        // updated afterwards via set_gov_token_total_supply, which requires
        // the same iln_contract authorization as set_min_quorum_bps /
        // set_min_proposal_balance. It is no longer settable by whoever
        // happens to call execute_proposal.
        env.storage()
            .instance()
            .set(&StorageKey::GovTokenTotalSupply, &gov_token_total_supply);

        env.events().publish(
            (Symbol::new(&env, "initialized"), admin.clone()),
            GovernanceInitialized {
                iln_contract,
                gov_token,
                admin,
            },
        );
        Ok(())
    }

/// Returns the configured minimum quorum in bps (e.g. 1000 = 10%).
///
/// Access: Anyone
pub fn get_min_quorum_bps(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::MinQuorumBps)
            .unwrap_or(DEFAULT_MIN_QUORUM_BPS)
    }

    pub fn get_max_delegation_depth(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::MaxDelegationDepth)
            .unwrap_or(DEFAULT_MAX_DELEGATION_DEPTH)
    }

    /// `set_max_delegation_depth` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `max_depth` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn set_max_delegation_depth(env: Env, max_depth: u32) -> Result<(), GovernanceError> {
        let iln_contract = Self::get_iln_contract(&env)?;
        iln_contract.require_auth();
        let old_value: u32 = Self::get_max_delegation_depth(env.clone());
        env.storage()
            .instance()
            .set(&StorageKey::MaxDelegationDepth, &max_depth);
        env.events().publish(
            (Symbol::new(&env, "max_delegation_depth_updated"),),
            (old_value, max_depth),
        );
        Ok(())
    }

/// Returns the configured governance token total supply used for quorum
///
/// Access: Anyone
pub fn get_gov_token_total_supply(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&StorageKey::GovTokenTotalSupply)
            .unwrap_or(0)
    }

/// Updates the governance token total supply used for quorum
///
/// # Arguments
/// * `env` — host environment
/// * `total_supply` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn set_gov_token_total_supply(env: Env, total_supply: i128) -> Result<(), GovernanceError> {
        let iln_contract = Self::get_iln_contract(&env)?;
        iln_contract.require_auth();

        let old_value: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::GovTokenTotalSupply)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&StorageKey::GovTokenTotalSupply, &total_supply);

        let pn = Symbol::new(&env, "gov_token_total_supply");
        env.events().publish(
            (Symbol::new(&env, "parameter_updated"), pn.clone()),
            GovernanceParameterUpdated {
                param_name: pn,
                old_value,
                new_value: total_supply,
            },
        );
        Ok(())
    }

/// Updates the minimum quorum configuration.
///
/// # Arguments
/// * `env` — host environment
/// * `min_quorum_bps` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn set_min_quorum_bps(env: Env, min_quorum_bps: u32) -> Result<(), GovernanceError> {
        if min_quorum_bps == 0 || min_quorum_bps > 10_000 {
            return Err(GovernanceError::InvalidQuorumBps);
        }

        let iln_contract = Self::get_iln_contract(&env)?;
        iln_contract.require_auth();

        let old_value: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::MinQuorumBps)
            .unwrap_or(DEFAULT_MIN_QUORUM_BPS);
        env.storage()
            .instance()
            .set(&StorageKey::MinQuorumBps, &min_quorum_bps);

        let pn = Symbol::new(&env, "min_quorum_bps");
        env.events().publish(
            (Symbol::new(&env, "parameter_updated"), pn.clone()),
            GovernanceParameterUpdated {
                param_name: pn,
                old_value: old_value as i128,
                new_value: min_quorum_bps as i128,
            },
        );
        Ok(())
    }

    // ── Issue #59 / feat/create-proposal ─────────────────────────

    /// `create_proposal` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `proposer` — see signature
/// * `action_type` — see signature
/// * `description_hash` — see signature
/// * `proposed_value` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn create_proposal(
        env: Env,
        proposer: Address,
        action_type: ProposalAction,
        description_hash: BytesN<32>,
        proposed_value: i128,
    ) -> Result<u64, GovernanceError> {
        proposer.require_auth();

        // ── Balance check ─────────────────────────────────────────
        let token_addr = Self::get_gov_token(&env)?;
        let token = TokenClient::new(&env, &token_addr);
        let proposer_balance = token.balance(&proposer);

        let min_balance: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::MinProposalBalance)
            .unwrap_or(DEFAULT_MIN_PROPOSAL_BALANCE);

        if proposer_balance < min_balance {
            return Err(GovernanceError::InsufficientProposerBalance);
        }

        // Issue #814: forfeitable anti-spam deposit, distinct from the static
        // `min_balance` holding gate above (which a wallet can satisfy once
        // and then spam many proposals). Escrowed from the proposer now,
        // refunded on Passed/Executed, forfeited on Rejected/expiry/Vetoed.
        let deposit: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::MinProposalDeposit)
            .unwrap_or(DEFAULT_PROPOSAL_DEPOSIT);
        if deposit < 0 {
            return Err(GovernanceError::InvalidProposalDeposit);
        }
        if deposit > 0 && proposer_balance < deposit {
            return Err(GovernanceError::InsufficientProposerBalance);
        }

        let count: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::ProposalCount)
            .unwrap_or(0);
        let id = count.saturating_add(1);

        let now = env.ledger().timestamp();
        let voting_end = now.saturating_add(VOTING_PERIOD_SECS);

        let proposal = GovernanceProposal {
            id,
            proposer: proposer.clone(),
            description_hash,
            action_type: action_type.clone(),
            proposed_value,
            status: ProposalStatus::Active,
            votes_for: 0,
            votes_against: 0,
            created_at: now,
            voting_end,
            eta_ledger: 0,
        };

        // Snapshot the proposer's balance at proposal creation time.
        env.storage().persistent().set(
            &StorageKey::VoteWeightSnapshot(id, proposer.clone()),
            &proposer_balance,
        );

        // Issue #805: record the creation ledger as the reference point for
        // the checkpoint-eligibility rule, and seed the proposer's balance
        // checkpoint (preserved when one already exists so an older,
        // longer-aged checkpoint keeps backing the proposer's future votes).
        let created_ledger = env.ledger().sequence();
        env.storage()
            .persistent()
            .set(&StorageKey::ProposalCreatedLedger(id), &created_ledger);
        let checkpoint_key = StorageKey::BalanceCheckpoint(proposer.clone());
        if !env.storage().persistent().has(&checkpoint_key) {
            env.storage().persistent().set(
                &checkpoint_key,
                &BalanceCheckpoint {
                    balance: proposer_balance,
                    ledger: created_ledger,
                },
            );
        }

        env.storage()
            .persistent()
            .set(&StorageKey::Proposal(id), &proposal);
        // Issue #998: bind the proposer identity immutably at creation.
        env.storage()
            .persistent()
            .set(&StorageKey::ProposalProposer(id), &proposer);
        env.storage()
            .instance()
            .set(&StorageKey::ProposalCount, &id);

        // Issue #982: pin the timelock policy in force at creation so a later
        // delay reduction cannot shorten this proposal's execution window.
        let policy = ProposalTimelockPolicy {
            created_version: Self::timelock_policy_version(&env),
            created_delay: Self::execution_delay(&env),
            created_veto_enabled: Self::veto_enabled(&env),
            queued: false,
            queued_version: 0,
            queued_ledger: 0,
            applied_delay: 0,
        };
        env.storage()
            .persistent()
            .set(&StorageKey::ProposalTimelockPolicy(id), &policy);

        // Issue #814: escrow the deposit after persisting the proposal so a
        // failed transfer rolls the whole creation back atomically.
        if deposit > 0 {
            let this = env.current_contract_address();
            token.transfer(&proposer, &this, &deposit);
            env.storage()
                .persistent()
                .set(&StorageKey::ProposalDeposit(id), &deposit);
            env.events().publish(
                (Symbol::new(&env, "proposal_deposit_escrowed"), id),
                ProposalDepositEscrowed {
                    proposal_id: id,
                    proposer: proposer.clone(),
                    amount: deposit,
                },
            );
        }

        env.events().publish(
            (Symbol::new(&env, "proposal_created"), id, proposer.clone()),
            ProposalCreated {
                proposal_id: id,
                proposer,
                action_type,
                proposed_value,
                voting_end,
            },
        );

        Ok(id)
    }

    // ── #995 / #999: lifecycle invariants ──────────────────────────

    /// Legal forward edges of the proposal lifecycle (see `ProposalStatus`).
    fn is_legal_transition(from: &ProposalStatus, to: &ProposalStatus) -> bool {
        matches!(
            (from, to),
            (ProposalStatus::Active, ProposalStatus::Passed)
                | (ProposalStatus::Active, ProposalStatus::Rejected)
                | (ProposalStatus::Active, ProposalStatus::Vetoed)
                | (ProposalStatus::Passed, ProposalStatus::Executed)
                | (ProposalStatus::Passed, ProposalStatus::Vetoed)
        )
    }

    /// The only writer of `proposal.status` after creation. Rejects any
    /// non-forward move (including same-state and out-of-terminal moves) and
    /// persists the proposal.
    fn transition_status(
        env: &Env,
        proposal: &mut GovernanceProposal,
        next: ProposalStatus,
    ) -> Result<(), GovernanceError> {
        if !Self::is_legal_transition(&proposal.status, &next) {
            return Err(GovernanceError::InvalidStateTransition);
        }
        proposal.status = next;
        env.storage()
            .persistent()
            .set(&StorageKey::Proposal(proposal.id), proposal);
        Ok(())
    }

    /// #995: execution invariant. A proposal may only be executed when it is
    /// `Passed`, its voting window has closed, and the current ledger has
    /// reached `eta_ledger`. Fails closed on every other combination.
    fn assert_executable(
        env: &Env,
        proposal: &GovernanceProposal,
    ) -> Result<(), GovernanceError> {
        if proposal.status != ProposalStatus::Passed {
            return Err(GovernanceError::InvalidStateTransition);
        }
        if env.ledger().timestamp() < proposal.voting_end {
            return Err(GovernanceError::VotingOngoing);
        }
        if env.ledger().sequence() < proposal.eta_ledger {
            return Err(GovernanceError::TimelockNotExpired);
        }
        Ok(())
    }

    // ── Issue #814: forfeitable proposal deposit ───────────────────

/// Returns the governance-configurable forfeitable deposit escrowed at
///
/// Access: Anyone
pub fn get_min_proposal_deposit(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&StorageKey::MinProposalDeposit)
            .unwrap_or(DEFAULT_PROPOSAL_DEPOSIT)
    }

/// Updates the forfeitable proposal deposit amount.
///
/// # Arguments
/// * `env` — host environment
/// * `amount` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn set_min_proposal_deposit(env: Env, amount: i128) -> Result<(), GovernanceError> {
        if amount < 0 {
            return Err(GovernanceError::InvalidProposalDeposit);
        }
        let iln_contract = Self::get_iln_contract(&env)?;
        iln_contract.require_auth();

        let old_value: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::MinProposalDeposit)
            .unwrap_or(DEFAULT_PROPOSAL_DEPOSIT);
        env.storage()
            .instance()
            .set(&StorageKey::MinProposalDeposit, &amount);

        let pn = Symbol::new(&env, "min_proposal_deposit");
        env.events().publish(
            (Symbol::new(&env, "parameter_updated"), pn.clone()),
            GovernanceParameterUpdated {
                param_name: pn,
                old_value,
                new_value: amount,
            },
        );
        Ok(())
    }

    /// Returns the configured forfeiture sink (treasury address), if any.
    /// When unset, forfeited deposits stay locked in this contract.
    pub fn get_proposal_deposit_sink(env: Env) -> Option<Address> {
        env.storage()
            .instance()
            .get(&StorageKey::ProposalDepositSink)
    }

/// Sets (or, when `sink` is `None`, clears) the forfeiture destination.
///
/// # Arguments
/// * `env` — host environment
/// * `sink` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn set_proposal_deposit_sink(
        env: Env,
        sink: Option<Address>,
    ) -> Result<(), GovernanceError> {
        let iln_contract = Self::get_iln_contract(&env)?;
        iln_contract.require_auth();
        env.storage()
            .instance()
            .set(&StorageKey::ProposalDepositSink, &sink);
        Ok(())
    }

/// Returns the escrowed (not yet settled) deposit for `proposal_id`,
///
/// Access: Anyone
pub fn get_proposal_deposit(env: Env, proposal_id: u64) -> i128 {
        env.storage()
            .persistent()
            .get(&StorageKey::ProposalDeposit(proposal_id))
            .unwrap_or(0)
    }

/// Returns `true` once a proposal's deposit has been settled (refunded
///
/// Access: Anyone
pub fn is_proposal_deposit_settled(env: Env, proposal_id: u64) -> bool {
        env.storage()
            .persistent()
            .get(&StorageKey::ProposalDepositSettled(proposal_id))
            .unwrap_or(false)
    }

    // ── Issue #805: balance checkpoints (flash-loan-resistant snapshots) ──

/// Record (or refresh) the caller's proven governance-token balance.
///
/// # Arguments
/// * `env` — host environment
/// * `voter` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn checkpoint_balance(env: Env, voter: Address) -> Result<(), GovernanceError> {
        voter.require_auth();
        // #844: fallible helper — no panic when called before `initialize()`.
        let token_addr = Self::get_gov_token(&env)?;
        let token = TokenClient::new(&env, &token_addr);
        let balance = token.balance(&voter);
        // Issue #1001: a refresh must not destroy the proof backing proposals
        // whose snapshot ledger predates it. Demote the replaced checkpoint
        // into the single prior slot (state stays bounded at two entries per
        // voter). A same-ledger refresh just overwrites the latest slot.
        let latest_key = StorageKey::BalanceCheckpoint(voter.clone());
        if let Some(old) = env
            .storage()
            .persistent()
            .get::<StorageKey, BalanceCheckpoint>(&latest_key)
        {
            if old.ledger < env.ledger().sequence() {
                env.storage()
                    .persistent()
                    .set(&StorageKey::PriorBalanceCheckpoint(voter.clone()), &old);
            }
        }
        env.storage().persistent().set(
            &latest_key,
            &BalanceCheckpoint {
                balance,
                ledger: env.ledger().sequence(),
            },
        );
        Ok(())
    }

/// Returns the voter's last recorded balance checkpoint, if any.
///
/// Access: Anyone
pub fn get_voter_checkpoint(env: Env, voter: Address) -> Option<BalanceCheckpoint> {
        env.storage()
            .persistent()
            .get(&StorageKey::BalanceCheckpoint(voter))
    }

/// Issue #1001: the checkpoint replaced by the voter's latest refresh, if any.
///
/// Access: Anyone
pub fn get_voter_prior_checkpoint(env: Env, voter: Address) -> Option<BalanceCheckpoint> {
        env.storage()
            .persistent()
            .get(&StorageKey::PriorBalanceCheckpoint(voter))
    }

/// Issue #1001: the checkpoint that would back `voter`'s vote on
/// `proposal_id` (bound to the proposal's snapshot ledger), if any.
///
/// Access: Anyone
pub fn get_eligible_checkpoint(
        env: Env,
        voter: Address,
        proposal_id: u64,
    ) -> Option<BalanceCheckpoint> {
        let snapshot: u32 = env
            .storage()
            .persistent()
            .get(&StorageKey::ProposalCreatedLedger(proposal_id))?;
        Self::eligible_checkpoint(&env, &voter, snapshot)
    }

/// Issue #998: the proposer bound to `proposal_id` at creation.
///
/// Access: Anyone
pub fn get_proposal_proposer(env: Env, proposal_id: u64) -> Option<Address> {
        env.storage()
            .persistent()
            .get(&StorageKey::ProposalProposer(proposal_id))
    }

/// Returns the ledger sequence at which `proposal_id` was created
///
/// Access: Anyone
pub fn get_proposal_created_ledger(env: Env, proposal_id: u64) -> Option<u32> {
        env.storage()
            .persistent()
            .get(&StorageKey::ProposalCreatedLedger(proposal_id))
    }

    /// Refund the escrowed deposit to the proposer. Idempotent: a second
    /// call after settlement is a no-op returning `false` (no second
    /// transfer), which is what prevents double-refunds on the
    /// `Passed -> Executed` second `execute_proposal` call.
    fn refund_proposal_deposit(
        env: &Env,
        proposal_id: u64,
        proposer: &Address,
    ) -> Result<bool, GovernanceError> {
        if env
            .storage()
            .persistent()
            .get::<StorageKey, bool>(&StorageKey::ProposalDepositSettled(proposal_id))
            .unwrap_or(false)
        {
            return Ok(false);
        }
        let amount: i128 = env
            .storage()
            .persistent()
            .get(&StorageKey::ProposalDeposit(proposal_id))
            .unwrap_or(0);
        // Mark settled before transferring so a re-entrant retry cannot
        // double-pay even if the token call traps midway (the whole frame
        // would roll back, but the flag makes the intent explicit).
        env.storage()
            .persistent()
            .set(&StorageKey::ProposalDepositSettled(proposal_id), &true);
        if amount <= 0 {
            env.storage()
                .persistent()
                .remove(&StorageKey::ProposalDeposit(proposal_id));
            return Ok(false);
        }
        env.storage()
            .persistent()
            .remove(&StorageKey::ProposalDeposit(proposal_id));
        // A non-zero deposit can only have been escrowed after `initialize`
        // stored `GovToken`, so this lookup cannot fail in practice.
        let Ok(token_addr) = Self::get_gov_token(env) else {
            return Ok(false);
        };
        let token = TokenClient::new(env, &token_addr);
        let this = env.current_contract_address();
        token.transfer(&this, proposer, &amount);
        env.events().publish(
            (Symbol::new(env, "proposal_deposit_refunded"), proposal_id),
            ProposalDepositRefunded {
                proposal_id,
                proposer: proposer.clone(),
                amount,
            },
        );
        Ok(true)
    }

    /// Forfeit the escrowed deposit to the configured sink (or lock it in
    /// this contract when no sink is set). Idempotent like the refund path.
    fn forfeit_proposal_deposit(
        env: &Env,
        proposal_id: u64,
        proposer: &Address,
    ) -> Result<bool, GovernanceError> {
        if env
            .storage()
            .persistent()
            .get::<StorageKey, bool>(&StorageKey::ProposalDepositSettled(proposal_id))
            .unwrap_or(false)
        {
            return Ok(false);
        }
        let amount: i128 = env
            .storage()
            .persistent()
            .get(&StorageKey::ProposalDeposit(proposal_id))
            .unwrap_or(0);
        env.storage()
            .persistent()
            .set(&StorageKey::ProposalDepositSettled(proposal_id), &true);
        if amount <= 0 {
            env.storage()
                .persistent()
                .remove(&StorageKey::ProposalDeposit(proposal_id));
            return Ok(false);
        }
        env.storage()
            .persistent()
            .remove(&StorageKey::ProposalDeposit(proposal_id));
        let sink: Option<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::ProposalDepositSink);
        if let Some(dest) = sink.clone() {
            let Ok(token_addr) = Self::get_gov_token(env) else {
                return Ok(false);
            };
            let token = TokenClient::new(env, &token_addr);
            let this = env.current_contract_address();
            token.transfer(&this, &dest, &amount);
        }
        env.events().publish(
            (Symbol::new(env, "proposal_deposit_forfeited"), proposal_id),
            ProposalDepositForfeited {
                proposal_id,
                proposer: proposer.clone(),
                amount,
                sink,
            },
        );
        Ok(true)
    }

    // ── Issue #530: quadratic voting toggle ───────────────────────

/// Returns whether quadratic voting (`sqrt(balance + delegated)` weight)
///
/// Access: Anyone
pub fn is_quadratic_voting_enabled(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&StorageKey::QuadraticVotingEnabled)
            .unwrap_or(false)
    }

/// Enables or disables quadratic voting.
///
/// # Arguments
/// * `env` — host environment
/// * `enabled` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn set_quadratic_voting_enabled(env: Env, enabled: bool) -> Result<(), GovernanceError> {
        let iln_contract = Self::get_iln_contract(&env)?;
        iln_contract.require_auth();

        let old_value: bool = env
            .storage()
            .instance()
            .get(&StorageKey::QuadraticVotingEnabled)
            .unwrap_or(false);
        env.storage()
            .instance()
            .set(&StorageKey::QuadraticVotingEnabled, &enabled);

        let pn = Symbol::new(&env, "quadratic_voting_enabled");
        env.events().publish(
            (Symbol::new(&env, "parameter_updated"), pn.clone()),
            GovernanceParameterUpdated {
                param_name: pn,
                old_value: old_value as i128,
                new_value: enabled as i128,
            },
        );
        Ok(())
    }

/// Returns the actual weight applied to `voter`'s vote on `proposal_id`,
///
/// Access: Anyone
pub fn get_applied_vote_weight(env: Env, proposal_id: u64, voter: Address) -> Option<i128> {
        // Issue #1099: prefer the fast temporary receipt, but fall back to the
        // durable mirror so an archived temporary entry does not erase the
        // applied weight.
        env.storage()
            .temporary()
            .get(&StorageKey::AppliedVoteWeight(proposal_id, voter.clone()))
            .or_else(|| {
                env.storage()
                    .persistent()
                    .get(&StorageKey::VoteReceipt(proposal_id, voter))
            })
    }

    /// Integer square root (floor) via binary search. `n` is assumed `>= 0`
    /// (token balances and delegated weight tallies are non-negative).
    fn isqrt(n: i128) -> i128 {
        if n <= 1 {
            return n.max(0);
        }
        let mut lo: i128 = 0;
        let mut hi: i128 = n;
        while lo < hi {
            let mid = lo.saturating_add(hi.saturating_sub(lo).saturating_add(1).saturating_div(2));
            match mid.checked_mul(mid) {
                Some(sq) if sq <= n => lo = mid,
                _ => hi = mid.saturating_sub(1),
            }
        }
        lo
    }

    /// Returns the configured minimum proposer balance.
    pub fn get_min_proposal_balance(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&StorageKey::MinProposalBalance)
            .unwrap_or(DEFAULT_MIN_PROPOSAL_BALANCE)
    }

/// Updates the minimum proposer balance.
///
/// # Arguments
/// * `env` — host environment
/// * `min_balance` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn set_min_proposal_balance(env: Env, min_balance: i128) -> Result<(), GovernanceError> {
        // Issue #1204: a zero/negative threshold lets any account (including
        // one holding nothing) create proposals, defeating the holding gate.
        if min_balance <= 0 {
            return Err(GovernanceError::InvalidMinProposalBalance);
        }
        let iln_contract = Self::get_iln_contract(&env)?;
        iln_contract.require_auth();

        let old_value: i128 = env
            .storage()
            .instance()
            .get(&StorageKey::MinProposalBalance)
            .unwrap_or(DEFAULT_MIN_PROPOSAL_BALANCE);
        env.storage()
            .instance()
            .set(&StorageKey::MinProposalBalance, &min_balance);

        let pn = Symbol::new(&env, "min_proposal_balance");
        env.events().publish(
            (Symbol::new(&env, "parameter_updated"), pn.clone()),
            GovernanceParameterUpdated {
                param_name: pn,
                old_value,
                new_value: min_balance,
            },
        );
        Ok(())
    }

    // ── Issue #64: delegate_votes ─────────────────────────────────

/// Delegate the caller's voting weight to `delegate`.
///
/// # Arguments
/// * `env` — host environment
/// * `delegator` — see signature
/// * `delegate` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn delegate_votes(
        env: Env,
        delegator: Address,
        delegate: Address,
    ) -> Result<(), GovernanceError> {
        delegator.require_auth();

        if delegator == delegate {
            return Err(GovernanceError::CannotDelegateToSelf);
        }

        // Issue #805: gate the contributed weight the same way `cast_vote`
        // gates first votes — otherwise a flash-funded address could
        // permanently inflate a terminal's `DelegatedToMe` tally and the
        // terminal's later vote. The current ledger is the reference point:
        // only balances checkpointed at least `MIN_VOTE_HOLD_LEDGERS` ago
        // count (capped at the live balance via `min`).
        let now_ledger = env.ledger().sequence();
        let live_balance = Self::get_own_balance_for_delegation(&env, &delegator)?;
        let proven_balance = Self::proven_own_balance(&env, &delegator, live_balance, now_ledger)?;

        // ── Cycle detection ───────────────────────────────────────
        // Walk the forward chain from `delegate`. If we reach `delegator`,
        // the new edge would close a cycle. Bounded by `max_depth` so a
        // pre-existing over-deep/cyclic graph cannot spin forever.
        let max_depth = Self::get_max_delegation_depth(env.clone());
        let mut cursor: Option<Address> = Self::get_delegate_raw(&env, &delegate);
        let mut hops = 0u32;
        while let Some(next) = cursor.clone() {
            if next == delegator {
                return Err(GovernanceError::DelegationCyclePrevented);
            }
            hops += 1;
            if hops > max_depth {
                return Err(GovernanceError::MaxDelegationDepthExceeded);
            }
            cursor = Self::get_delegate_raw(&env, &next);
        }

        // ── Issue #1098: exact DEL2 depth check ───────────────────
        // The resulting chain from `delegator` is `1 + forward_depth(delegate)`,
        // and every predecessor of `delegator` inherits the same extension, so
        // the longest chain that will exist after the write is
        // `longest_inbound_depth(delegator) + 1 + forward_depth(delegate)`.
        // Validation happens before any mutation so a rejected call leaves no
        // partial state behind.
        let downstream = Self::forward_delegation_depth(&env, &delegate);
        let upstream = Self::longest_inbound_depth(&env, &delegator);
        if upstream
            .saturating_add(1)
            .saturating_add(downstream)
            > max_depth
        {
            return Err(GovernanceError::MaxDelegationDepthExceeded);
        }

        // ── Find the terminal node for `delegate` ─────────────────
        let terminal = Self::resolve_terminal(&env, &delegate);

        // ── Remove weight from old terminal if re-delegating ──────
        if let Some(old_delegate) = Self::get_delegate_raw(&env, &delegator) {
            let old_terminal = Self::resolve_terminal(&env, &old_delegate);
            Self::adjust_delegated_to_me(&env, &old_terminal, -proven_balance);
            // Issue #1098: keep the reverse adjacency in sync.
            Self::remove_delegator(&env, &old_delegate, &delegator);
        }

        // ── Store forward pointer ─────────────────────────────────
        env.storage()
            .persistent()
            .set(&StorageKey::Delegation(delegator.clone()), &delegate);
        // Issue #1098: record the reverse edge so later depth checks can see
        // how deep this delegator sits inside an inbound chain.
        Self::add_delegator(&env, &delegate, &delegator);

        // ── Add weight to new terminal ────────────────────────────
        Self::adjust_delegated_to_me(&env, &terminal, proven_balance);

        env.events().publish(
            (
                Symbol::new(&env, "votes_delegated"),
                delegator.clone(),
                delegate.clone(),
            ),
            VotesDelegated {
                delegator,
                delegate,
            },
        );

        Ok(())
    }

    // ── Issue #64: undelegate_votes ───────────────────────────────

/// Remove the caller's delegation.
///
/// # Arguments
/// * `env` — host environment
/// * `delegator` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn undelegate_votes(env: Env, delegator: Address) -> Result<(), GovernanceError> {
        delegator.require_auth();

        if let Some(old_delegate) = Self::get_delegate_raw(&env, &delegator) {
            let old_terminal = Self::resolve_terminal(&env, &old_delegate);
            let delegator_balance = Self::get_own_balance_for_delegation(&env, &delegator)?;
            Self::adjust_delegated_to_me(&env, &old_terminal, -delegator_balance);

            // Issue #1098: drop the reverse adjacency edge too.
            Self::remove_delegator(&env, &old_delegate, &delegator);

            env.storage()
                .persistent()
                .remove(&StorageKey::Delegation(delegator.clone()));
        }

        env.events().publish(
            (Symbol::new(&env, "votes_undelegated"), delegator.clone()),
            VotesUndelegated { delegator },
        );

        Ok(())
    }

    // ── Issue #64: get_delegate ───────────────────────────────────

/// Return the direct delegate for `addr`, if any.
///
/// Access: Anyone
pub fn get_delegate(env: Env, addr: Address) -> Option<Address> {
        Self::get_delegate_raw(&env, &addr)
    }

    // ── cast_vote ─────────────────────────────────────────────────

/// Cast a vote on an active proposal.
///
/// # Arguments
/// * `env` — host environment
/// * `voter` — see signature
/// * `proposal_id` — see signature
/// * `support` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn cast_vote(
        env: Env,
        voter: Address,
        proposal_id: u64,
        support: bool,
    ) -> Result<(), GovernanceError> {
        voter.require_auth();

        let mut proposal: GovernanceProposal = Self::load_proposal(&env, proposal_id)?;

        let now = env.ledger().timestamp();
        if now >= proposal.voting_end {
            return Err(GovernanceError::VotingEnded);
        }
        if proposal.status != ProposalStatus::Active {
            return Err(GovernanceError::ProposalNotActive);
        }

        let voted_key = StorageKey::HasVoted(proposal_id, voter.clone());
        // Issue #1099: the temporary receipt may have been archived by the
        // host; consult the durable mirror too so an archived receipt cannot
        // be used to vote twice. Fail-closed: presence in either store blocks.
        if env.storage().temporary().has(&voted_key)
            || env
                .storage()
                .persistent()
                .has(&StorageKey::VoteReceipt(proposal_id, voter.clone()))
        {
            return Err(GovernanceError::AlreadyVoted);
        }

        let token_addr = Self::get_gov_token(&env)?;
        let token = TokenClient::new(&env, &token_addr);

        // Own snapshotted (or checkpoint-proven) balance.
        //
        // Issue #805: the old code snapshotted `token.balance(&voter)` here,
        // so a flash-borrow + first-vote + repay inside one transaction
        // permanently locked in the inflated amount. Now the first vote
        // requires an aged pre-proposal checkpoint and carries
        // `min(checkpoint, current)` — a same-transaction loan satisfies
        // neither. The proposer's creation-time snapshot (set in
        // `create_proposal`, where real funds must clear the balance gate
        // and escrow) is still honoured as-is.
        let snapshot_key = StorageKey::VoteWeightSnapshot(proposal_id, voter.clone());
        let own_balance: i128 = match env.storage().persistent().get(&snapshot_key) {
            Some(w) => w,
            None => {
                let current = token.balance(&voter);
                // Issue #1001: the checkpoint is bound to the proposal's
                // snapshot ledger. A proposal with no recorded snapshot
                // ledger fails closed instead of silently using "now".
                let created_ledger: u32 = env
                    .storage()
                    .persistent()
                    .get(&StorageKey::ProposalCreatedLedger(proposal_id))
                    .ok_or(GovernanceError::SnapshotLedgerMissing)?;
                let proven = Self::proven_own_balance(&env, &voter, current, created_ledger)?;
                env.storage().persistent().set(&snapshot_key, &proven);
                proven
            }
        };

        // Issue #64: add delegated weight.
        let delegated: i128 = env
            .storage()
            .persistent()
            .get(&StorageKey::DelegatedToMe(voter.clone()))
            .unwrap_or(0_i128);

        let raw_weight = own_balance.saturating_add(delegated);

        // Issue #530: quadratic voting reduces whale influence by weighting
        // votes by sqrt(balance + delegated) instead of the raw balance.
        // Off by default so proposals created before this feature shipped
        // keep their original linear semantics.
        let weight = if Self::is_quadratic_voting_enabled(env.clone()) {
            Self::isqrt(raw_weight)
        } else {
            raw_weight
        };

        if weight == 0 {
            return Err(GovernanceError::NoVotingPower);
        }

        if support {
            proposal.votes_for = proposal.votes_for.saturating_add(weight);
        } else {
            proposal.votes_against = proposal.votes_against.saturating_add(weight);
        }

        env.storage().temporary().set(&voted_key, &true);
        env.storage().temporary().extend_ttl(
            &voted_key,
            VOTE_RECEIPT_TTL_THRESHOLD_LEDGERS,
            VOTE_RECEIPT_TTL_LEDGERS,
        );

        // Issue #530: record the actual weight applied (vote receipt).
        let applied_weight_key = StorageKey::AppliedVoteWeight(proposal_id, voter.clone());
        env.storage().temporary().set(&applied_weight_key, &weight);
        env.storage().temporary().extend_ttl(
            &applied_weight_key,
            VOTE_RECEIPT_TTL_THRESHOLD_LEDGERS,
            VOTE_RECEIPT_TTL_LEDGERS,
        );

        // Issue #1099: durable mirror of the receipt. Temporary storage can be
        // archived, which would clear the "already voted" guard above; this
        // persistent record is the fail-closed source of truth.
        let receipt_key = StorageKey::VoteReceipt(proposal_id, voter.clone());
        env.storage().persistent().set(&receipt_key, &weight);
        env.storage().persistent().extend_ttl(
            &receipt_key,
            VOTE_RECEIPT_TTL_THRESHOLD_LEDGERS,
            VOTE_RECEIPT_TTL_LEDGERS,
        );

        env.storage()
            .persistent()
            .set(&StorageKey::Proposal(proposal_id), &proposal);

        env.events().publish(
            (Symbol::new(&env, "vote_cast"), proposal_id, voter.clone()),
            VoteCast {
                proposal_id,
                voter,
                support,
                weight,
            },
        );

        Ok(())
    }

    // ── Issue #62: set_execution_delay / get_execution_delay ──

    /// `set_execution_delay` contract entry point.
///
/// # Arguments
/// * `env` — host environment
/// * `admin` — see signature
/// * `delay` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn set_execution_delay(
        env: Env,
        admin: Address,
        delay: u32,
    ) -> Result<(), GovernanceError> {
        admin.require_auth();

        // Issue #981: fail closed before `initialize` instead of letting the
        // first caller claim the admin slot.
        let stored_admin: Address = env
            .storage()
            .instance()
            .get(&StorageKey::Admin)
            .ok_or(GovernanceError::NotInitialized)?;
        if admin != stored_admin {
            return Err(GovernanceError::Unauthorized);
        }

        // Issue #995: bound the delay so a mis-set value cannot deadlock governance.
        if delay > MAX_EXECUTION_DELAY_LEDGERS {
            return Err(GovernanceError::InvalidExecutionDelay);
        }

        // Issue #981: with the veto gone the delay is the only brake, so it
        // may never be lowered below the active-timelock floor again.
        if !Self::veto_enabled(&env) && delay < MIN_ACTIVE_TIMELOCK_LEDGERS {
            return Err(GovernanceError::TimelockNotActive);
        }

        let old_value: u32 = Self::execution_delay(&env);

        // Issue #983: Prevent delay reduction from bypassing scheduled proposals.
        // If the new delay is smaller than the old delay, verify that there are no
        // pending scheduled proposals whose timelock eta has not elapsed yet.
        if delay < old_value {
            let max_scheduled: u32 = env
                .storage()
                .instance()
                .get(&StorageKey::MaxScheduledEta)
                .unwrap_or(0_u32);
            if env.ledger().sequence() < max_scheduled {
                return Err(GovernanceError::DelayReductionBypassesScheduled);
            }
        }

        env.storage()
            .instance()
            .set(&StorageKey::ExecutionDelay, &delay);
        if delay != old_value {
            Self::bump_timelock_policy_version(&env);
        }

        let pn = Symbol::new(&env, "execution_delay");
        env.events().publish(
            (Symbol::new(&env, "parameter_updated"), pn.clone()),
            GovernanceParameterUpdated {
                param_name: pn,
                old_value: old_value as i128,
                new_value: delay as i128,
            },
        );
        Ok(())
    }

    /// `get_execution_delay` contract entry point.
    ///
    /// Access: Anyone
    pub fn get_execution_delay(env: Env) -> u32 {
        Self::execution_delay(&env)
    }

    /// Issue #982: current timelock policy version (`0` on a contract
    /// upgraded from a build that predates policy versioning and has not
    /// changed its policy since).
    pub fn get_timelock_policy_version(env: Env) -> u32 {
        Self::timelock_policy_version(&env)
    }

    /// Issue #982: the timelock policy snapshot persisted for `proposal_id`.
    /// `None` for proposals created by a pre-#982 build and not yet queued.
    pub fn get_proposal_timelock_policy(env: Env, proposal_id: u64) -> Option<ProposalTimelockPolicy> {
        env.storage()
            .persistent()
            .get(&StorageKey::ProposalTimelockPolicy(proposal_id))
    }

    /// Issue #984: Emergency pause for governance proposal execution.
    /// Callable by the stored admin. Pausing only blocks `execute_proposal`;
    /// it cannot shorten or skip a timelock.
    pub fn pause(env: Env, admin: Address) -> Result<(), GovernanceError> {
        Self::require_stored_admin(&env, &admin)?;
        env.storage().instance().set(&StorageKey::Paused, &true);
        env.events().publish(
            (Symbol::new(&env, "governance_paused"), admin.clone()),
            GovernancePaused { admin },
        );
        Ok(())
    }

    /// Issue #984: Unpause governance execution. Callable by the stored admin.
    pub fn unpause(env: Env, admin: Address) -> Result<(), GovernanceError> {
        Self::require_stored_admin(&env, &admin)?;
        env.storage().instance().set(&StorageKey::Paused, &false);
        env.events().publish(
            (Symbol::new(&env, "governance_unpaused"), admin.clone()),
            GovernanceUnpaused { admin },
        );
        Ok(())
    }

    /// Issue #984: Returns whether governance execution is currently paused.
    pub fn is_paused(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&StorageKey::Paused)
            .unwrap_or(false)
    }

    /// Issue #983: Returns the maximum scheduled eta_ledger across proposals.
    pub fn get_max_scheduled_eta(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::MaxScheduledEta)
            .unwrap_or(0_u32)
    }

    /// Issue #986: Returns whether a proposal has been executed (replay protection check).
    pub fn is_proposal_executed(env: Env, proposal_id: u64) -> bool {
        env.storage()
            .persistent()
            .get(&StorageKey::ProposalExecutedRecord(proposal_id))
            .unwrap_or(false)
    }

    /// Issue #986: Returns the global execution nonce.
    pub fn get_execution_nonce(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&StorageKey::ExecutionNonce)
            .unwrap_or(0_u64)
    }

    fn require_stored_admin(env: &Env, admin: &Address) -> Result<(), GovernanceError> {
        admin.require_auth();
        let stored_admin: Address = env
            .storage()
            .instance()
            .get(&StorageKey::Admin)
            .ok_or(GovernanceError::NotInitialized)?;
        if *admin != stored_admin {
            return Err(GovernanceError::Unauthorized);
        }
        Ok(())
    }

    /// Issue #993: combined read of the timelock and veto controls.
    pub fn get_timelock_status(env: Env) -> TimelockStatus {
        TimelockStatus {
            execution_delay: Self::get_execution_delay(env.clone()),
            veto_enabled: Self::is_veto_power_enabled(env.clone()),
            veto_signer_count: Self::get_veto_signers(env.clone()).len(),
            veto_threshold: Self::get_veto_threshold(env),
        }
    }

    /// Issue #993: earliest ledger at which `proposal_id` may execute.
    /// `0` until the proposal has passed (the ETA is only stamped on the
    /// Active -> Passed transition).
    pub fn get_proposal_eta(env: Env, proposal_id: u64) -> Result<u32, GovernanceError> {
        Ok(Self::get_proposal(env, proposal_id)?.eta_ledger)
    }

    // ── execute_proposal ─────────────────────────────────────────

    pub fn execute_proposal(env: Env, proposal_id: u64) -> Result<(), GovernanceError> {
        // Issue #984: Emergency pause semantics — cannot execute while paused.
        if Self::is_paused(env.clone()) {
            return Err(GovernanceError::ContractPaused);
        }

        let mut proposal: GovernanceProposal = Self::load_proposal(&env, proposal_id)?;

        // #1000: a vetoed (cancelled) proposal is dead regardless of timing.
        if proposal.status == ProposalStatus::Vetoed {
            return Err(GovernanceError::ProposalCancelled);
        }

        if proposal.status == ProposalStatus::Executed {
            return Err(GovernanceError::ProposalAlreadyExecuted);
        }

        let now = env.ledger().timestamp();
        if now < proposal.voting_end {
            return Err(GovernanceError::VotingOngoing);
        }

        if proposal.status == ProposalStatus::Active {
            // #1004: validate vote-weight accounting before using the tallies.
            if proposal.votes_for < 0 || proposal.votes_against < 0 {
                return Err(GovernanceError::InvalidVoteAccounting);
            }
            let total_votes = proposal
                .votes_for
                .checked_add(proposal.votes_against)
                .ok_or(GovernanceError::InvalidVoteAccounting)?;
            let min_quorum_bps: u32 = env
                .storage()
                .instance()
                .get(&StorageKey::MinQuorumBps)
                .ok_or(GovernanceError::QuorumDataMissing)?;

            // Issue #622: total_supply used to be a caller-supplied argument,
            // letting a caller inflate it (lowering the effective quorum) or
            // deflate it (blocking quorum entirely). Read the contract-stored
            // value instead (seeded at initialize, only updatable via the
            // ILN-contract-gated set_gov_token_total_supply) — it can no
            // longer be chosen by whoever happens to call execute_proposal.
            //
            // #1003: a missing or non-positive supply used to yield
            // `quorum = 0`, so any proposal with one vote passed. Fail closed.
            let total_supply: i128 = env
                .storage()
                .instance()
                .get(&StorageKey::GovTokenTotalSupply)
                .unwrap_or(0);
            if total_supply <= 0 || min_quorum_bps == 0 || min_quorum_bps > 10_000 {
                return Err(GovernanceError::QuorumDataMissing);
            }
            let quorum = total_supply.saturating_mul(min_quorum_bps as i128) / 10_000_i128;

            // Issue #1007: Soroban discards the storage writes and events of a
            // call that returns `Err`, so a rejection must be committed by a
            // call that returns `Ok`. `reject_proposal` persists `Rejected`,
            // forfeits the deposit (#814) and emits `proposal_rejected`.
            // `QuorumNotReached` / `ProposalRejected` are retained for ABI
            // stability only.
            if total_votes < quorum {
                Self::reject_proposal(
                    &env,
                    &mut proposal,
                    RejectionReason::QuorumNotReached,
                    quorum,
                )?;
                return Ok(());
            }

            if proposal.votes_for <= proposal.votes_against {
                Self::reject_proposal(
                    &env,
                    &mut proposal,
                    RejectionReason::MajorityAgainst,
                    quorum,
                )?;
                return Ok(());
            }

            // Issue #982: apply the stricter of the creation-time and the
            // current delay, and record the policy version queued under.
            // Proposals created before #982 have no snapshot and are queued
            // under the current policy (the pre-#982 behavior).
            // (The status itself is only written by `transition_status`
            // below; pre-setting it here would make that call reject the
            // Passed -> Passed edge.)
            let current_delay = Self::effective_execution_delay(&env);
            let current_ledger = env.ledger().sequence();
            let existing_policy: Option<ProposalTimelockPolicy> = env
                .storage()
                .persistent()
                .get(&StorageKey::ProposalTimelockPolicy(proposal_id));
            let (created_version, created_delay, created_veto_enabled) = match &existing_policy {
                Some(p) => (p.created_version, p.created_delay, p.created_veto_enabled),
                None => (
                    Self::timelock_policy_version(&env),
                    current_delay,
                    Self::veto_enabled(&env),
                ),
            };
            let applied_delay = created_delay.max(current_delay);
            // #995: never saturate — a clamped eta would silently shorten the
            // timelock. Overflow aborts the Passed transition instead.
            let calculated_eta = current_ledger
                .checked_add(applied_delay)
                .ok_or(GovernanceError::InvalidTimelock)?;
            env.storage().persistent().set(
                &StorageKey::ProposalTimelockPolicy(proposal_id),
                &ProposalTimelockPolicy {
                    created_version,
                    created_delay,
                    created_veto_enabled,
                    queued: true,
                    queued_version: Self::timelock_policy_version(&env),
                    queued_ledger: current_ledger,
                    applied_delay,
                },
            );
            // Issue #983: track the furthest scheduled eta so a later delay
            // reduction cannot let anything overtake an already-scheduled proposal.
            let max_scheduled: u32 = env
                .storage()
                .instance()
                .get(&StorageKey::MaxScheduledEta)
                .unwrap_or(0_u32);
            if calculated_eta > max_scheduled {
                env.storage()
                    .instance()
                    .set(&StorageKey::MaxScheduledEta, &calculated_eta);
            }
            proposal.eta_ledger = calculated_eta;
            Self::transition_status(&env, &mut proposal, ProposalStatus::Passed)?;
            // Issue #814: passed — refund the deposit (idempotent, so the
            // later Passed -> Executed call does not double-pay).
            Self::refund_proposal_deposit(&env, proposal_id, &proposal.proposer)?;
            return Ok(());
        }

        if proposal.status == ProposalStatus::Passed {
            let current_ledger = env.ledger().sequence();
            if current_ledger < Self::effective_eta_ledger(&env, proposal_id, &proposal) {
                return Err(GovernanceError::TimelockNotExpired);
            }

            let iln_contract = Self::get_iln_contract(&env)?;

            // Issue #531: capture the outcome of the cross-contract call instead
            // of firing-and-forgetting it. A failed call (callee panics / returns
            // an error) must NOT mark the proposal `Executed` — it stays `Passed`
            // so a subsequent `execute_proposal` call can retry it.
            let succeeded = match proposal.action_type.clone() {
                ProposalAction::UpdateFeeRate(rate) => {
                    let args: Vec<soroban_sdk::Val> = vec![&env, rate.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "update_fee_rate", args)
                }
                ProposalAction::AddToken(token, decimals) => {
                    let args: Vec<soroban_sdk::Val> =
                        vec![&env, token.into_val(&env), decimals.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "add_token", args)
                }
                ProposalAction::RemoveToken(token) => {
                    let args: Vec<soroban_sdk::Val> = vec![&env, token.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "remove_token", args)
                }
                ProposalAction::UpdateMaxDiscountRate(rate) => {
                    let args: Vec<soroban_sdk::Val> = vec![&env, rate.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "update_max_discount", args)
                }
                ProposalAction::UpdateDecayParams(rate_bps, period_ledgers) => {
                    let args: Vec<soroban_sdk::Val> =
                        vec![&env, rate_bps.into_val(&env), period_ledgers.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "update_decay_params", args)
                }
                ProposalAction::UpdateDistributionRewardParams(
                    half_token,
                    hundred_usdc_stroops,
                    lp_multiplier,
                ) => {
                    let dist_contract = Self::get_distribution_contract(&env)?;
                    let args: Vec<soroban_sdk::Val> = vec![
                        &env,
                        half_token.into_val(&env),
                        hundred_usdc_stroops.into_val(&env),
                        lp_multiplier.into_val(&env),
                    ];
                    Self::invoke_and_check(&env, &dist_contract, "update_reward_params", args)
                }
                ProposalAction::UpdateFeeTiers(tiers) => {
                    let args: Vec<soroban_sdk::Val> = vec![&env, tiers.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "update_fee_tiers", args)
                }
                ProposalAction::Upgrade(new_wasm_hash) => {
                    let args: Vec<soroban_sdk::Val> = vec![&env, new_wasm_hash.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "upgrade", args)
                }
                ProposalAction::UpdateLpRewardRate(rate) => {
                    let dist_contract = Self::get_distribution_contract(&env)?;
                    let args: Vec<soroban_sdk::Val> = vec![&env, rate.into_val(&env)];
                    Self::invoke_and_check(&env, &dist_contract, "set_lp_reward_rate", args)
                }
                ProposalAction::UpdateFreelancerRewardRate(rate) => {
                    let dist_contract = Self::get_distribution_contract(&env)?;
                    let args: Vec<soroban_sdk::Val> = vec![&env, rate.into_val(&env)];
                    Self::invoke_and_check(&env, &dist_contract, "set_freelancer_reward_rate", args)
                }
                ProposalAction::UpdatePayerRewardRate(rate) => {
                    let dist_contract = Self::get_distribution_contract(&env)?;
                    let args: Vec<soroban_sdk::Val> = vec![&env, rate.into_val(&env)];
                    Self::invoke_and_check(&env, &dist_contract, "set_payer_reward_rate", args)
                }
                ProposalAction::UpdateInsuranceCoverageCap(cap) => {
                    let insurance_contract = Self::get_iln_contract(&env)?;
                    let args: Vec<soroban_sdk::Val> = vec![&env, cap.into_val(&env)];
                    Self::invoke_and_check(
                        &env,
                        &insurance_contract,
                        "set_coverage_via_governance",
                        args,
                    )
                }
                ProposalAction::UpdateInsurancePremiumRate(rate) => {
                    let insurance_contract = Self::get_iln_contract(&env)?;
                    let args: Vec<soroban_sdk::Val> = vec![&env, rate.into_val(&env)];
                    Self::invoke_and_check(
                        &env,
                        &insurance_contract,
                        "set_premium_rate_via_governance",
                        args,
                    )
                }
                ProposalAction::UpdateReputationBonusParams(
                    high_rep_threshold,
                    bonus_bps,
                    min_discount_rate_bps,
                ) => {
                    let rep_contract = Self::get_reputation_bonus_contract(&env)?;
                    // update_config's `caller` param is checked against the
                    // reputation_bonus contract's stored admin — that admin
                    // must be set to this governance contract's own address
                    // at deployment time for this call to authorize.
                    let args: Vec<soroban_sdk::Val> = vec![
                        &env,
                        env.current_contract_address().into_val(&env),
                        high_rep_threshold.into_val(&env),
                        bonus_bps.into_val(&env),
                        min_discount_rate_bps.into_val(&env),
                    ];
                    Self::invoke_and_check(&env, &rep_contract, "update_config", args)
                }
                ProposalAction::RegisterOracle(feed_type, oracle) => {
                    let args: Vec<soroban_sdk::Val> =
                        vec![&env, feed_type.into_val(&env), oracle.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "register_oracle", args)
                }
                ProposalAction::RemoveOracle(feed_type) => {
                    let args: Vec<soroban_sdk::Val> = vec![&env, feed_type.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "remove_oracle", args)
                }
                ProposalAction::RegisterTokenOracle(feed_type, token, oracle) => {
                    let args: Vec<soroban_sdk::Val> = vec![
                        &env,
                        feed_type.into_val(&env),
                        token.into_val(&env),
                        oracle.into_val(&env),
                    ];
                    Self::invoke_and_check(&env, &iln_contract, "register_token_oracle", args)
                }
                ProposalAction::UpdateMaxInvoiceAmount(cap) => {
                    let args: Vec<soroban_sdk::Val> = vec![&env, cap.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "set_max_invoice_amount", args)
                }
                ProposalAction::UpdateTokenVolumeCap(token, cap) => {
                    let args: Vec<soroban_sdk::Val> =
                        vec![&env, token.into_val(&env), cap.into_val(&env)];
                    Self::invoke_and_check(&env, &iln_contract, "set_token_volume_cap", args)
                }
            };

            if !succeeded {
                env.events().publish(
                    (Symbol::new(&env, "proposal_execution_failed"), proposal_id),
                    ProposalExecutionFailed {
                        proposal_id,
                        action_type: proposal.action_type,
                    },
                );
                // Proposal storage is untouched here — it remains `Passed` with
                // its original `eta_ledger`, so calling `execute_proposal` again
                // retries the same cross-contract call (Issue #531 retry mechanism).
                //
                // Issue #1007: return `Ok` so the event above is committed.
                // Returning `Err(ExecutionFailed)` would roll the event back
                // and leave the rejected execution invisible on-chain.
                return Ok(());
            }

            Self::transition_status(&env, &mut proposal, ProposalStatus::Executed)?;

            // Issue #986: Permanent replay protection record and monotonic execution nonce.
            env.storage()
                .persistent()
                .set(&StorageKey::ProposalExecutedRecord(proposal_id), &true);

            let nonce: u64 = env
                .storage()
                .instance()
                .get(&StorageKey::ExecutionNonce)
                .unwrap_or(0_u64);
            let next_nonce = nonce.saturating_add(1);
            env.storage()
                .instance()
                .set(&StorageKey::ExecutionNonce, &next_nonce);

            // Issue #814: executed — ensure refund (no-op if already
            // refunded at Passed time; covers zero-deposit proposals).
            Self::refund_proposal_deposit(&env, proposal_id, &proposal.proposer)?;

            // Issue #980: emit auditable timelock execution event.
            env.events().publish(
                (Symbol::new(&env, "timelock_executed"), proposal_id),
                TimelockExecuted {
                    proposal_id,
                    eta_ledger: proposal.eta_ledger,
                    execution_ledger: current_ledger,
                },
            );

            env.events().publish(
                (Symbol::new(&env, "proposal_executed"), proposal_id),
                ProposalExecuted {
                    proposal_id,
                    action_type: proposal.action_type,
                    proposed_value: proposal.proposed_value,
                    votes_for: proposal.votes_for,
                    votes_against: proposal.votes_against,
                },
            );

            return Ok(());
        }

        // #1000: distinguish cancelled (vetoed) from other terminal states.
        if proposal.status == ProposalStatus::Vetoed {
            return Err(GovernanceError::ProposalCancelled);
        }
        Err(GovernanceError::AlreadyResolved)
    }

    // ── Issue #642: configure_veto_multisig ───────────────────────

/// Configure (or reconfigure) the veto multisig signer set and the
///
/// # Arguments
/// * `env` — host environment
/// * `signers` — see signature
/// * `threshold` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn configure_veto_multisig(
        env: Env,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), GovernanceError> {
        if signers.is_empty() || threshold == 0 || threshold > signers.len() {
            return Err(GovernanceError::InvalidVetoMultisigConfig);
        }
        for i in 0..signers.len() {
            for j in (i + 1)..signers.len() {
                if signers.get(i).unwrap() == signers.get(j).unwrap() {
                    return Err(GovernanceError::InvalidVetoMultisigConfig);
                }
            }
        }

        if env.storage().instance().has(&StorageKey::VetoSigners) {
            let iln_contract = Self::get_iln_contract(&env)?;
            iln_contract.require_auth();
        } else {
            let admin: Address = env
                .storage()
                .instance()
                .get(&StorageKey::Admin)
                .ok_or(GovernanceError::NotInitialized)?;
            admin.require_auth();
        }

        env.storage()
            .instance()
            .set(&StorageKey::VetoSigners, &signers);
        env.storage()
            .instance()
            .set(&StorageKey::VetoThreshold, &threshold);

        env.events().publish(
            (Symbol::new(&env, "veto_multisig_configured"),),
            VetoMultisigConfigured { signers, threshold },
        );

        Ok(())
    }

/// Returns the configured veto multisig signer set (empty if unconfigured).
///
/// Access: Anyone
pub fn get_veto_signers(env: Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&StorageKey::VetoSigners)
            .unwrap_or(Vec::new(&env))
    }

/// Returns the configured veto multisig approval threshold (0 if unconfigured).
///
/// Access: Anyone
pub fn get_veto_threshold(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::VetoThreshold)
            .unwrap_or(0)
    }

/// Returns the veto signers who have already approved vetoing
///
/// Access: Anyone
pub fn get_veto_approvals(env: Env, proposal_id: u64) -> Vec<Address> {
        // Issue #1099: derive from the durable per-signer flags so an archived
        // temporary approval list does not read as "no approvals".
        Self::veto_approvals_from_persistent(&env, proposal_id)
    }

    /// Issue #1099: rebuild the veto approval list from the persistent
    /// per-signer receipts (ordered by the configured signer set).
    fn veto_approvals_from_persistent(env: &Env, proposal_id: u64) -> Vec<Address> {
        let signers: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::VetoSigners)
            .unwrap_or(Vec::new(env));
        let mut approvals = Vec::new(env);
        for signer in signers.iter() {
            if env
                .storage()
                .persistent()
                .has(&StorageKey::VetoApprovalReceipt(
                    proposal_id,
                    signer.clone(),
                ))
            {
                approvals.push_back(signer);
            }
        }
        approvals
    }

    /// Issue #988: Returns the consented reason hash for a pending veto, if any.
    pub fn get_veto_reason_hash(env: Env, proposal_id: u64) -> Option<BytesN<32>> {
        env.storage()
            .temporary()
            .get(&StorageKey::VetoReasonHash(proposal_id))
    }

    // ── Issue #68 / #642: veto_proposal ───────────────────────────

/// Approve vetoing an active (or passed) proposal. Once `threshold`
///
/// # Arguments
/// * `env` — host environment
/// * `signer` — see signature
/// * `proposal_id` — see signature
/// * `reason_hash` — see signature
///
/// # Returns
/// * `Ok(...)` on success; see Errors
///
/// # Errors
/// * Authorization / validation errors as defined by this contract
///
/// Access: Caller (require_auth)
pub fn veto_proposal(
        env: Env,
        signer: Address,
        proposal_id: u64,
        reason_hash: BytesN<32>,
    ) -> Result<(), GovernanceError> {
        signer.require_auth();

        // Issue #988: Require explicit consent for veto transitions.
        // Reason hash must be non-empty (cannot be all zeroes).
        let empty_hash = BytesN::from_array(&env, &[0u8; 32]);
        if reason_hash == empty_hash {
            return Err(GovernanceError::ConsentRequired);
        }

        // ── Guard: veto power must still be enabled ───────────────
        let enabled: bool = env
            .storage()
            .instance()
            .get(&StorageKey::VetoPowerEnabled)
            .unwrap_or(false);
        if !enabled {
            return Err(GovernanceError::VetoPowerDisabled);
        }

        // ── Auth: signer must be a configured veto multisig signer ─
        let signers: Vec<Address> = env
            .storage()
            .instance()
            .get(&StorageKey::VetoSigners)
            .ok_or(GovernanceError::VetoMultisigNotConfigured)?;
        if !signers.contains(&signer) {
            return Err(GovernanceError::NotVetoSigner);
        }
        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::VetoThreshold)
            .unwrap_or(0);

        // ── Load proposal ─────────────────────────────────────────
        let mut proposal: GovernanceProposal = Self::load_proposal(&env, proposal_id)?;

        // Issue #998: proposer identity must match the creation-time binding.
        Self::verified_proposer(&env, &proposal)?;

        // ── Guard: only Active or Passed proposals are vetoable ───
        match proposal.status {
            ProposalStatus::Active | ProposalStatus::Passed => {}
            _ => return Err(GovernanceError::NotVetoable),
        }

        // Issue #989: Veto transition state machine check
        let veto_state_key = StorageKey::VetoState(proposal_id);
        let current_veto_state = env
            .storage()
            .instance()
            .get::<_, VetoState>(&veto_state_key)
            .unwrap_or(VetoState {
                status: VetoStatus::Uninitiated,
                approvals_count: 0,
                threshold,
                reason_hash: reason_hash.clone(),
            });

        if current_veto_state.status == VetoStatus::Executed || proposal.status == ProposalStatus::Vetoed {
            return Err(GovernanceError::InvalidVetoTransition);
        }

        let prev_status = current_veto_state.status;

        // Issue #988: every approving signer must consent to the same reason.
        let reason_key = StorageKey::VetoReasonHash(proposal_id);
        // Issue #1207: the temporary `VetoReasonHash` entry can be archived
        // while a partially-approved veto is pending, which would let the next
        // signer choose a fresh reason the earlier signers never consented to.
        // The pending `VetoState` (instance storage, not archivable) carries
        // the consented reason too, so it is authoritative while `Pending`.
        if current_veto_state.status == VetoStatus::Pending
            && current_veto_state.reason_hash != reason_hash
        {
            return Err(GovernanceError::VetoReasonMismatch);
        }
        if let Some(stored_reason) = env.storage().temporary().get::<_, BytesN<32>>(&reason_key) {
            if stored_reason != reason_hash {
                return Err(GovernanceError::VetoReasonMismatch);
            }
        } else {
            env.storage().temporary().set(&reason_key, &reason_hash);
            env.storage().temporary().extend_ttl(
                &reason_key,
                VOTE_RECEIPT_TTL_THRESHOLD_LEDGERS,
                VOTE_RECEIPT_TTL_LEDGERS,
            );
        }

        // ── Record this signer's approval (Issue #1099: durable) ──
        let receipt_key = StorageKey::VetoApprovalReceipt(proposal_id, signer.clone());
        if env.storage().persistent().has(&receipt_key) {
            return Err(GovernanceError::VetoAlreadyApproved);
        }
        env.storage().persistent().set(&receipt_key, &true);
        env.storage().persistent().extend_ttl(
            &receipt_key,
            VOTE_RECEIPT_TTL_THRESHOLD_LEDGERS,
            VOTE_RECEIPT_TTL_LEDGERS,
        );

        // Durable per-signer flags are authoritative, so rebuild the list from
        // them (an archived temporary list can no longer reset the tally). The
        // temporary copy is kept only as a fast-read mirror.
        let approvals_key = StorageKey::VetoApprovals(proposal_id);
        let approvals: Vec<Address> = Self::veto_approvals_from_persistent(&env, proposal_id);
        env.storage().temporary().set(&approvals_key, &approvals);
        env.storage().temporary().extend_ttl(
            &approvals_key,
            VOTE_RECEIPT_TTL_THRESHOLD_LEDGERS,
            VOTE_RECEIPT_TTL_LEDGERS,
        );

        if approvals.len() < threshold {
            let next_state = VetoState {
                status: VetoStatus::Pending,
                approvals_count: approvals.len(),
                threshold,
                reason_hash: reason_hash.clone(),
            };
            env.storage().instance().set(&veto_state_key, &next_state);

            env.events().publish(
                (Symbol::new(&env, "veto_state_transition"), proposal_id),
                VetoStateTransition {
                    proposal_id,
                    previous_status: prev_status,
                    new_status: VetoStatus::Pending,
                    approvals_count: approvals.len(),
                    threshold,
                },
            );

            env.events().publish(
                (
                    Symbol::new(&env, "veto_approved"),
                    proposal_id,
                    signer.clone(),
                ),
                VetoApproved {
                    proposal_id,
                    signer,
                    approvals: approvals.len(),
                    threshold,
                },
            );
            return Ok(());
        }

        // ── Threshold reached: execute the veto ───────────────────
        env.storage().temporary().remove(&approvals_key);
        env.storage().temporary().remove(&reason_key);
        for approved in approvals.iter() {
            env.storage()
                .persistent()
                .remove(&StorageKey::VetoApprovalReceipt(proposal_id, approved));
        }

        Self::transition_status(&env, &mut proposal, ProposalStatus::Vetoed)?;

        let next_state = VetoState {
            status: VetoStatus::Executed,
            approvals_count: approvals.len(),
            threshold,
            reason_hash: reason_hash.clone(),
        };
        env.storage().instance().set(&veto_state_key, &next_state);

        env.events().publish(
            (Symbol::new(&env, "veto_state_transition"), proposal_id),
            VetoStateTransition {
                proposal_id,
                previous_status: prev_status,
                new_status: VetoStatus::Executed,
                approvals_count: approvals.len(),
                threshold,
            },
        );

        // Issue #814: vetoed spam is forfeited like a rejection (documented
        // in governance-security-summary.md).
        Self::forfeit_proposal_deposit(&env, proposal_id, &proposal.proposer)?;

        env.events().publish(
            (
                Symbol::new(&env, "proposal_vetoed"),
                proposal_id,
                signer.clone(),
            ),
            ProposalVetoed {
                proposal_id,
                admin: signer,
                reason_hash,
            },
        );

        Ok(())
    }

    /// Issue #989: Returns the current state of the veto transition state machine for a proposal.
    /// Access: Anyone
    pub fn get_veto_state(env: Env, proposal_id: u64) -> VetoState {
        if let Some(state) = env
            .storage()
            .instance()
            .get::<_, VetoState>(&StorageKey::VetoState(proposal_id))
        {
            return state;
        }

        let threshold: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::VetoThreshold)
            .unwrap_or(0);

        let empty_hash = BytesN::from_array(&env, &[0u8; 32]);

        if let Some(proposal) = env
            .storage()
            .persistent()
            .get::<_, GovernanceProposal>(&StorageKey::Proposal(proposal_id))
        {
            if proposal.status == ProposalStatus::Vetoed {
                return VetoState {
                    status: VetoStatus::Executed,
                    approvals_count: threshold,
                    threshold,
                    reason_hash: empty_hash,
                };
            }
        }

        VetoState {
            status: VetoStatus::Uninitiated,
            approvals_count: 0,
            threshold,
            reason_hash: empty_hash,
        }
    }

    // ── Issue #68 / #990: disable_veto_power ──────────────────────

    /// Permanently disable the admin veto power.
    ///
    /// # Arguments
    /// * `env` — host environment
    ///
    /// # Returns
    /// * `Ok(...)` on success; see Errors
    ///
    /// # Errors
    /// * Authorization / validation errors as defined by this contract
    ///
    /// Access: Caller (require_auth)
    pub fn disable_veto_power(env: Env) -> Result<(), GovernanceError> {
        let empty_hash = BytesN::from_array(&env, &[0u8; 32]);
        Self::internal_disable_veto_power(&env, empty_hash)
    }

    /// Issue #990: Permanently disable the admin veto power with an explicit reason hash.
    ///
    /// Access: Caller (require_auth)
    pub fn disable_veto_power_with_reason(
        env: Env,
        reason_hash: BytesN<32>,
    ) -> Result<(), GovernanceError> {
        let empty_hash = BytesN::from_array(&env, &[0u8; 32]);
        if reason_hash == empty_hash {
            return Err(GovernanceError::ConsentRequired);
        }
        Self::internal_disable_veto_power(&env, reason_hash)
    }

    fn internal_disable_veto_power(
        env: &Env,
        reason_hash: BytesN<32>,
    ) -> Result<(), GovernanceError> {
        let iln_contract = Self::get_iln_contract(env)?;
        iln_contract.require_auth();

        // Issue #1207: the disablement is permanent and its audit record is
        // write-once. A repeat call must not overwrite the original
        // `VetoDisableRecord` (ledger / reason hash) nor re-emit the events.
        if !Self::veto_enabled(env) {
            return Err(GovernanceError::VetoPowerAlreadyDisabled);
        }

        // Issue #981 / ADR-005: the veto may only be retired once an active
        // execution timelock is in place to take over as the safety brake.
        if Self::execution_delay(env) < MIN_ACTIVE_TIMELOCK_LEDGERS {
            return Err(GovernanceError::TimelockNotActive);
        }

        env.storage()
            .instance()
            .set(&StorageKey::VetoPowerEnabled, &false);
        Self::bump_timelock_policy_version(env);

        let record = VetoDisableRecord {
            authorized_by: iln_contract.clone(),
            disabled_at_ledger: env.ledger().sequence(),
            reason_hash: reason_hash.clone(),
        };
        env.storage()
            .instance()
            .set(&StorageKey::VetoDisableRecord, &record);

        env.events().publish(
            (Symbol::new(env, "veto_power_disabled"),),
            VetoPowerDisabled {
                disabled_by: iln_contract.clone(),
            },
        );

        env.events().publish(
            (Symbol::new(env, "veto_disable_recorded"), iln_contract),
            VetoDisableRecorded {
                authorized_by: record.authorized_by,
                disabled_at_ledger: record.disabled_at_ledger,
                reason_hash,
            },
        );

        Ok(())
    }

    /// Returns `true` when admin veto power is still active.
    pub fn is_veto_power_enabled(env: Env) -> bool {
        Self::veto_enabled(&env)
    }

    /// Issue #990: the audit record written when veto power was disabled
    /// (`None` while the veto is still enabled).
    ///
    /// Access: Anyone
    pub fn get_veto_disable_record(env: Env) -> Option<VetoDisableRecord> {
        env.storage().instance().get(&StorageKey::VetoDisableRecord)
    }

    // ── Getters ──────────────────────────────────────────────────

    pub fn get_proposal(env: Env, proposal_id: u64) -> Result<GovernanceProposal, GovernanceError> {
        Self::load_proposal(&env, proposal_id)
    }

    /// `list_proposals` contract entry point.
    ///
    /// Access: Anyone
    pub fn list_proposals(
        env: Env,
        status: Option<ProposalStatus>,
        cursor: Option<u64>,
        page_size: u32,
    ) -> Vec<GovernanceProposal> {
        let count: u64 = env
            .storage()
            .instance()
            .get(&StorageKey::ProposalCount)
            .unwrap_or(0);

        let mut result = Vec::new(&env);
        if count == 0 || page_size == 0 {
            return result;
        }

        let actual_page_size = if page_size > 20 { 20 } else { page_size };
        let start_id = match cursor {
            Some(c) => {
                if c <= 1 {
                    return result;
                }
                (c - 1).min(count)
            }
            None => count,
        };

        for id in (1..=start_id).rev() {
            if let Some(proposal) = env
                .storage()
                .persistent()
                .get::<_, GovernanceProposal>(&StorageKey::Proposal(id))
            {
                let matches_status = match &status {
                    Some(s) => &proposal.status == s,
                    None => true,
                };

                if matches_status {
                    result.push_back(proposal);
                    if result.len() == actual_page_size {
                        break;
                    }
                }
            }
        }

        result
    }

    /// `has_voted` contract entry point.
///
/// Access: Anyone
pub fn has_voted(env: Env, voter: Address, proposal_id: u64) -> bool {
        env.storage().temporary().has(&StorageKey::HasVoted(proposal_id, voter.clone()))
            || env
                .storage()
                .persistent()
                .has(&StorageKey::VoteReceipt(proposal_id, voter))
    }

    // ── Private helpers ──────────────────────────────────────────

    fn execution_delay(env: &Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::ExecutionDelay)
            .unwrap_or(0)
    }

    fn veto_enabled(env: &Env) -> bool {
        env.storage()
            .instance()
            .get(&StorageKey::VetoPowerEnabled)
            .unwrap_or(false)
    }

    fn timelock_policy_version(env: &Env) -> u32 {
        env.storage()
            .instance()
            .get(&StorageKey::TimelockPolicyVersion)
            .unwrap_or(0)
    }

    /// Issue #982: bump the policy version and announce the new policy.
    fn bump_timelock_policy_version(env: &Env) {
        let version = Self::timelock_policy_version(env).saturating_add(1);
        env.storage()
            .instance()
            .set(&StorageKey::TimelockPolicyVersion, &version);
        env.events().publish(
            (Symbol::new(env, "timelock_policy_updated"), version),
            TimelockPolicyUpdated {
                version,
                execution_delay: Self::execution_delay(env),
                veto_enabled: Self::veto_enabled(env),
            },
        );
    }

    /// Issue #982: the ledger a `Passed` proposal may execute at.
    ///
    /// If the policy has not changed since the proposal was queued this is
    /// `eta_ledger`. If it has, the current delay is re-applied from the
    /// queue ledger and the later of the two wins — a policy change can
    /// lengthen a queued proposal's delay but never shorten it. Proposals
    /// queued by a pre-#982 build have no snapshot (unknown queue ledger) and
    /// fail closed to `eta_ledger + current delay`.
    fn effective_eta_ledger(env: &Env, proposal_id: u64, proposal: &GovernanceProposal) -> u32 {
        let current_delay = Self::execution_delay(env);
        let policy: Option<ProposalTimelockPolicy> = env
            .storage()
            .persistent()
            .get(&StorageKey::ProposalTimelockPolicy(proposal_id));
        match policy {
            Some(p) if p.queued => {
                if p.queued_version == Self::timelock_policy_version(env) {
                    proposal.eta_ledger
                } else {
                    proposal
                        .eta_ledger
                        .max(p.queued_ledger.saturating_add(current_delay))
                }
            }
            _ => proposal.eta_ledger.saturating_add(current_delay),
        }
    }

    /// Issue #531: invoke a cross-contract call and report whether it
    /// succeeded, instead of letting a trapped/failed call silently mark the
    /// proposal `Executed`. Uses `try_invoke_contract` so a callee panic or
    /// returned error surfaces here rather than aborting the whole
    /// `execute_proposal` transaction.
    fn invoke_and_check(
        env: &Env,
        contract: &Address,
        func_name: &str,
        args: Vec<soroban_sdk::Val>,
    ) -> bool {
        let result = env.try_invoke_contract::<(), soroban_sdk::Error>(
            contract,
            &Symbol::new(env, func_name),
            args,
        );
        matches!(result, Ok(Ok(())))
    }

    /// Issue #1007: persist the `Active -> Rejected` transition, settle the
    /// deposit and emit `proposal_rejected`. Runs inside a call that returns
    /// `Ok`, so the state change and the event are both committed.
    fn reject_proposal(
        env: &Env,
        proposal: &mut GovernanceProposal,
        reason: RejectionReason,
        quorum: i128,
    ) -> Result<(), GovernanceError> {
        Self::transition_status(env, proposal, ProposalStatus::Rejected)?;
        // Issue #814: rejected / expired without quorum — forfeit the deposit.
        Self::forfeit_proposal_deposit(env, proposal.id, &proposal.proposer)?;
        env.events().publish(
            (Symbol::new(env, "proposal_rejected"), proposal.id),
            ProposalRejectedEvent {
                proposal_id: proposal.id,
                reason,
                votes_for: proposal.votes_for,
                votes_against: proposal.votes_against,
                quorum,
            },
        );
        Ok(())
    }

    fn get_delegate_raw(env: &Env, addr: &Address) -> Option<Address> {
        env.storage()
            .persistent()
            .get(&StorageKey::Delegation(addr.clone()))
    }

    /// Issue #1098: direct predecessors of `addr` in the delegation graph.
    fn get_delegators(env: &Env, addr: &Address) -> Vec<Address> {
        env.storage()
            .persistent()
            .get(&StorageKey::Delegators(addr.clone()))
            .unwrap_or_else(|| Vec::new(env))
    }

    /// Issue #1098: record that `delegator` now points at `delegate`.
    fn add_delegator(env: &Env, delegate: &Address, delegator: &Address) {
        let key = StorageKey::Delegators(delegate.clone());
        let mut list = Self::get_delegators(env, delegate);
        if !list.contains(delegator.clone()) {
            list.push_back(delegator.clone());
            env.storage().persistent().set(&key, &list);
        }
    }

    /// Issue #1098: drop the `delegator -> delegate` reverse edge.
    fn remove_delegator(env: &Env, delegate: &Address, delegator: &Address) {
        let key = StorageKey::Delegators(delegate.clone());
        let list = Self::get_delegators(env, delegate);
        let mut filtered = Vec::new(env);
        for item in list.iter() {
            if item != delegator.clone() {
                filtered.push_back(item);
            }
        }
        if filtered.is_empty() {
            env.storage().persistent().remove(&key);
        } else {
            env.storage().persistent().set(&key, &filtered);
        }
    }

    /// Issue #1098: number of edges on the forward delegation chain starting at
    /// `start` (0 for a terminal). The DEL2 invariant guarantees this never
    /// exceeds `MaxDelegationDepth`, so the walk is bounded.
    fn forward_delegation_depth(env: &Env, start: &Address) -> u32 {
        let max_depth = Self::get_max_delegation_depth(env.clone());
        let mut current = start.clone();
        let mut depth = 0u32;
        while depth < max_depth {
            match Self::get_delegate_raw(env, &current) {
                Some(next) => {
                    current = next;
                    depth += 1;
                }
                None => break,
            }
        }
        depth
    }

    /// Issue #1098: length (in edges) of the longest delegation path that
    /// terminates at `start`, computed over the reverse adjacency. Used to
    /// compute the resulting chain length for every predecessor of a delegator
    /// when a new edge is added, so DEL2 is enforced regardless of insertion
    /// order. Iterative (explicit stack) to keep host stack depth bounded;
    /// memoized so shared sub-paths are visited once.
    fn longest_inbound_depth(env: &Env, start: &Address) -> u32 {
        let mut best: Map<Address, u32> = Map::new(env);
        let mut stack: Vec<(Address, bool)> = Vec::new(env);
        stack.push_back((start.clone(), false));
        while let Some((node, processed)) = stack.pop_back() {
            if processed {
                let preds = Self::get_delegators(env, &node);
                let mut node_best = 0u32;
                for p in preds.iter() {
                    let candidate = best.get(p.clone()).unwrap_or(0).saturating_add(1);
                    if candidate > node_best {
                        node_best = candidate;
                    }
                }
                best.set(node.clone(), node_best);
            } else {
                if best.contains_key(node.clone()) {
                    continue;
                }
                stack.push_back((node.clone(), true));
                let preds = Self::get_delegators(env, &node);
                for p in preds.iter() {
                    if !best.contains_key(p.clone()) {
                        stack.push_back((p, false));
                    }
                }
            }
        }
        best.get(start.clone()).unwrap_or(0)
    }

    /// Walk forward pointers to find the terminal node (one with no further delegate).
    fn resolve_terminal(env: &Env, start: &Address) -> Address {
        let max_depth = env
            .storage()
            .instance()
            .get(&StorageKey::MaxDelegationDepth)
            .unwrap_or(DEFAULT_MAX_DELEGATION_DEPTH);
        let mut current = start.clone();
        let mut depth = 0u32;
        loop {
            if depth >= max_depth {
                break;
            }
            match Self::get_delegate_raw(env, &current) {
                Some(next) => {
                    current = next;
                    depth += 1;
                }
                None => break,
            }
        }
        current
    }

    /// Return the token balance of `addr` to use as the delegation weight.
    fn get_own_balance_for_delegation(env: &Env, addr: &Address) -> Result<i128, GovernanceError> {
        let token_addr = Self::get_gov_token(env)?;
        let token = TokenClient::new(env, &token_addr);
        Ok(token.balance(addr))
    }

    /// Issue #805: the checkpoint-proven own balance usable at reference
    /// ledger `ref_ledger` (a proposal's creation ledger for votes, the
    /// current ledger for delegations).
    ///
    /// Requires a `BalanceCheckpoint` with
    /// `checkpoint.ledger + MIN_VOTE_HOLD_LEDGERS <= ref_ledger` and returns
    /// `min(checkpoint.balance, current)`: the `min` pins the weight to
    /// funds that demonstrably survived from the checkpoint to now, so a
    /// checkpoint recorded with flash funds (repaid before the vote) and a
    /// live balance inflated with flash funds (no aged checkpoint) are both
    /// worthless. Anything else fails with `InsufficientHoldingPeriod`.
    fn proven_own_balance(
        env: &Env,
        voter: &Address,
        current: i128,
        ref_ledger: u32,
    ) -> Result<i128, GovernanceError> {
        match Self::eligible_checkpoint(env, voter, ref_ledger) {
            Some(c) => Ok(c.balance.min(current)),
            None => Err(GovernanceError::InsufficientHoldingPeriod),
        }
    }

    /// Issue #1001: newest of the latest/prior checkpoint slots recorded at
    /// least `MIN_VOTE_HOLD_LEDGERS` before `ref_ledger`.
    fn eligible_checkpoint(env: &Env, voter: &Address, ref_ledger: u32) -> Option<BalanceCheckpoint> {
        let latest: Option<BalanceCheckpoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::BalanceCheckpoint(voter.clone()));
        let prior: Option<BalanceCheckpoint> = env
            .storage()
            .persistent()
            .get(&StorageKey::PriorBalanceCheckpoint(voter.clone()));
        [latest, prior]
            .into_iter()
            .flatten()
            .filter(|c| c.ledger.saturating_add(MIN_VOTE_HOLD_LEDGERS) <= ref_ledger)
            .max_by_key(|c| c.ledger)
    }

    /// Issue #998: returns the proposer bound at creation, refusing the
    /// transition if the stored proposal disagrees. Proposals created before
    /// the binding existed are backfilled once from the persisted proposal.
    fn verified_proposer(
        env: &Env,
        proposal: &GovernanceProposal,
    ) -> Result<Address, GovernanceError> {
        let key = StorageKey::ProposalProposer(proposal.id);
        match env.storage().persistent().get::<StorageKey, Address>(&key) {
            Some(bound) if bound == proposal.proposer => Ok(bound),
            Some(_) => Err(GovernanceError::ProposerIdentityMismatch),
            None => {
                env.storage().persistent().set(&key, &proposal.proposer);
                Ok(proposal.proposer.clone())
            }
        }
    }

    /// Issues #987/#992: `sequence + delay` with rollover wrap, never 0 (the
    /// legacy "no eta" sentinel); a wrap onto 0 moves one ledger later.
    pub fn compute_eta(sequence: u32, delay: u32) -> u32 {
        match sequence.wrapping_add(delay) {
            0 => 1,
            eta => eta,
        }
    }

    /// Issue #992: delay actually applied to new `Passed` proposals. Once
    /// veto power is retired the production floor is enforced even if the
    /// stored (legacy) value is lower.
    fn effective_execution_delay(env: &Env) -> u32 {
        let stored: u32 = env
            .storage()
            .instance()
            .get(&StorageKey::ExecutionDelay)
            .unwrap_or(0_u32);
        let veto_enabled: bool = env
            .storage()
            .instance()
            .get(&StorageKey::VetoPowerEnabled)
            .unwrap_or(false);
        if !veto_enabled && stored < MIN_PRODUCTION_EXECUTION_DELAY_LEDGERS {
            MIN_PRODUCTION_EXECUTION_DELAY_LEDGERS
        } else {
            stored
        }
    }

    /// Add `delta` (may be negative) to the `DelegatedToMe` tally of `addr`.
    fn adjust_delegated_to_me(env: &Env, addr: &Address, delta: i128) {
        let key = StorageKey::DelegatedToMe(addr.clone());
        let current: i128 = env.storage().persistent().get(&key).unwrap_or(0_i128);
        let updated = current.saturating_add(delta);
        if updated <= 0 {
            env.storage().persistent().remove(&key);
        } else {
            env.storage().persistent().set(&key, &updated);
        }
    }
}

#[cfg(test)]
mod test;
#[cfg(test)]
mod tests_benchmarks;
#[cfg(test)]
mod tests_differential;
#[cfg(test)]
mod tests_proof_obligations;
// Issue #1375: fuzz governance list filters with extreme proposal identifiers
#[cfg(test)]
mod tests_list_proposals_fuzz;
