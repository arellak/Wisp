"""Operation sets chosen before completing the first benchmark pair."""

groups = {
    "Networking": [
        "network/network-create", "network/network-rm",
        "network/network-connect", "network/network-disconnect",
        "network/network-container-create", "network/run-container-network",
        "http/docker-http", "http/four-docker-http",
        "ports/create-published", "ports/port-lookup",
        "communication/network-members", "communication/network-disconnect-force",
    ],
    "Complete lifecycles": [
        "core/run-none", "core/true-none", "core/run-bridge", "core/true-bridge",
        "parallel/parallel-run", "parallel/parallel-bridge",
        "workflow/session-none", "workflow/session-bridge",
        "requests/run-configured-none", "requests/run-configured-http",
        "livecase/session-configured", "livecase/session-published",
    ],
    "Uncached builds": [
        "builds/build-3", "builds/build-3-offline",
        "natural/directory-default", "natural/directory-none",
        "copyfile/copy-ordinary", "ioarchive/directory-build-16m",
        "ioarchive/upload-build-16m",
    ],
}
