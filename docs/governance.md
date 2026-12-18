# ILN Governance

This document reflects the governance system as actually implemented in
`contracts/iln_governance/src/lib.rs`.  It covers proposal creation, voting
mechanics, quorum rules, execution, admin veto, and security considerations.

---

## Table of contents

1. [Overview](#1-overview)
2. [Governance token and voting power](#2-governance-token-and-voting-power)
3. [Governable parameters](#3-governable-parameters)
4. [Proposal lifecycle](#4-proposal-lifecycle)
5. [Worked example — end-to-end proposal](#5-worked-example--end-to-end-proposal)
6. [Quorum and majority rules](#6-quorum-and-majority-rules)
7. [Execution mechanics](#7-execution-mechanics)
8. [Admin veto power](#8-admin-veto-power)
9. [Security considerations](#9-security-considerations)
10. [Past governance decisions](#10-past-governance-decisions)

---

## 1. Overview

ILN governance lets token holders propose and vote on protocol changes on-chain.
The `GovContract` (`contracts/iln_governance`) orchestrates voting; when a
proposal passes it cross-contract-calls the `InvoiceLiquidityContract` to apply
the change atomically.

A **configurable timelock delay** protects the protocol between a proposal passing and its
execution. When a proposal is created, the current execution delay (in ledgers) is snapshotted
immutably. When the proposal passes, its execution `eta_ledger` is scheduled. Execution strictly
requires that the current ledger has advanced past the ETA (`current_ledger > eta_ledger`), preventing
same-ledger execution. Dedicated `TimelockScheduled` and `TimelockExecuted` events provide auditable tracking.

During the early protocol phase an **admin veto power** exists as an emergency
brake.  This power is time-limited and can be permanently disabled by a
governance vote before mainnet launch (see [Section 8](#8-admin-veto-power)).

---

## 2. Governance token and voting power

Voting power is read from checkpoints, not the live balance at vote call time.
Because Soroban cannot enumerate token holders on-chain, there is no global
snapshot at proposal creation. Instead each voter maintains a
`BalanceCheckpoint { balance, ledger }`:

- Record one with `checkpoint_balance(voter)` (or automatically as proposer
  via `create_proposal`). Query it with `get_voter_checkpoint(voter)`.
- A vote on a proposal created at ledger `C` may only draw on a checkpoint
  with `ledger + 10 <= C` (`MIN_VOTE_HOLD_LEDGERS = 10`, ~50 s), carrying
  `min(checkpoint.balance, current_balance)`. A first vote with no such
  checkpoint fails with `GovernanceError::InsufficientHoldingPeriod`.
- The proposer's balance is additionally snapshotted at `create_proposal`
  (where real funds must clear the proposer-balance gate and escrow) and
  reused for the proposer's own vote; the proposal's creation ledger is
  stored per proposal (`get_proposal_created_ledger`).
- Once recorded, a voter's per-proposal `VoteWeightSnapshot` is reused for
  that proposal's duration, and the applied weight (linear or quadratic) is
  kept in the `AppliedVoteWeight` receipt.

This closes the same-transaction flash-loan window (Issue #805): a loan that
is borrowed, voted with, and repaid atomically can never age a checkpoint
past the holding period, so the inflated balance is worthless. The cost is
UX: a newly funded address must checkpoint once and wait ~10 ledgers before
its first vote counts (it stays eligible on all later proposals).

| Property | Value |
|----------|-------|
| Token | Address supplied to `initialize(gov_token)` |
| Unit of power | 1 token = 1 vote (raw balance in stroops) |
| Snapshot | Per-voter balance checkpoint + per-proposal vote-weight snapshot |
| Holding period | Checkpoint must predate proposal creation by ≥ 10 ledgers |
| Minimum power | Must be > 0 (0-weight callers are rejected with `GovernanceError::NoVotingPower`) |

---

## 3. Governable parameters

All on-chain actions are defined by the `ProposalAction` enum.

| Variant | Target function | Description |
|---------|----------------|-------------|
| `UpdateFeeRate(u32)` | `update_fee_rate` | Set protocol fee in basis points (0–10 000) |
| `UpdateMaxDiscountRate(u32)` | `update_max_discount` | Cap on invoice discount rates in basis points |
| `AddToken(Address)` | `add_token` | Whitelist a new payment token |
| `RemoveToken(Address)` | `remove_token` | Delist an existing payment token |
| `RegisterOracle(OracleFeedType, Address)` | `register_oracle` | Register (or update) the default oracle for a feed type |
| `RemoveOracle(OracleFeedType)` | `remove_oracle` | Remove the default oracle for a feed type |

> **Before proposing a `RegisterOracle` action:** see
> [Oracle Provider Vetting](oracle-provider-vetting.md) for the disclosure
> criteria (track record, data-source decentralization, freshness SLA,
> incident history) a proposal must include, and the required proposal
> template.

Admin-only functions that are **not** governable via proposals:
`set_admin`, `set_distribution_contract`.

Governance **can** disable the admin veto power by passing a proposal that
cross-contract-calls `disable_veto_power()` on the governance contract (via the
ILN contract).

---

## 4. Proposal lifecycle

```
                ┌─────────────┐
                │   Created   │  create_proposal() called
                └──────┬──────┘
                       │  voting opens immediately
                ┌──────▼──────┐
                │   Active    │  voters call cast_vote(support=true/false)
                └──────┬──────┘
          ┌────────────┼────────────┬──────────────────────┐
          │            │            │                      │
          │    end_time reached     │               admin calls
          │                        │               veto_proposal()
   ┌──────▼──────┐          ┌──────▼──────┐        ┌──────▼──────┐
   │  Rejected   │          │   Passed    │        │   Vetoed    │
   │(no quorum / │          └──────┬──────┘        └─────────────┘
   │  against)   │                 │  execute_proposal() called
   └─────────────┘          ┌──────▼──────┐
                            │  Executed   │  ILN contract updated
                            └─────────────┘
```

### Proposal statuses

| Status | Description |
|--------|-------------|
| `Active` | Voting is open |
| `Passed` | Voting closed, quorum and majority met — awaiting execution |
| `Rejected` | Voting closed, quorum not met or majority against |
| `Executed` | Proposal passed and the on-chain action was applied |
| `Vetoed` | Admin used emergency veto before the proposal was executed |

### Voting window

Each proposal has a fixed **3-day (259 200 second)** voting window starting
from the ledger timestamp at the moment `create_proposal` is invoked.

### Double-vote prevention

A `HasVoted(proposal_id, voter_address)` key is stored in Soroban temporary
storage when a vote is cast. The receipt is only needed through the proposal's
3-day voting window, so it is extended to 69,120 ledgers: approximately 4 days
at 5 seconds per ledger. This covers the full voting period plus a 1-day buffer
for boundary reads and indexers while allowing automatic expiry. Attempting to
vote again while the receipt is live returns `AlreadyVoted`.

---

## 5. Worked example — end-to-end proposal

Suppose the community wants to raise the protocol fee from 0 to 50 bps (0.5%).

```
Step 1 — Create the proposal
────────────────────────────
Caller: any address holding at least `MinProposalBalance` (default 1 000
stroops; plus the forfeitable `MinProposalDeposit` escrow when enabled)
Function: GovContract::create_proposal(creator, ProposalAction::UpdateFeeRate(50), hash, 50)
Result: proposal_id = 1
        voting_end  = now + 259_200

Step 1b — Checkpoint (new holders only)
────────────────────────────────────────
A voter whose balance was never checkpointed calls once, well before voting:
  GovContract::checkpoint_balance(voter_addr)
(Aged ≥ 10 ledgers before the proposal below is created.)

Step 2 — Vote
─────────────
During the 3-day window, token holders call:
  GovContract::cast_vote(voter_addr, proposal_id=1, support=true)   // For
  GovContract::cast_vote(voter_addr, proposal_id=1, support=false)  // Against

Each call uses the stored checkpoint-backed weight for that proposal/voter
pair and adds it to votes_for or votes_against.

Step 3 — Execute (after voting_end)
────────────────────────────────────
Anyone calls: GovContract::execute_proposal(proposal_id=1)

The contract checks:
  total_votes = votes_for + votes_against
  quorum      = stored_total_supply * min_quorum_bps / 10_000  (default 10%)

  If total_votes < quorum      → status = Rejected, deposit forfeited,
                                 ProposalRejected{reason: QuorumNotReached} emitted, call returns Ok
  If votes_for > votes_against → status = Passed, then:
    invoke_contract(iln_contract, "update_fee_rate", [50])
    status = Executed (if the call fails: ProposalExecutionFailed emitted,
                       call returns Ok, status stays Passed and is retryable)
  Else                         → status = Rejected, deposit forfeited,
                                 ProposalRejected{reason: MajorityAgainst} emitted, call returns Ok

Emergency path — Admin veto before execution
─────────────────────────────────────────────
If the admin decides the proposal is harmful, at any point while it is
Active or Passed they can call:
  GovContract::veto_proposal(proposal_id=1, reason_hash)
  → status = Vetoed; ProposalVetoed event emitted; proposal cannot be executed
```

---

## 6. Quorum and majority rules

| Parameter | Value | Source |
|-----------|-------|--------|
| Quorum threshold | Configurable, default 10% of `total_supply` | `min_quorum_bps` (1 000 bps) |
| Majority rule | Simple majority (`votes_for > votes_against`) | Strict `>` |
| Abstain option | Not supported; every vote is For or Against | — |

> **Note:** `total_supply` is **not** a caller-supplied argument.
> `execute_proposal(proposal_id)` reads the contract-stored
> `GovTokenTotalSupply` (seeded by `initialize`, readable via
> `get_gov_token_total_supply`, updatable only by the ILN contract via
> `set_gov_token_total_supply`). A live SAC `total_supply()` query does not
> exist in `soroban-sdk` 21.x's SEP-41 token interface, so the tracked counter
> is the on-chain source of truth; an indexer/keeper must keep it in sync
> with real mints and burns (residual staleness risk — see
> [Governance Security Summary §3.3](governance-security-summary.md)).

---

## 7. Execution mechanics

`execute_proposal` uses `env.invoke_contract` to call the ILN contract
synchronously.  If the cross-contract call reverts, `execute_proposal`
also reverts, leaving the proposal status unchanged (`Passed`).  It can be
retried once the root cause is fixed.

Execution is two-step: the first `execute_proposal` after `voting_end` moves a
winning proposal to `Passed` and sets `eta_ledger`; a later call executes it
once `current_ledger >= eta_ledger`. The delay is the admin-configured
`execution_delay` (ledgers, default `0`).

**Timelock policy versioning (Issue #982).** Every change to the timelock
policy (an effective `set_execution_delay` change or `disable_veto_power`)
bumps `get_timelock_policy_version()` and emits `timelock_policy_updated`.
Each proposal persists a `ProposalTimelockPolicy` snapshot
(`get_proposal_timelock_policy(id)`) recording the version/delay at creation
and at queue time. The delay applied at queue time is
`max(delay at creation, delay at queue)`, and if the policy version changes
after queueing, the current delay is re-applied from the queue ledger with the
later eta winning. A policy change can therefore lengthen, but never shorten,
an in-flight proposal's timelock. See
[governance-timelock-policy.md](governance-timelock-policy.md).

---

## 8. Admin veto power

### Purpose

In the early protocol phase before full decentralisation the admin holds an
emergency veto power.  This allows blocking a governance proposal that would
cause irreparable harm (e.g. setting fees to 100%) before the proposal is
executed on-chain.

### Function: `veto_proposal(proposal_id, reason_hash)`

| Property | Detail |
|----------|--------|
| Callable by | Admin only (`admin.require_auth()`) |
| Vetoable statuses | `Active`, `Passed` |
| Non-vetoable statuses | `Executed`, `Rejected`, `Vetoed` (returns `NotVetoable`) |
| Result | Proposal status set to `Vetoed`; `ProposalVetoed` event emitted |
| `reason_hash` | `BytesN<32>` — SHA-256 hash of an off-chain document explaining the reason |

### Function: `disable_veto_power()`

| Property | Detail |
|----------|--------|
| Callable by | ILN contract (`iln_contract.require_auth()`) — triggered by a passed governance proposal |
| Precondition (Issue #981) | `get_execution_delay() >= MIN_ACTIVE_TIMELOCK_LEDGERS` (17,280 ledgers ≈ 24 h); otherwise returns `TimelockNotActive` and the veto stays enabled |
| Effect | Sets `VetoPowerEnabled = false` permanently (one-way switch); bumps the timelock policy version |
| After disabling | Any call to `veto_proposal` returns `VetoPowerDisabled`; `set_execution_delay` rejects values below `MIN_ACTIVE_TIMELOCK_LEDGERS` with `TimelockNotActive`; proposals already queued have the active delay re-applied from their queue ledger |

### Function: `is_veto_power_enabled() → bool`

Read-only getter.  Returns `true` while the veto power is active.

### Function: `get_timelock_status() → TimelockStatus`

Read-only. Returns `{ execution_delay, veto_enabled, veto_signer_count, veto_threshold }`
in one call. Use it as the pre-/post-handoff check (see below).

### Function: `get_proposal_eta(proposal_id) → u32`

Read-only. Returns `eta_ledger` (`0` until the proposal passes; `ProposalNotFound`
for unknown ids).

### Timelock after the veto is disabled (Issues #991 / #993 / #996 / #997)

Once `disable_veto_power()` runs, the execution delay is the only brake between
a passed vote and execution. Behaviour, all covered by `test.rs`:

| Property | Behaviour |
|---|---|
| ETA | Stamped as `ledger_sequence + execution_delay` (saturating) when the proposal moves Active → Passed; later `set_execution_delay` calls do **not** move a queued ETA |
| Boundary | `sequence == eta - 1` → `TimelockNotExpired`; `sequence == eta` → executes |
| In-flight proposals | A proposal queued while the veto was live keeps its full delay after the veto is disabled; vetoed proposals stay `Vetoed` |
| `set_execution_delay` | Stored `Admin` only. Before `initialize` it now returns `NotInitialized` (previously the first caller was installed as admin) |
| `create_proposal` | Requires the proposer's auth and a balance ≥ `MinProposalBalance` (and ≥ the deposit, if set); a rejected call leaves no proposal behind |

**Rollout / recovery.** Before calling `disable_veto_power()`: (1) set a non-zero
delay with `set_execution_delay`; (2) confirm with `get_timelock_status()`; (3) after the
call, confirm `veto_enabled == false` and the delay is unchanged. The disable is
one-way. Recovery from a mistaken delay is `set_execution_delay` by the admin
(affects only proposals queued afterwards); a delay of `u32::MAX` makes new
proposals unexecutable and is corrected the same way. No storage layout changes —
the new methods are read-only and the only behavioural change is the pre-init
`set_execution_delay` rejection; no migration is required.

### Initialisation

`initialize(iln_contract, gov_token, admin)` now requires an `admin` address.
`VetoPowerEnabled` is set to `true` at initialisation time.

### Intended removal timeline

`disable_veto_power()` **must be called via governance vote before mainnet
launch**.  Until it is called, the admin retains unilateral veto authority.

---

## 9. Security considerations

### Admin veto abuse

The admin veto is a centralisation risk.  Mitigations:
- Veto is **emit-only** — the admin cannot execute arbitrary code, only stop a proposal.
- A `reason_hash` is recorded on-chain so the rationale is publicly verifiable off-chain.
- Governance can permanently remove the power via `disable_veto_power()`.
- All vetoes emit `ProposalVetoed` events providing a full audit trail.

### Quorum attacks

An attacker with > 10% of supply can reach quorum alone.  Mitigations:
- Increase the quorum threshold via a governance proposal.
- Introduce a minimum proposal delay so the community can react.

### Flash-loan / balance manipulation

Voting power is pinned to checkpoints that must predate the proposal
(Issue #805): a first vote with no checkpoint aged ≥ 10 ledgers before the
proposal's creation fails with `InsufficientHoldingPeriod`, and an aged
checkpoint only carries `min(checkpoint, current)`. Same-transaction
borrow-vote-repay (and splitting the loan across fresh Sybil addresses, see
the quadratic Sybil analysis in the
[Governance Security Summary](governance-security-summary.md)) cannot mint
voting power. Delegation entries are gated the same way; un-delegation
always succeeds so no tally can get stuck. Residual: the proposer's own
creation-time snapshot uses the live balance (real funds must still clear
the proposer gate and deposit escrow), and a multi-ledger (non-flash) borrow
held past the holding period is indistinguishable from owned tokens.

### Delegation

Transitive vote delegation is implemented (Issue #64).  Cycle detection and a
maximum depth of 10 hops prevent infinite loops.  Delegating moves the
delegator's proven (checkpoint-aged, `min`-capped) balance (Issue #805);
un-delegating always succeeds so tallies cannot get stuck.

### Double-proposal spam

Proposal creation requires holding `MinProposalBalance` plus the forfeitable
`MinProposalDeposit` escrow when enabled (Issue #814); forfeits go to the
treasury sink (or stay locked when no sink is set).

---

## 10. Past governance decisions

*This section serves as a historical record of community decisions.*

- *(Currently empty — no proposals have been executed yet.)*