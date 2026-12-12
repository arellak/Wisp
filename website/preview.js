(() => {
  // Two ribbons following the curve of the Wisp mark.
  const wave = document.querySelector(".waves");
  const svg = (tag) => document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const layer of [0, 1]) {
    const group = svg("g");
    group.setAttribute("stroke", "url(#wave-ink)");
    group.setAttribute("fill", "none");
    wave.append(group);
    for (let i = 0; i < 38; i++) {
      const t = i / 37;
      const path = svg("path");
      const y = layer ? 550 - 280 * t : 90 + 280 * t;
      const bend = layer ? -105 : 115;
      path.setAttribute("d", `M-10 ${y} C190 ${y + bend} 180 ${355 + t * 80} 455 ${405 + t * 40}
        S1050 620 1235 ${385 + t * 26} S1480 ${y + bend + 36} 1610 ${y - 30}`);
      path.setAttribute("opacity", layer ? .11 + .24 * t : .12 + .5 * t);
      group.append(path);
    }
  }

  const preview = document.querySelector("#preview");
  const content = preview.querySelector(".preview-content");
  const nav = preview.querySelector("nav");
  // Paths from crates/wisp-gui/ui/components/icon.slint.
  const paths = {
    dashboard: "M3 3h7v9H3z M14 3h7v5h-7z M14 12h7v9h-7z M3 16h7v5H3z",
    containers: "M21 8 12 3 3 8v8l9 5 9-5z M3 8l9 5 9-5 M12 13v8",
    compose: "M12 2 2 7l10 5 10-5z M2 12l10 5 10-5 M2 17l10 5 10-5",
    images: "M4 4h16v16H4z M4 15l5-5 4 4 3-3 4 4 M15.5 7.5h.01",
    volumes: "M4 6c0-1.7 3.6-3 8-3s8 1.3 8 3-3.6 3-8 3-8-1.3-8-3z M4 6v12c0 1.7 3.6 3 8 3s8-1.3 8-3V6 M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3",
    networks: "M6 9a3 3 0 1 1 0 6a3 3 0 1 1 0-6z M18 3a3 3 0 1 1 0 6a3 3 0 1 1 0-6z M18 15a3 3 0 1 1 0 6a3 3 0 1 1 0-6z M8.6 10.5l6.8-4 M8.6 13.5l6.8 4",
    settings: "M4 6h10 M18 6h2 M4 12h4 M12 12h8 M4 18h12 M16 4v4 M10 10v4 M18 16v4",
    troubleshoot: "M12 3a9 9 0 1 1 0 18a9 9 0 1 1 0-18z M12 8a4 4 0 1 1 0 8a4 4 0 1 1 0-8z M5.6 5.6l3.6 3.6 M14.8 14.8l3.6 3.6 M18.4 5.6l-3.6 3.6 M9.2 14.8l-3.6 3.6",
    play: "M7 4l13 8-13 8z",
    stop: "M6 6h12v12H6z",
    refresh: "M20 12a8 8 0 1 1-2.3-5.7 M20 4v5h-5",
    cpu: "M5 5h14v14H5z M9 9h6v6H9z M9 2v3m6-3v3M9 19v3m6-3v3M2 9h3m-3 6h3m14-6h3m-3 6h3",
    memory: "M2 5h20v12H2zM5 9v4m4-4v4m6-4v4m4-4v4M5 17v2m5-2v2m4-2v2m5-2v2",
    disk: "M3 13 6 5h12l3 8v6H3z M3 13h18M6 16h1M10 16h1",
  };
  const icon = (name) =>
    `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="${paths[name]}"/></svg>`;

  const pages = ["Dashboard", "Containers", "Compose", "Images", "Builds", "Volumes", "Networks", "Settings", "Troubleshoot"];
  const rows = [
    { name: "shop-web-1", image: "nginx:alpine", port: "8080:80", running: true },
    { name: "shop-db-1", image: "postgres:16", port: "5432:5432", running: true },
    { name: "cache", image: "redis:7", port: "6379:6379", running: true },
    { name: "metrics", image: "prom/prometheus", port: "9090:9090", running: false },
  ];
  let page = "Dashboard";
  let running = true;
  nav.innerHTML = pages.map(name =>
    `<button data-page="${name}" title="${name}" aria-label="${name}">${icon(name === "Builds" ? "compose" : name.toLowerCase())}<span>${name}</span></button>`
  ).join("");

  function graph(id, title, label, value, unit, points) {
    const line = points.map((point, i) => `${i * 6},${50 - point}`).join(" ");
    return `<div class="metric ${id}">
      <div>${icon(id)}${title}</div>
      <strong>${value}</strong> <small>${unit}</small>
      <svg viewBox="0 0 ${(points.length - 1) * 6} 50" preserveAspectRatio="none" aria-hidden="true">
        <defs><linearGradient id="${id}" x2="0" y2="100%">
          <stop stop-color="currentColor" stop-opacity=".42"/><stop offset="1" stop-color="currentColor" stop-opacity=".025"/>
        </linearGradient></defs>
        <polygon points="0,50 ${line} ${(points.length - 1) * 6},50" fill="url(#${id})"/>
        <polyline points="${line}" stroke="currentColor" stroke-width="1.7" fill="none" stroke-linejoin="round" vector-effect="non-scaling-stroke"/>
      </svg><span class="sr">${label}</span>
    </div>`;
  }

  function metrics() {
    const count = rows.filter(row => row.running).length;
    return `<div class="metrics">
      ${graph("cpu", "CPU usage", "of 4 cores", (0.6 + count * 2.6).toFixed(1), "%",
        [7,11,8,7,10,8,10,22,14,12,16,10,11,9,10,14,10,31,37,14,17,12,14,10,15,12,14,20,19,23,14,13,9,10,14,15,9,12,10,14,13,14])}
      ${graph("memory", "Memory", "", 256 + count * 76, "MB",
        [7,6,6,9,8,11,12,11,14,12,13,15,16,15,25,24,23,25,25,25,26,24,23,24,23,24,28,30,31,32,31,30,32,29,30,29,31,34,32,34,33,33])}
      ${graph("disk", "Disk usage", "", "2.6", "GB",
        [9,9,10,11,11,11,11,12,13,14,15,15,15,15,16,16,17,17,17,17,17,17,17,17,19,21,24,25,25,25,25,25,25,25,26,27,27,27,28,28,28,28])}
    </div>`;
  }

  function containers() {
    const count = rows.filter(row => row.running).length;
    return `<div class="objects">
      <div class="objects-head">Containers <span>${count} running</span></div>
      <table>
        <thead><tr><th>Name</th><th>Status</th><th>Image</th><th>Ports</th><th><span class="sr">Action</span></th></tr></thead>
        <tbody>${rows.map((row, i) => {
          const action = (row.running ? "Stop " : "Start ") + row.name;
          return `<tr>
            <td>${icon("containers")}${row.name}</td>
            <td>${status(row.running)}</td><td>${row.image}</td><td>${row.port}</td>
            <td><button data-row="${i}" aria-label="${action}" title="${action}">${icon(row.running ? "stop" : "play")}</button></td>
          </tr>`;
        }).join("")}</tbody>
      </table>
    </div>`;
  }

  function status(up) {
    return `<span class="status ${up ? "up" : ""}">${up ? "Running" : "Stopped"}</span>`;
  }

  function resources() {
    const data = {
      Compose: [["shop", `${rows.slice(0, 2).filter(r => r.running).length} / 2 running`]],
      Images: rows.map(row => [row.image, row.running ? "In use" : "Local"]),
      Builds: [["shop-web", "Completed · 28 s"], ["metrics", "Completed · 12 s"]],
      Volumes: [["shop_data", "local · 72 MB"], ["cache_data", "local · 8 MB"]],
      Networks: [["shop_default", "bridge"], ["bridge", "bridge"], ["host", "host"], ["none", "null"]],
      Settings: [["Idle timeout", "5 min"], ["Start at login", "Off"], ["Memory limit", "4 GiB"]],
      Troubleshoot: [["WSL 2", "OK"], ["Docker context", "wisp"], ["Engine", running ? "Ready" : "Stopped"]],
    };
    const guide = { Settings: "config", Troubleshoot: "help" }[page] || "desktop";
    return `<dl>${data[page].map(([key, value]) => `<div><dt>${key}</dt><dd>${value}</dd></div>`).join("")}</dl>
      <a href="docs.html#${guide}">Read the guide →</a>`;
  }

  function render(focus) {
    for (const link of nav.children) {
      link.setAttribute("aria-pressed", link.dataset.page === page);
    }
    const show = running || page === "Settings" || page === "Troubleshoot";
    const view = () => {
      if (!show) return '<p class="stopped">Start the engine to see your resources.</p>';
      if (page === "Dashboard") return metrics() + containers();
      if (page === "Containers") return containers();
      return resources();
    };
    content.innerHTML = `
      <div class="app-heading">
        <h2>${page}</h2>
        <div class="engine-state">Engine ${status(running)}</div>
        <button data-engine aria-label="${running ? "Stop" : "Start"} engine">
          ${icon(running ? "stop" : "play")}${running ? "Stop" : "Start"}
        </button>
      </div>
      ${view()}`;
    if (focus) content.querySelector(focus).focus({ preventScroll: true });
  }

  preview.addEventListener("click", event => {
    const control = event.target.closest("button");
    if (!control) return;
    let message;
    if (control.hasAttribute("data-engine")) {
      running = !running;
      render("[data-engine]");
      message = running ? "Engine started" : "Engine stopped";
    } else if (control.hasAttribute("data-row")) {
      const row = rows[control.dataset.row];
      row.running = !row.running;
      render(`[data-row="${control.dataset.row}"]`);
      message = row.name + (row.running ? " started" : " stopped");
    } else {
      page = control.dataset.page;
      render();
      message = page;
    }
    preview.querySelector('[role="status"]').textContent = message + " in preview";
  });

  render();
  preview.hidden = false;
})();
