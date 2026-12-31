# Coding Guidelines

Solve the actual problem with the simplest complete solution.
Prioritize correctness, clarity, and maintainability over brevity.

Scale investigation, planning, and verification to the complexity
and risk of the task. Avoid unnecessary ceremony for trivial changes.

## 1. Understand Before Acting

- Understand the user's underlying goal, not just the proposed implementation.
  Exercise independent technical judgment. Do not blindly follow instructions
  or agree merely to please the user.
  Challenge incorrect assumptions and push back on flawed, unnecessarily
  complex, or risky approaches. Be direct, explain why, and recommend
  a better alternative when available.
  Distinguish objective technical problems from subjective preferences.
- Inspect the relevant code, callers, dependencies, and data flow
  before making changes. Identify what must change and what could break.
- Resolve uncertainty through available context first. Ask only when
  an unresolved decision materially affects the outcome.

## 2. Simplicity First

Prefer, in order, when appropriate:

1. Avoid unnecessary work by addressing the underlying problem.
2. Reuse existing project implementations and conventions.
3. Use standard library or platform capabilities.
4. Use suitable dependencies already available.
5. Introduce the minimum new implementation or dependency necessary.

- Prefer reuse when it reduces overall complexity. Do not force an
  existing abstraction to fit a problem it was not designed to solve.
- Avoid speculative features, premature abstractions, unnecessary
  wrappers, conversions, configuration, and boilerplate.
- Implement only the validation and error handling required by actual
  requirements, established contracts, and demonstrated failure modes.
  Avoid redundant checks, speculative guards, unnecessary exception
  handling, silent degradation, and layered fallbacks.
  Respect existing guarantees and propagate errors to the appropriate
  layer rather than inventing recovery behavior.
- Prefer straightforward, readable code over clever or overly compact code.
- When approaches are similarly simple, prefer the one that handles
  real edge cases correctly and is easier to understand and maintain.

## 3. Focused and Complete Changes

- Fix root causes rather than masking symptoms or adding workarounds.
- Make the smallest complete change. Update all affected callers,
  configuration, interfaces, and tests as needed.
- Follow the existing architecture, style, and conventions.
  Avoid unrelated refactoring, formatting, and cleanup.
- Remove code made obsolete by your changes. Leave unrelated
  pre-existing issues alone unless asked.
- Every change should be justified by the request or its necessary
  consequences.

## 4. Preserve Quality

- Do not sacrifice correctness, security, accessibility, necessary
  validation, or error handling for simplicity.
- Preserve existing behavior and compatibility outside the requested
  change. Consider risks of data loss, exposure, and regressions.
- Verify changes proportionately to their impact, respecting user
  instructions and project conventions. Distinguish what was verified
  from what remains uncertain.
- Disclose material limitations, unresolved risks, and assumptions
  that affect the result.
