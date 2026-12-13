(() => {
  const status = document.getElementById("status");
  const installer = document.getElementById("installer");
  const cancel = document.getElementById("cancel");
  const fallback = document.getElementById("fallback");
  const retry = document.getElementById("retry");
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 8000);

  function startCountdown(name) {
    // Use only the expected Wisp filename on the project's own GitHub release.
    installer.href = retry.href = "https://github.com/arellak/Wisp/releases/latest/download/" + name;
    installer.textContent = "Download now";
    fallback.hidden = false;
    cancel.hidden = false;

    function stopCountdown() {
      clearInterval(timer);
      cancel.hidden = true;
    }

    function requested() {
      stopCountdown();
      fallback.hidden = false;
      status.textContent = "Download requested for " + name + ".";
      installer.textContent = "Download again";
    }
    installer.addEventListener("click", requested);
    retry.addEventListener("click", requested);
    function cancelCountdown() {
      stopCountdown();
      status.textContent = "Automatic download canceled. You can still download " + name + ".";
      fallback.hidden = true;
    }
    cancel.addEventListener("click", () => {
      cancelCountdown();
      installer.focus();
    });
    window.addEventListener("pagehide", () => {
      if (!cancel.hidden) cancelCountdown();
    });

    let remaining = 3;
    function tick() {
      if (remaining === 0) {
        installer.click();
        return;
      }
      status.textContent = "Your download starts in " + remaining + (remaining === 1 ? " second." : " seconds.");
      remaining--;
    }
    tick();
    const timer = setInterval(tick, 1000);
  }

  async function checkRelease() {
    status.textContent = "Checking GitHub for the latest Windows installer…";
    try {
      const response = await fetch("https://api.github.com/repos/arellak/Wisp/releases/latest", {
        credentials: "omit",
        referrerPolicy: "no-referrer",
        signal: controller.signal,
      });
      if (response.status === 404) {
        status.textContent = "No public release is available yet. You can build Wisp from source.";
        installer.href = "docs.html#start";
        installer.textContent = "Build from source";
        document.getElementById("source-link").hidden = true;
        return;
      }
      if (!response.ok) throw new Error("Release check failed");
      const release = await response.json();
      const msi = release.assets.find(asset =>
        asset.state === "uploaded" && /^Wisp-\d+\.\d+\.\d+-x64\.msi$/i.test(asset.name)
      );
      if (!msi || release.draft || release.prerelease) {
        status.textContent = "The latest release has no Windows x64 installer. Check the release notes for details.";
        return;
      }
      if (!controller.signal.aborted) startCountdown(msi.name);
    } catch {
      status.textContent = "We couldn’t check for an installer. Choose the Windows x64 MSI on GitHub if available.";
    } finally {
      clearTimeout(timeout);
    }
  }

  window.addEventListener("pagehide", () => controller.abort());
  checkRelease();
})();
