//! Issue #1372 — repository-level storage migration manifest.
//!
//! `contracts/storage-migration-manifest.json` is the single machine-readable
//! place release tooling can read every contract crate's current storage
//! version, supported predecessor versions, and required deployment order,
//! instead of having to independently inspect each crate's (possibly
//! nonexistent) versioning scheme. This suite validates the checked-in
//! manifest against the one real source declaration that exists today
//! (`crate::constants::CURRENT_STORAGE_VERSION`) and against its own
//! structural/ordering invariants, then proves each failure mode the
//! acceptance criteria call out actually fails with fixtures.
#![cfg(test)]

use serde_json::Value;

const MANIFEST_JSON: &str = include_str!("../../storage-migration-manifest.json");

/// Every contract crate under `contracts/` that is a real workspace member
/// (mirrors the `contracts/*` glob in the workspace `Cargo.toml`, minus the
/// excluded `tests`/`examples` containers). Kept as an explicit list here so
/// an added/removed crate is a visible one-line diff in this file rather
/// than a silent manifest drift.
const EXPECTED_CRATES: &[&str] = &[
    "invoice_liquidity",
    "reputation_bonus",
    "insurance_pool",
    "iln_distribution",
    "iln_governance",
];

struct CrateEntry {
    name: String,
    current_version: u32,
    supported_predecessors: Vec<u32>,
    deployment_order: u32,
}

fn parse_value(value: &Value) -> Vec<CrateEntry> {
    value["crates"]
        .as_array()
        .expect("manifest must have a `crates` array")
        .iter()
        .map(|c| CrateEntry {
            name: c["name"]
                .as_str()
                .expect("crate entry needs a name")
                .to_string(),
            current_version: c["current_version"]
                .as_u64()
                .expect("crate entry needs current_version") as u32,
            supported_predecessors: c["supported_predecessors"]
                .as_array()
                .expect("crate entry needs supported_predecessors")
                .iter()
                .map(|v| v.as_u64().expect("predecessor must be a number") as u32)
                .collect(),
            deployment_order: c["deployment_order"]
                .as_u64()
                .expect("crate entry needs deployment_order") as u32,
        })
        .collect()
}

fn parse(json: &str) -> Vec<CrateEntry> {
    let value: Value = serde_json::from_str(json).expect("manifest must be valid JSON");
    parse_value(&value)
}

/// Structural + ordering invariants, independent of any source constant.
/// Returns `Err` naming the affected contract rather than panicking, so
/// both the real manifest and the fixtures below can assert on the reason.
fn validate(entries: &[CrateEntry]) -> Result<(), String> {
    for name in EXPECTED_CRATES {
        if !entries.iter().any(|e| e.name == *name) {
            return Err(format!("manifest omits contract crate `{name}`"));
        }
    }

    for e in entries {
        for &p in &e.supported_predecessors {
            if p >= e.current_version {
                return Err(format!(
                    "`{}` lists predecessor version {} that is not less than its current_version {}",
                    e.name, p, e.current_version
                ));
            }
        }
        if e.deployment_order == 0 {
            return Err(format!("`{}` has an invalid deployment_order 0", e.name));
        }
    }

    // Deployment order must respect each crate's real cross-contract
    // initialize() dependencies (see the manifest's per-crate `notes`):
    // iln_distribution's initialize() takes invoice_liquidity's address,
    // and iln_governance's initialize() takes invoice_liquidity's,
    // iln_distribution's, and reputation_bonus's addresses.
    let order_of = |name: &str| -> Option<u32> {
        entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.deployment_order)
    };
    if let (Some(il), Some(dist)) = (order_of("invoice_liquidity"), order_of("iln_distribution")) {
        if dist <= il {
            return Err(
                "`iln_distribution` must have a deployment_order after `invoice_liquidity` \
                 (its initialize() takes invoice_liquidity's address)"
                    .to_string(),
            );
        }
    }
    if let (Some(il), Some(dist), Some(rep), Some(gov)) = (
        order_of("invoice_liquidity"),
        order_of("iln_distribution"),
        order_of("reputation_bonus"),
        order_of("iln_governance"),
    ) {
        if gov <= il || gov <= dist || gov <= rep {
            return Err(
                "`iln_governance` must have a deployment_order after `invoice_liquidity`, \
                 `iln_distribution`, and `reputation_bonus` (its initialize() takes all three \
                 contracts' addresses)"
                    .to_string(),
            );
        }
    }

    Ok(())
}

/// The one real source-declaration cross-check available today: only
/// `invoice_liquidity` has an actual versioned storage constant.
fn check_matches_source(entries: &[CrateEntry]) -> Result<(), String> {
    let il = entries
        .iter()
        .find(|e| e.name == "invoice_liquidity")
        .ok_or_else(|| "manifest omits contract crate `invoice_liquidity`".to_string())?;
    if il.current_version != crate::constants::CURRENT_STORAGE_VERSION {
        return Err(format!(
            "`invoice_liquidity` manifest current_version {} does not match \
             crate::constants::CURRENT_STORAGE_VERSION {} — update the manifest when \
             bumping the source constant",
            il.current_version,
            crate::constants::CURRENT_STORAGE_VERSION
        ));
    }
    Ok(())
}

#[test]
fn checked_in_manifest_covers_every_crate_and_is_internally_consistent() {
    let entries = parse(MANIFEST_JSON);
    assert_eq!(
        validate(&entries),
        Ok(()),
        "checked-in storage-migration-manifest.json failed structural validation"
    );
}

#[test]
fn checked_in_manifest_invoice_liquidity_version_matches_source_constant() {
    let entries = parse(MANIFEST_JSON);
    assert_eq!(
        check_matches_source(&entries),
        Ok(()),
        "checked-in storage-migration-manifest.json is stale relative to source"
    );
}

// ─── Fixtures: the manifest format must actually be able to fail ───────────

fn fixture_with(mutate: impl FnOnce(&mut Value)) -> Vec<CrateEntry> {
    let mut value: Value = serde_json::from_str(MANIFEST_JSON).unwrap();
    mutate(&mut value);
    parse_value(&value)
}

#[test]
fn fixture_omitted_contract_fails() {
    let entries = fixture_with(|v| {
        v["crates"]
            .as_array_mut()
            .unwrap()
            .retain(|c| c["name"] != "iln_governance");
    });
    let err = validate(&entries).unwrap_err();
    assert!(
        err.contains("iln_governance"),
        "error must name the omitted contract: {err}"
    );
}

#[test]
fn fixture_stale_version_fails() {
    let entries = fixture_with(|v| {
        for c in v["crates"].as_array_mut().unwrap() {
            if c["name"] == "invoice_liquidity" {
                c["current_version"] = Value::from(2);
            }
        }
    });
    let err = check_matches_source(&entries).unwrap_err();
    assert!(
        err.contains("invoice_liquidity"),
        "error must name the stale contract: {err}"
    );
}

#[test]
fn fixture_invalid_order_fails() {
    let entries = fixture_with(|v| {
        for c in v["crates"].as_array_mut().unwrap() {
            if c["name"] == "iln_governance" {
                c["deployment_order"] = Value::from(1);
            }
        }
    });
    let err = validate(&entries).unwrap_err();
    assert!(
        err.contains("iln_governance"),
        "error must name the contract with the invalid order: {err}"
    );
}
