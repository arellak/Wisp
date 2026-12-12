(() => {
  const panel = document.querySelector(".contents");
  const input = panel.querySelector("input");
  const button = panel.querySelector("button");
  const topics = document.getElementById("topics");
  const mobile = matchMedia("(max-width: 860px)");
  const index = [...topics.querySelectorAll("a")].map(link => {
    const section = document.getElementById(link.hash.slice(1));
    return { link, section, text: (link.textContent + " " + section.textContent).toLowerCase() };
  });

  function expand(open) {
    topics.hidden = !open;
    button.setAttribute("aria-expanded", String(open));
    button.textContent = open ? "Close" : "Topics";
  }

  function layout() {
    button.hidden = !mobile.matches;
    expand(!mobile.matches);
  }

  function search() {
    const tokens = input.value.toLowerCase().trim().split(/\s+/);
    let count = 0;
    for (const { link, text } of index) {
      link.hidden = !tokens.every(word => text.includes(word));
      if (!link.hidden) count++;
    }
    for (const group of topics.querySelectorAll("div")) {
      group.hidden = !group.querySelector("a:not([hidden])");
    }
    topics.querySelector(".search-hint").textContent = count ? "" : "No topics found. Try a shorter search.";
    panel.scrollTop = 0;
    expand(true);
  }

  input.hidden = false;
  layout();
  mobile.addEventListener("change", layout);
  input.addEventListener("input", search);
  input.addEventListener("focus", () => expand(true));
  input.addEventListener("keydown", event => {
    if (event.key === "Enter") topics.querySelector("a:not([hidden])")?.click();
  });
  button.addEventListener("click", () => expand(topics.hidden));
  panel.addEventListener("keydown", event => {
    if (event.key === "Escape") {
      input.value = "";
      search();
      if (mobile.matches) {
        expand(false);
        button.focus();
      }
    }
  });
  topics.addEventListener("click", event => {
    if (event.target.closest("a") && mobile.matches) {
      expand(false);
      input.blur();
    }
  });

  let active;
  function markActive() {
    let current = index[0];
    for (const item of index) {
      if (item.section.getBoundingClientRect().top <= 130) current = item;
    }
    if (window.innerHeight + scrollY >= document.documentElement.scrollHeight - 2) {
      current = index[index.length - 1];
    }
    if (active !== current) {
      active?.link.removeAttribute("aria-current");
      current.link.setAttribute("aria-current", "location");
      active = current;
    }
  }
  window.addEventListener("scroll", markActive, { passive: true });
  markActive();

  if (!navigator.clipboard?.writeText) return;
  for (const pre of document.querySelectorAll("pre")) {
    const block = document.createElement("div");
    block.className = "snippet";
    const copy = document.createElement("button");
    copy.type = "button";
    copy.textContent = "Copy";
    copy.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(pre.textContent);
        copy.textContent = "Copied";
      } catch {
        const range = document.createRange();
        range.selectNodeContents(pre);
        const selection = window.getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
        copy.textContent = "Selected";
      }
      setTimeout(() => { copy.textContent = "Copy"; }, 1800);
    });
    pre.before(block);
    block.append(pre, copy);
  }
})();
