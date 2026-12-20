(() => {
  const status = document.getElementById("status");
  const installer = document.getElementById("installer");
  const cancel = document.getElementById("cancel");
  const fallback = document.getElementById("fallback");
  const retry = document.getElementById("retry");
  const checksum = document.getElementById("checksum");
  const notes = document.getElementById("release");
  const releases = "https://github.com/arellak/Wisp/releases/";
  const controller = new AbortController();
  const timeout = setTimeout(() => {
    controller.abort();
    status.textContent = "The release check timed out. Use the manual download below.";
  }, 8000);
  let timer;

  function stop() {
    clearTimeout(timeout);
    controller.abort();
    clearInterval(timer);
    cancel.hidden = true;
  }

  function requested() {
    stop();
    fallback.hidden = false;
    status.textContent = "Download requested for " + installer.href.split("/").pop() + ".";
    installer.textContent = "Download again";
  }

  function cancelCountdown() {
    stop();
    fallback.hidden = true;
    status.textContent = "Automatic download canceled. You can still download the installer.";
  }

  // A manual download can happen before the latest release lookup returns.
  installer.addEventListener("click", requested);
  retry.addEventListener("click", requested);
  cancel.addEventListener("click", () => {
    cancelCountdown();
    installer.focus();
  });
  window.addEventListener("pagehide", () => {
    if (!controller.signal.aborted) cancelCountdown();
  });

  function startCountdown(release) {
    const version = typeof release.tag_name === "string" && /^v(\d+\.\d+\.\d+)$/.exec(release.tag_name)?.[1];
    const name = "Wisp-" + version + "-x64.msi";
    const uploaded = filename => release.assets.some(asset =>
      asset.name === filename && asset.state === "uploaded" &&
      Number.isSafeInteger(asset.size) && asset.size > 0
    );
    if (!version || release.draft !== false || release.prerelease !== false ||
        !Array.isArray(release.assets) || !uploaded(name) || !uploaded(name + ".sha256")) {
      status.textContent = "No matching x64 installer and checksum in the latest release. Use the manual links below.";
      return;
    }

    // Pin both files to the same tag even if a new release appears during the countdown.
    installer.href = retry.href = releases + "download/" + release.tag_name + "/" + name;
    installer.textContent = "Download Wisp " + version;
    checksum.href = installer.href + ".sha256";
    notes.href = releases + "tag/" + release.tag_name;
    fallback.hidden = false;
    cancel.hidden = false;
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
    timer = setInterval(tick, 1000);
  }

  async function checkRelease() {
    status.textContent = "Checking GitHub for the latest Windows installer…";
    try {
      const response = await fetch("https://api.github.com/repos/arellak/Wisp/releases/latest", {
        credentials: "omit",
        referrerPolicy: "no-referrer",
        signal: controller.signal,
      });
      if (!response.ok) throw new Error("Release check failed");
      const release = await response.json();
      if (!controller.signal.aborted) startCountdown(release);
    } catch {
      if (!controller.signal.aborted) {
        status.textContent = "We couldn’t check the latest release. Use the manual download below.";
      }
    } finally {
      clearTimeout(timeout);
    }
  }

  checkRelease();
})();
