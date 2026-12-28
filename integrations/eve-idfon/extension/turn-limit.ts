import { createMaxStepsHarness } from "eve/experimental/harness";

/**
 * The most model calls one turn may make. Eve has had no limit of its own
 * since 1.26, so a model that keeps calling tools would go on, and spend, until
 * someone stopped it.
 */
export const MAX_TURN_STEPS = 50;

/**
 * Every agent mounts this (`experimental.harness` in agent.ts); it sits on top
 * of Eve's default harness and replaces none of it. A turn still calling tools
 * after its last allowed step fails with `TURN_STEP_LIMIT`, which the channel
 * reports as `turn.failed`; the session takes the next message.
 *
 * `eve/experimental/harness` may change in any release. test/turn-limit.test.ts
 * runs a looping agent into the limit: keep it passing on every Eve upgrade.
 */
export const turnLimit = createMaxStepsHarness(MAX_TURN_STEPS, { onExceed: "fail" });
