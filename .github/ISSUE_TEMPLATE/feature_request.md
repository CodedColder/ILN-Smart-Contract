---
name: Feature Request
about: Suggest an improvement or new capability
labels: enhancement
---

## Feature Request

### Problem Statement
<!-- What problem does this feature solve? -->

### Proposed Solution
<!-- How would you like to see it implemented? -->

### User Story
<!-- Optional: As a [role], I want [feature] so that [benefit] -->

### Package Affected
<!-- Check all that apply -->
- [ ] SDK (@iln/sdk)
- [ ] CLI (@iln/cli)
- [ ] Indexer (@iln/indexer)
- [ ] Notifications
- [ ] Smart Contracts
- [ ] Documentation
- [ ] Other (please specify)

### Alternatives Considered
<!-- What other approaches did you consider? -->

### Impact
<!-- How would this benefit users? -->

### Additional Context
<!-- Screenshots, mockups, links, or any other relevant information -->

diff --git a/.github/ISSUE_TEMPLATE/bug_report.md b/.github/ISSUE_TEMPLATE/bug_report.md
index a692c77..bc3d422 100644
--- a/.github/ISSUE_TEMPLATE/bug_report.md
+++ b/.github/ISSUE_TEMPLATE/bug_report.md
@@ -23,6 +23,13 @@ labels: bug
 
 ### Error code (if applicable)
 
+### Support bundle (contract incidents)
+<!-- Follow docs/support-bundle.md. Never paste secret keys, .env files, or invoice documents. -->
+- Contract ID(s):
+- Ledger sequence:
+- Transaction hash(es):
+- Sanitized command output:
+
 ### Additional context
 
 ---
diff --git a/.github/ISSUE_TEMPLATE/cli-bug.md b/.github/ISSUE_TEMPLATE/cli-bug.md
index 31fcb49..2550542 100644
--- a/.github/ISSUE_TEMPLATE/cli-bug.md
+++ b/.github/ISSUE_TEMPLATE/cli-bug.md
@@ -36,4 +36,4 @@ labels: bug, cli
 <!-- What actually happened -->
 
 ### Additional Context
-<!-- Configuration files, profile settings, or any other relevant information -->
+<!-- Any other relevant information. Do not attach files from ~/.iln or any secret key; see docs/support-bundle.md. -->
diff --git a/docs/deployment-secrets.md b/docs/deployment-secrets.md
index 79788e4..21042d6 100644
--- a/docs/deployment-secrets.md
+++ b/docs/deployment-secrets.md
@@ -17,6 +17,8 @@ Deployment secrets fall into two categories:
 
 This separation ensures that a CI compromise cannot leak mainnet credentials.
 
+Neither category belongs in a support request. When reporting a contract incident, attach only the non-secret evidence listed in the [Support Bundle Checklist](support-bundle.md).
+
 ---
 
 ## 2. Testnet Secret Custody
diff --git a/docs/index.md b/docs/index.md
index 1d551f0..3f775ef 100644
--- a/docs/index.md
+++ b/docs/index.md
@@ -84,6 +84,7 @@ The [SCF technical narrative](scf-technical-narrative.md) points here instead of
 | [Integration Partner Onboarding](integration-partner-onboarding.md) | Stable surfaces, upgrade expectations, support path, and mainnet go-live checklist for external integrators. |
 | [Public Audit Findings Summary](audit-findings-summary.md) | Template for publishing audit finding ID, severity, public excerpt, status, and remediation links. |
 | [SCF Grant Milestone Tracker](scf-grant-milestone-tracker.md) | Maps this batch’s issues to SCF-style deliverables via labels (no duplicated status). |
+| [Support Bundle Checklist](support-bundle.md) | Non-secret evidence to attach to a contract incident report, and what never to post. |
 | [Support Channels](support-channels.md) | Where to report bugs, ask questions, and disclose vulnerabilities. |
 | [SCF Technical Narrative](scf-technical-narrative.md) | Protocol overview and hardening summary for Community Fund reviewers. |
 
