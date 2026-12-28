# Changelog

## [Unreleased]

## [0.1.0]

### Added

- Run health checks in the background with per-check timeouts and report stale results.
- Serve Kubernetes liveness and readiness probes at `/livez` and `/readyz`, and a JSON report at
  `/health`, with any HTTP framework.
- Answer gRPC health checks for liveness and readiness.
- Check PostgreSQL, Redis and NATS connections for readiness.
- Export health metrics through OpenTelemetry.
