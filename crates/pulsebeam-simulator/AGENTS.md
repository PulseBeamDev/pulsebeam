# Deterministic simulation

- Treat seed-dependent failures as reproducible differences. Use [replay identity](../../design/simulation.md#replay-identity) and retain useful regressions in the committed suite.
- Use the simulator's process-wide clock and randomness hooks instead of adding test-only seams. Respect [host isolation](../../design/simulation.md#host-isolation).
- Measure uncached execution before and after workload changes. Virtual time alone does not make a test fast.