diff --git a/docs/support-bundle.md b/docs/support-bundle.md
new file mode 100644
index 0000000..4f1aa5a
--- /dev/null
+++ b/docs/support-bundle.md
@@ -0,0 +1,115 @@
+# Support Bundle Checklist
+
+What to attach when you report a contract incident, and what to leave out.
+
+**Attach only what is listed in [§2](#2-checklist).** If something is not on the list, leave it out; a maintainer will ask if it is needed.
+
+---
+
+## 1. Pick the channel first
+
+| Situation | Where it goes |
+|-----------|---------------|
+| Possible vulnerability, funds at risk, or a leaked key | **Not a public issue.** Follow [SECURITY.md](../SECURITY.md) and attach the bundle to the private advisory. |
+| Anything else | A GitHub issue, using the templates in [support-channels.md](support-channels.md#bug-reports). |
+
+If a signer key may have leaked, do not wait to finish the bundle: start [deployment-secrets.md §4](deployment-secrets.md#4-incident-response-secret-compromise) now.
+
+Contract IDs and transaction hashes are public, but a hash links your report to the accounts and invoice in that transaction. If that link is sensitive, say so in the issue and leave the hash out.
+
+---
+
+## 2. Checklist
+
+- [ ] **Network**: `testnet`, `mainnet`, or `local`, and the network passphrase.
+- [ ] **Contract IDs**: the `C...` address of each contract involved, with its name. Copy it from the transaction or the configuration your client used, not from a file in this repository, which may not match what you called.
+- [ ] **Ledger sequence**: the ledger containing the failed transaction. If nothing reached the ledger, give the latest ledger at the time and write "not submitted".
+- [ ] **Time**: when it happened, in UTC.
+- [ ] **Transaction hashes**: the full 64 characters, one per line, marked succeeded or failed.
+- [ ] **Error codes**: the exact text, such as `Error(Contract, #5)`, **and which contract returned it**. Each contract numbers its errors separately, so `#1` alone is ambiguous. See [error-codes.md](error-codes.md).
+- [ ] **Function called**: the name only, such as `fund_invoice`. Describe arguments without their values.
+- [ ] **Versions**: output of `iln --version`, the SDK version, or `git rev-parse HEAD`.
+- [ ] **Sanitized command output**: the failing command and its output, after [§4](#4-sanitize-command-output).
+
+---
+
+## 3. Collect the evidence
+
+These commands only read public data and need no secret key.
+
+```bash
+# Ledger, time and result for one transaction.
+# Mainnet: use https://horizon.stellar.org
+curl -s "https://horizon-testnet.stellar.org/transactions/<TX_HASH>" \
+  | jq '{hash, ledger, created_at, successful}'
+
+# Latest ledger, if the transaction never landed
+curl -s "https://horizon-testnet.stellar.org/ledgers?order=desc&limit=1" \
+  | jq '._embedded.records[0] | {sequence, closed_at}'
+```
+
+Operators can also attach the deployment health check. It defaults to testnet, so set `SOROBAN_RPC_URL` and `HORIZON_URL` when reporting on another network:
+
+```bash
+npx tsx scripts/check-contract-health.ts --pretty > health.txt
+```
+
+Its output includes your RPC URL, which may contain a provider API key. Sanitize it like any other output.
+
+---
+
+## 4. Sanitize command output
+
+Save the output to a file, then filter it:
+
+```bash
+perl -pe '
+  s/\bS[A-Z2-7]{55}\b/[REDACTED_SECRET_KEY]/g;
+  s{(\w+://)(?:[^\s/@"]+@)?([^\s/?#"]+)[^\s"]*}{$1$2/[REDACTED]}g;
+  s/(Bearer\s+)\S+/$1\[REDACTED]/gi;
+  s/(\w*(?:secret|password|private_key|api_?keys?|token|mnemonic)\w*["\x27]?\s*[=:]\s*)(?!["\x27]?C[A-Z2-7]{55}\b)("[^"]*"|\x27[^\x27]*\x27|\S+)/$1\[REDACTED]/gi;
+  s/[\w.+-]+@[\w-]+(?:\.[\w-]+)+/[REDACTED_EMAIL]/g;
+' output.txt > output.sanitized.txt
+```
+
+It removes Stellar secret keys, URL credentials and paths, bearer tokens, common `SECRET=`-style values, and email addresses. It keeps contract IDs, transaction hashes, and error codes.
+
+**The filter is a safety net, not a guarantee.** It cannot recognise seed phrases, names, or invoice text. Read `output.sanitized.txt` in full before you attach it.
+
+---
+
+## 5. Never attach
+
+| Do not attach | Why |
+|---------------|-----|
+| Secret keys (`S...`), seed phrases, wallet PINs, or keystores | Anyone holding them controls the account. |
+| `~/.iln/`, Stellar CLI identity files, or `.env` files | They can hold signer material. |
+| Signed transaction XDR that has not been submitted | Anyone can submit it. Attach the hash instead. |
+| Invoice documents, amounts, due dates, or customer names | Private commercial evidence. Describe the problem without them. |
+| Webhook payloads, webhook signing secrets, or API keys | They can expose personal data or allow forged requests. |
+| Full environment dumps (`env`, `printenv`) or shell history | They often contain several of the above. |
+
+No maintainer needs your secret key, seed phrase, or PIN. Treat any request for one as an attack.
+
+**Already posted something from this list?** Rotate the key or token first. Deleting or editing the post is not enough, because GitHub keeps edit history and sends email copies.
+
+---
+
+## 6. Template
+
+```markdown
+**Network / passphrase:**
+**Contract (name and ID):**
+**Function called:**
+**Ledger sequence:**
+**Time (UTC):**
+**Transaction hashes (succeeded / failed):**
+**Error code and the contract that returned it:**
+**Versions:**
+**What happened, and what you expected:**
+
+- [ ] I ran the output through the sanitizer and read the result in full.
+- [ ] Nothing from the "Never attach" list is included.
+
+**Sanitized output:**
+```
diff --git a/docs/support-channels.md b/docs/support-channels.md
index dc49e19..65c5015 100644
--- a/docs/support-channels.md
+++ b/docs/support-channels.md
@@ -33,6 +33,9 @@ Report bugs by opening a GitHub issue:
 Choose the template that matches the component you are having trouble with. Include
 steps to reproduce, expected behaviour, and actual behaviour.
 
+For a contract incident, follow the [Support Bundle Checklist](support-bundle.md). It lists
+the evidence to attach, how to sanitize command output, and what never to post.
+
 ---
 
 ## Integration Questions
---

<!-- Support: see docs/support-channels.md for live help paths. Do not use public issues for security reports — see SECURITY.md. -->
