import test from "node:test";
import assert from "node:assert/strict";
import { questionChoices } from "./channels/shared/question-choices.mjs";

test("explicit choices preserve order and the author's recommendation", () => {
  assert.deepEqual(questionChoices("Which? 1. JSON 2. CSV (recommended)"), [
    { label: "1", answer: "JSON", recommended: false },
    { label: "2", answer: "CSV", recommended: true },
  ]);
  assert.equal(questionChoices("Which? A) Yes B) No C) Later").length, 3);
});

test("open, ambiguous, truncated or addressed choices keep normal reply", () => {
  for (const text of [
    "A) One B) C) Three", "A) One B) Two C)", "1. One 2. 3. Three", "1. One 2. Two 3.",
    "How far?", "A) One", "A) One C) Three", "A) One B) One", "A) One B) Two C) Three D) Four",
    "A) One B) Two…", "A) One B) Two...", "A) One B) @someone", "A) One B) nostr:someone", "A) One B) /clear",
    "A) One (recommended) B) Two (recommended)", "x".repeat(267) + " A) One B) Two",
  ]) assert.deepEqual(questionChoices(text), []);
});
