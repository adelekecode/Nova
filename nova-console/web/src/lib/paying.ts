// Whether somebody just paid for Pro. Bachs tells the server about it a moment later, sometimes only after a minute, and
// until then the plan is still Free. Nobody should be asked to pay again meanwhile, also not after a look at another page.

/** After this, the page says that it takes longer than usual. */
export const LATE = 2 * 60_000;
/** After this, the payment isn't waited for any more. */
const KEPT = 60 * 60_000;

type Store = Pick<Storage, "getItem" | "setItem" | "removeItem">;
/** For all tabs. A browser can refuse even to look there, so this only looks when it is asked. */
export const everyTab: Store = {
  getItem: (key) => localStorage.getItem(key),
  setItem: (key, value) => localStorage.setItem(key, value),
  removeItem: (key) => localStorage.removeItem(key),
};
const keyOf = (user: string) => `nova-paid-at-${user}`;

/** When this person came back from paying, if that isn't long ago. `hasPaid` is whether Bachs just sent them here. */
export function paidAt(store: Store, user: string, hasPaid: boolean, now = Date.now()): number | undefined {
  try {
    const before = Number(store.getItem(keyOf(user)));
    if (before > now - KEPT && before <= now) return before;
    if (hasPaid) store.setItem(keyOf(user), String(now));
    else store.removeItem(keyOf(user));
  } catch { /* Then only the address of the page says it. */ }
  return hasPaid ? now : undefined;
}

export function forgetPayment(store: Store, user: string) {
  try { store.removeItem(keyOf(user)); } catch { /* Then there was nothing. */ }
}
