# Oracle Recovery Decision Table (Issue #1368)

**Audience:** operators / on-call responding to an oracle feeder outage or
disagreement on `invoice_liquidity`.

**What this is:** a compact mapping from an *observed* oracle state to the
read-only checks that confirm it and the actions that are actually permitted
from it. It does not replace the on-chain checks — every row names the
exact contract function or test that backs it, so a claim here can always be
re-verified against source. **Never treat stale, circuit-open, or fallback
(single-source/degraded-median) data as a verified price** just because a
number is returned — that is exactly the failure mode this table exists to
prevent.

All functions below are on `contracts/invoice_liquidity/src/oracle_registry.rs`
unless noted. "Read-only" means the function performs no storage writes and
cannot be mistaken for a reset/recovery action.

## State → evidence → action

| State | Observable symptoms / evidence | Read-only diagnostic | Can price-dependent ops (`fund_invoice`) proceed? | Permitted next action |
|---|---|---|---|---|
| **Healthy** | `OracleHealthStatus.is_stale == false`; `circuit_tripped == false` | `get_oracle_status` (aggregate: resolved oracle, health, circuit, recovery, quorum, price sources in one call) or `get_oracle_health` (single-oracle snapshot) | Yes | None — routine monitoring only |
| **Stale (single oracle, circuit still closed)** | `OracleHealthStatus.is_stale == true`; `consecutive_stale_count` rising; `circuit_tripped == false` | `get_oracle_health`, or poll `check_oracle_health` (the permissionless, never-erroring entrypoint keepers should call to *record* an observation — see `tests_oracle_registry.rs::test_check_oracle_health_detects_stale_data_without_erroring`) | No for the stale feed — `fund_invoice`'s inline gate (`require_healthy_price_feed`) rejects with `OracleDataStale` even though the circuit hasn't tripped yet | Diagnose the feeder off-chain; do **not** call `reset_oracle_circuit` (nothing to reset — the circuit isn't open) |
| **Circuit open (tripped)** | `is_oracle_circuit_tripped == true`; tripped after `MAX_CONSECUTIVE_STALE_QUERIES` consecutive stale observations (`record_oracle_health` → `oracle_circuit_tripped` event) | `is_oracle_circuit_tripped`, `get_oracle_status.circuit_tripped`, or the `oracle_circuit_tripped` event log | No — `require_healthy_price_feed` rejects with `OracleCircuitOpen`; `resolve_oracle_for_verification` excludes the tripped oracle from the funding-gate's priority chain (`OracleResolution::CircuitOpen` if nothing else resolves) | Either (a) let half-open auto-recovery run (see next row), or (b) admin-gated `reset_oracle_circuit` *only after* confirming the feeder is genuinely healthy again — see `tests_oracle_registry.rs::test_reset_oracle_circuit_requires_admin` / `::test_reset_oracle_circuit_clears_flag_and_restores_verification` |
| **Circuit half-open (auto-recovering)** | `get_circuit_recovery_state` returns `Some(CircuitRecoveryState)` with `consecutive_healthy > 0`; circuit still `tripped == true` | `get_circuit_recovery_state` (in-progress streak) alongside `is_oracle_circuit_tripped` | No, until the streak completes | None — this is **automatic**, driven only by the same oracle that tripped the breaker serving `CIRCUIT_RECOVERY_HEALTHY_OBSERVATIONS` consecutive fresh, timestamp-advancing responses across at least `CIRCUIT_RECOVERY_MIN_LEDGERS` ledgers (`maybe_recover_oracle_circuit`). A *different* (even healthy) oracle never recovers someone else's trip (`tests_oracle_freshness.rs::test_1191_recovery_ignores_different_oracle`); a single fresh query never recovers alone (`::test_1191_single_fresh_query_does_not_recover`); any unhealthy observation resets the streak to 0 (`::test_1191_recovery_resets_on_stale_observation`) |
| **Unavailable / unconfigured** | `resolve_oracle` (or `resolve_oracle_for_verification`) returns nothing resolvable; `OracleResolution::Unconfigured` | `get_oracle_status.resolved_oracle == None` | Existing fail-open behavior: no oracle registered means verification is a no-op (documented pre-existing behavior, not new) | Register an oracle (`register_oracle` / `register_token_oracle`) before relying on price-gated funding for this feed + token |
| **Rejected — no usable price source** | `get_verified_price` / `get_verified_price_with_provenance` return `Err(NoPriceSource)` (zero sources, or every source `Invalid`) or `Err(AllPriceSourcesRejected)` (every queried source mutually deviated past threshold) | `get_oracle_price_source_health` — never errors; reports `accepted_median: None` plus each source's individual `PriceSourceStatus` (`Stale`/`Invalid`/`Excluded`) instead of trapping (`tests_oracle_price_diagnostics.rs::health_returns_an_explicit_empty_result_for_an_unregistered_feed`) | No | Diagnose per-source status first (see Multi-source disagreement below); do not add a source purely to force a median — `add_price_source` is admin/governance-gated for a reason |
| **Fallback — single-source or degraded median** | `VerifiedPriceProvenance.mode == DirectSingleSource` (only one source ever registered — documented, accepted single-point-of-failure risk, not a bug), or `DirectMedian` with a non-empty `rejected_sources` | `get_verified_price_with_provenance` — reports `mode`, `contributing_sources`, `rejected_sources`, and `max_deviation_bps_applied` for the exact price that would be (or was) returned (`tests_oracle_price_diagnostics.rs::provenance_reports_direct_median_mode_with_contributing_and_rejected_sources`) | Yes, but the caller must treat it as weaker evidence than a full agreeing median — this is *not* the same confidence level as `Healthy` | Register additional independent price sources if `DirectSingleSource` is not an accepted long-term state for this feed; investigate any `rejected_sources` entry via its emitted `PriceOutlierRejected` event before assuming it is the compromised one (two-source disagreement cannot be resolved on-chain — see module header comment in `oracle_registry.rs`) |

## Multi-source disagreement and fallback provenance

When two or more price sources are registered for a feed, `get_verified_price`
computes the median of all successfully-queried prices and excludes any
source that deviates from it by more than `get_max_price_deviation_bps()`
(`PriceOutlierRejected` event per exclusion), then returns the median of the
survivors. This is visible to an operator two ways, both backed by the
*same* underlying computation (`compute_verified_price`), so they can never
disagree with each other or with the price `fund_invoice` actually used:

- **`get_verified_price_with_provenance`** — the price plus `mode`
  (`Twap` / `DirectSingleSource` / `DirectMedian`), `contributing_sources`,
  `rejected_sources`, and the deviation threshold actually applied. Use this
  to answer "what fed the price I was just quoted?"
- **`get_oracle_price_source_health`** — per-source diagnostics
  (`Reachable` / `Stale` / `Invalid` / `Excluded`) for *every* registered
  source, even ones that did not contribute, and never errors (an
  all-stale or all-invalid source set returns `accepted_median: None`
  instead of trapping). Use this to answer "why didn't source X count?"

**Degenerate two-source case:** with exactly two sources, the median is
their average, so a single liar deviates from it by the same amount the
honest source does — there is no way to tell which one is lying from the
data alone. Past the configured threshold this correctly rejects *both*
(`AllPriceSourcesRejected`) rather than guessing. Treat a two-source
`AllPriceSourcesRejected` as "need a third source," not as "pick one."

## What this table deliberately does not change

Per the issue's scope, this is documentation only — it does not change
oracle selection, staleness thresholds, or source configuration. Every
threshold named above (`MAX_CONSECUTIVE_STALE_QUERIES`,
`CIRCUIT_RECOVERY_HEALTHY_OBSERVATIONS`, `CIRCUIT_RECOVERY_MIN_LEDGERS`,
`DEFAULT_MAX_PRICE_DEVIATION_BPS`) is a recommendation to read from source,
not a value restated here to drift out of sync with it.
