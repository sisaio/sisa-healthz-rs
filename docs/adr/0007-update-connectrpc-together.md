# ADR-0007: Update connectrpc and connectrpc-health together

- Status: **Proposed**
- Date: 2026-12-27
- Deciders: Pending maintainer review

## Context

On 2026-12-27 we built the separate updates in
[PR 42](https://github.com/sisaio/sisa-health-checks-rs/pull/42) and
[PR 43](https://github.com/sisaio/sisa-health-checks-rs/pull/43). Each resolves both connectrpc
0.9 and 0.10. The checker and the health service then disagree on the types of `ConnectError`
and `Router`, so the gRPC crate fails to compile.

## Decision

Upgrade connectrpc and connectrpc-health to 0.10 together. Group their Dependabot updates and
check that the health service uses the same connectrpc version as the router we return.

## Consequences

Applications merging the health routes must also move their router to connectrpc 0.10.
The health protocol stays the same. A grouped update can still fail if only one crate has
published a compatible release.

## Alternatives considered

- Merge one upgrade first. Neither order builds on its own.
- Keep both crates on 0.9. That works for existing users but leaves applications using 0.10
  unable to merge the health routes.
