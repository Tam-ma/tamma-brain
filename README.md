# Tamma Brain (`Tam-ma/tamma-brain`)

High-throughput, horizontally stateless Cloud Workflow Brain powering both **Tamma SaaS** (`Tam-ma/tamma`) and **Tamma Desktop** (`Tam-ma/tamma-desktop`).

## Architecture Principles

- **Split-Brain IP Protection:** The workflow catalog, stage graphs, branching/repair loops, scoring rubrics, and Orc playbooks live server-side. Clients receive **one compiled, task-specific ephemeral step directive at a time** — never raw reusable templates or full workflow graphs.
- **Horizontally Stateless & Sub-15ms Hot Path:** Ed25519/HMAC-signed `run_token`s carry compact stage cursor + seat/device binding with zero sticky sessions. Deterministic transitions and brief compilation execute in memory without heavy DB round-trips; audit telemetry and idempotency records flush asynchronously.
- **Authenticated & Abuse-Resistant:** Per-seat OAuth/JWT + device-bound Ed25519 DPoP proof, O(1) sliding-window token-bucket rate & anomaly limits, stateful step-receipt validation, and per-seat invisible directive watermarking.
- **Pluggable Playbook Packs:** Ships with a clean reference pack for open development/testing and loads external signed production packs via `TAMMA_BRAIN_PACK_DIR` (ready to flip private once 100% complete).
