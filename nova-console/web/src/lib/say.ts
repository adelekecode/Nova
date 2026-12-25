let waiting: { text: string; after: number }[] = [];

/**
 * Has a screen reader say what somebody can only see otherwise, such as that something is saved. It waits a moment, so
 * that a dialog that closes with the same step is gone: while one is open, nothing outside it is read. Whoever stood on
 * something that is gone now stands on the page again and not nowhere.
 */
export function say(text: string) {
  waiting.push({ text, after: performance.now() + 100 });
  setTimeout(() => {
    const said = waiting.filter(({ after }) => after <= performance.now() + 1);
    waiting = waiting.filter((one) => !said.includes(one));
    const home = [...document.querySelectorAll<HTMLElement>("dialog:modal")].at(-1) ?? document.body;
    let region = home.querySelector<HTMLElement>(":scope > [data-said]");
    if (!region) {
      region = document.createElement("div");
      region.dataset.said = "";
      region.className = "sr-only";
      region.setAttribute("role", "status");
      region.setAttribute("aria-atomic", "false");
      home.append(region);
    }
    if (document.activeElement === document.body) document.querySelector("main")?.focus({ preventScroll: true });
    // Only what is added to a region that is there already is read.
    setTimeout(() => {
      for (const { text } of said) {
        const line = document.createElement("p");
        line.textContent = text;
        region.append(line);
        setTimeout(() => line.remove(), 8000);
      }
    }, 100);
  }, 100);
}
