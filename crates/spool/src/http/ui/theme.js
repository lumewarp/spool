// Applies the saved light/dark choice before first paint. Loaded without
// `defer` in <head>; the switch itself is wired in app.js.
"use strict";
(() => {
  try {
    const theme = localStorage.getItem("spool.theme");
    if (theme === "light" || theme === "dark") document.documentElement.dataset.theme = theme;
  } catch {
    /* storage unavailable: follow the system */
  }
})();
