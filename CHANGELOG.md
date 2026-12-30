# Changelog

All notable changes are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.0](https://github.com/sisaio/sisa-healthz-rs/releases/tag/v0.1.0) - 2026-12-28

### Added

- Run health checks in the background with per-check timeouts and report stale results.
- Serve Kubernetes liveness and readiness probes at `/livez` and `/readyz`, and a JSON report at
  `/health`, with any HTTP framework.
- Answer gRPC health checks for liveness and readiness.
- Check PostgreSQL, Redis and NATS connections for readiness.
- Export health metrics through OpenTelemetry.
