---
name: review-changes
description: Reviews a diff or pull request in sisa-healthz-rs, code and docs alike, against CI's checks, the design rules, the settled decisions and the docs conventions, and reports findings by severity. Use when asked to review, evaluate or check a change, a branch, a PR or a docs page, even if the word "review" isn't used.
---

# Review changes

Review what changed, not the whole crate, unless asked to review the whole repository (below).
Report findings; don't push fixes unless asked.

## Workflow

- [ ] Get the diff: the PR's diff, or `git diff main...HEAD` on a branch.
- [ ] Run the checks in [CONTRIBUTING.md](../../../CONTRIBUTING.md#build-and-check). Note each
      failure with its first error.
- [ ] Check the diff against the
      [rules](../../../docs/architecture.md#rules-that-hold-the-design-together), the
      [decisions](../../../docs/adr/README.md) and the
      [hard rules](../../../AGENTS.md#hard-rules) in AGENTS.md. The ones most often broken:
<!-- own: rules -->
  - a probe or the report never runs a check: they read the poller's latest results;
  - a check shipped for `live` never touches a dependency;
  - a response never carries a result's error, only its description;
  - no new dependency in a library crate.
<!-- end own -->
- [ ] Check what goes with the change: a test for each new behavior, doc comments on new public
      items, the crate's [spec](../../../docs/specs/README.md) when what it does changed, the page
      that lists a data format, a setting or a metric that changed
      ([docs index](../../../docs/README.md)), an [ADR](../../../docs/adr/README.md) for a choice
      that is hard to reverse, and `breaking` on the PR if any of what
      [Public API and breaking changes](../../../CONTRIBUTING.md#public-api-and-breaking-changes)
      lists changed.
- [ ] Check the docs in the diff: doc comments are short and plain with an example where it
      helps, and never link a Markdown file; `docs/` pages use Mermaid for diagrams and tables
      over long lists; every relative link and `#anchor` resolves.
- [ ] Check each commit subject and the PR title against
      [Commit messages](../../../CONTRIBUTING.md#commit-messages): the type matches the change
      (`feat` only for something users can do now, `!` for a breaking change).
- [ ] Look for bugs: a lock held across `.await`, arithmetic on a duration that can overflow, an
      error swallowed without a log, and the patterns past reviews found (below).
- [ ] Look for what only shows at scale or during an outage: a std lock or a long loop on an
      async thread, a second copy of something meant to run once, a queue or buffer with no bound,
      and how many log lines and metric points each call makes while its server is down.
<!-- own: look -->
- [ ] Look for a check that can wait without a bound inside its own code, a status compared the wrong
      way round (`Status` orders from best to worst), a second poller for one registry, and work
      done for each probe request.
<!-- end own -->

## Bugs past reviews found

Each was real and passed CI in one of the sisaio crate repositories. Look for the same shape
anywhere in a change.

- A flag released before a final recheck, with no ordering that makes the other side's writes
  visible. Pair the swaps with `AcqRel` and recheck after releasing.
- A last-owner check (`Arc::strong_count`) made outside the lock that hands out clones.
- A time read before waiting for a lock, then compared with what was written during the wait.
- Callers that wait on a shared operation and take its success for granted. Hand them its error,
  and let them redo it if its owner was cancelled.
- A future dropped halfway (a caller's timeout, a `select!`) that leaves shared state behind: a
  claim, a held lock, an open transaction, a shutdown.
- A watermark that vouches for a run of finished items while an earlier one is still running.
- A batch pulled from a server ahead of the work: its last items time out while they wait, and
  the server hands them to somebody else.
- A log line on a helper another path also calls, or one per failed call, which floods the logs in
  an outage.
- A test against a container that started but wasn't ready yet: wait for the server's own "ready"
  line.
- A test that can't fail: a wait for a value the test never set, or a sleep standing in for proof
  that something happened. Break the code the test guards and watch it fail.

## Whole-repository review

- [ ] Start from `main`'s head and note its commit. Read
      [Architecture](../../../docs/architecture.md) first: the guarantees, the failures and the
      [rules](../../../docs/architecture.md#rules-that-hold-the-design-together). Then each crate.
- [ ] For each invariant below, check a test still guards it: break the code and see it fail.
      An invariant the docs promise with no test is a finding. Name the test in the table once
      it exists.
- [ ] Measure before calling something slow, in alternating rounds of the old and the new code;
      for a change under 5%, compare callgrind instruction counts instead.
- [ ] Write the findings as one document: severity, evidence, and the fix grouped into proposed
      PRs, each needing its own issue.

<!-- own: invariants -->
| Invariant | Test |
| --- | --- |
| One unhealthy check fails its probe; degraded doesn't | `one_unhealthy_check_fails_readiness`, `a_degraded_check_keeps_readiness` |
| `failure(Degraded)` reports an unhealthy check as degraded | `failure_degraded_reports_an_unhealthy_check_as_degraded` |
| A check past its timeout, or one that panics, fails without stopping the others | `a_check_past_its_timeout_fails`, `a_panicking_check_fails_without_stopping_the_others` |
| Before the first run, readiness fails and liveness passes | `before_the_first_run_readiness_fails_and_liveness_passes` |
| Draining fails readiness, never liveness | `draining_fails_readiness_but_not_liveness` |
| Stale results fail both probes | `stale_results_fail_both_probes` |
| Stale results fail the report | `a_stale_report_fails_and_says_why` |
| The probe text follows the Kubernetes API server | `a_passing_probe_says_ok`, `verbose_lists_every_line`, `a_failing_probe_lists_only_its_failures` |
| There is no `/healthz` | `there_is_no_healthz` |
| gRPC `Check` answers as the probes do, and an unknown service is `NOT_FOUND` | `a_failing_ready_check_stops_readiness_not_liveness`, `an_unknown_service_is_not_found` |
<!-- end own -->

## Gotchas

- `cargo +<rust-version> check` can fail where stable passes. Read the exit code, not a piped tail.
<!-- own: gotchas -->
- `Status` derives `Ord` from best to worst, so `max` is the worst status and `min` the best.
- Not bugs, by design: a check that hasn't run yet passes `/livez` and fails `/readyz`; a
  degraded check returns 200; `/health` returns 503 only when a check is unhealthy or its
  results are stale.
<!-- end own -->

## Report

```markdown
**Blocking**
- `crates/core/src/settings.rs:120`: what is wrong. Fix: what would fix it.

**Not blocking**
- `file:line`: what is wrong. Fix: what would fix it.

Checks: all passed, or the failing check and its first error.
```

If nothing blocks, say so in one line instead of the Blocking section.
