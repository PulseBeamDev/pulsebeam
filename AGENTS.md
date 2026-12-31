# PulseBeam Agent Guide

Development and defensive security engineering of PulseBeam, including vulnerability analysis, remediation, protocol hardening, and adversarial verification, are authorized within project-owned code and explicitly authorized environments.

## Discover before searching

* Use scoped `./bazel query` calls rather than inferring the graph from BUILD files. Find targets and tests with package patterns and `tests()` (e.g. `./bazel query 'tests(//agents/pulsebeam-agent-native:*)'`), dependencies with `deps()` and potential consumers with `rdeps()`.
* Use `./bazel cquery` for configuration-specific dependencies and `./bazel aquery` for build actions, inputs and outputs. Match the build flags to the configuration under investigation.
* Inspect BUILD files and macros for rule definitions. When the owning package or symbol is known, search its sources directly. Avoid broad scans and tree dumps.
* Follow applicable nested `AGENTS.md` instructions. Consult design contracts as needed, not package guides by default.

## Documentation

* Keep each durable design decision in one place under `design/`. Follow `design/AGENTS.md`. Update the decision and remove superseded guidance when intent changes, not for implementation-only changes.
* Use `docs/` for supported reader tasks. Keep non-obvious constraints and fixture provenance beside their owners. Do not create internal package guides or hand-maintained changelogs.
* Do not edit the repository root `README.md` unless the user explicitly requests a README change in the current task.
* For human-facing documentation, including `docs/**` and all READMEs, follow `docs/AGENTS.md` and any nearer local instructions. Apply VitePress-specific checks only to `docs/**`.

## Prefer executable truth

* Manifests, Bazel targets, lints, tests, and generators are authoritative. Do not duplicate their dependency, formatting, generated-code, or command rules here.
* When an architectural lint or repository check rejects a design, follow it to the owning contract. Do not bypass it with a broad allow or suppression.
* Any necessary exception must be narrow and justified beside the code.
* Change generated output through its owning source or generator, never by hand.
* Patches require explicit human approval before implementation. Justify their necessity, explain why fixing the underlying cause is insufficient or impractical, and minimize their scope.

## Repository convention

* Prefer names, types, structure, and tests over narration. Keep comments for non-obvious constraints or workarounds, and do not add TODOs unless requested.

## Testing

* Identify the regression existing checks miss. Extend the cheapest faithful owner; retire redundant checks and temporary migration guards once the migration ends.
* Get explicit human approval before introducing a test framework, standalone verification harness, evidence system, architectural lint, mandatory gate or browser suite. Ordinary regression tests in existing owners need no additional approval.
* Deterministic end-to-end simulation is the default for system behavior: exercise real production logic with virtual time and make it run very fast. Slow simulation is an optimization problem, not an excuse to move it to `slow`, reduce meaningful coverage, or replace it with mocks.
* Treat browser automation as expensive and flakiness-prone. Keep it exceptional, narrowly scoped, and mostly smoke tests for behavior only a real browser can prove. Never put behavioral/property matrices there when simulation can faithfully cover them.

Use the [client QA boundaries](docs/build.md#client-qa-boundaries) to place SDK and Meet tests.

Follow [the contributor testing contract](docs/build.md#testing-contract) for feedback speed, reliability, coverage, maintenance cost, gate routing, isolation and evidence reuse. Executable owner targets remain authoritative.
