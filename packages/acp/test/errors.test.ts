import assert from "node:assert/strict";
import { test } from "node:test";
import { classifyTerminal } from "../adapter/src/errors.js";

type Classified = { data: { errorKind: string; providerMessage?: string } };
const classify = (errorMessage: string) =>
  classifyTerminal({ stopReason: "error", errorMessage }) as unknown as Classified;

test("region and permission 403s are provider errors, not authentication", () => {
  assert.equal(
    classify('opencode-go API error (403): {"type":"RegionError","message":"This model is not available in your country"}').data.errorKind,
    "provider_error",
  );
  assert.equal(classify("API error (403): permission denied").data.errorKind, "provider_error");
});

test("credential signals stay authentication errors", () => {
  assert.equal(classify("API error (401): unauthorized").data.errorKind, "auth_error");
  assert.equal(
    classify("API error (403): API key not valid. Please pass a valid API key.").data.errorKind,
    "auth_error",
  );
  assert.equal(classify("no api key found for opencode-go").data.errorKind, "auth_error");
});

test("rate limit and billing keep their kinds", () => {
  assert.equal(classify("API error (429): rate limit reached").data.errorKind, "rate_limit");
  assert.equal(classify("insufficient credits").data.errorKind, "billing_error");
});

test("provider message survives classification for the UI", () => {
  const raw = 'opencode-go API error (403): {"type":"RegionError"}';
  assert.equal(classify(raw).data.providerMessage, raw);
  assert.equal(classify("API error (401): unauthorized").data.providerMessage, "API error (401): unauthorized");
});
