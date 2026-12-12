# Reset and purge acceptance (GH-54)

This is an opt-in Windows test for a disposable engine. Use a test host where running a WSL engine is acceptable. A temporary copy of the distro launches the agent under `unshare -n` on each boot so dockerd uses its own network namespace. The test only addresses the unique control and Docker pipes it provisions and cleans up its own `wisp-test-relay-*` registration.

With the matching distro tarball in `WISP_TEST_DISTRO_TARBALL` and the CLI bundle under `dist`, set only `WISP_TEST_RESET=1` among the relay scenario switches. Run `cargo test -p wispd docker_cli_through_the_relay_on_both_transports -- --ignored --nocapture`. The test imports a local marker image and needs no network access. The scenario exits before the large transfer suite.

Both mismatched confirmation phrases must leave the fixture container and volume intact. After reset the daemon must report a running engine with empty container, image and volume lists. A new named volume must be usable. After purge the engine must report NotInstalled and the registration must be gone.

For the separate UI check, open Troubleshoot against a disposable test instance. Check that the warning names the deleted data and the action remains disabled for an empty, partial or incorrect phrase. Cancel and verify no request was issued before confirming a reset on the disposable instance.
