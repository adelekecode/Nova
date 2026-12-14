// Runs before the page is drawn, so that it never flashes in the wrong colors.
(() => {
  let choice = null;
  try { choice = localStorage.getItem("nova-theme"); } catch { /* Storage can be blocked. */ }
  const isDark = choice ? choice === "dark" : matchMedia("(prefers-color-scheme: dark)").matches;
  document.documentElement.dataset.theme = isDark ? "dark" : "light";
})();
