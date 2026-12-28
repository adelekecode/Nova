import assert from "node:assert/strict";
import { test } from "node:test";
import { forgetPayment, LATE, paidAt } from "./paying.ts";

const storeOf = (kept = new Map()) => ({ getItem: (key) => kept.get(key) ?? null, setItem: (key, value) => kept.set(key, value), removeItem: (key) => kept.delete(key) });
const START = 1_798_459_200_000, HOUR = 3_600_000;

test("a payment is remembered on other pages and after loading again, for an hour", () => {
  const store = storeOf();
  assert.equal(paidAt(store, "ada", false, START), undefined);
  assert.equal(paidAt(store, "ada", true, START), START);
  // The time goes on from the first look, so that it is late in the end.
  assert.equal(paidAt(store, "ada", true, START + LATE), START);
  assert.equal(paidAt(store, "ada", false, START + HOUR - 1), START);
  assert.equal(paidAt(store, "bola", false, START + 1), undefined);
  assert.equal(paidAt(store, "ada", false, START + HOUR), undefined);
  assert.equal(paidAt(store, "ada", true, START + 2 * HOUR), START + 2 * HOUR);
});

test("it is forgotten once Pro is there, or when nothing was paid", () => {
  const store = storeOf();
  paidAt(store, "ada", true, START);
  forgetPayment(store, "ada");
  assert.equal(paidAt(store, "ada", false, START + 1), undefined);
});

test("without a place to remember it, the address of the page is enough", () => {
  const fail = () => { throw new Error("it is switched off"); };
  const store = { getItem: fail, setItem: fail, removeItem: fail };
  assert.equal(paidAt(store, "ada", true, START), START);
  assert.equal(paidAt(store, "ada", false, START), undefined);
  forgetPayment(store, "ada");
});
