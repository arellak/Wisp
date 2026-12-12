(() => {
  const button = document.querySelector(".theme");
  const theme = document.documentElement.classList;
  const sun = '<circle cx="12" cy="12" r="4"/><path d="M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.5 1.5m11 11L19 19M5 19l1.5-1.5m11-11L19 5"/>';
  const moon = '<path d="M20.5 14.5A9 9 0 0 1 9.5 3.4a9 9 0 1 0 11 11.1Z"/>';

  function displayMode(light) {
    theme.toggle("light", light);
    button.innerHTML = '<svg aria-hidden="true" viewBox="0 0 24 24">' + (light ? moon : sun) + '</svg>';
    button.setAttribute("aria-label", light ? "Switch to dark mode" : "Switch to light mode");
    button.hidden = false;
  }

  let saved;
  // Sandboxed file previews can deny access to browser storage.
  try { saved = localStorage.getItem("wisp-site-theme"); } catch {}
  displayMode(saved === "light");
  button.addEventListener("click", () => {
    const light = !theme.contains("light");
    displayMode(light);
    try { localStorage.setItem("wisp-site-theme", light ? "light" : "dark"); } catch {}
  });
})();
