# Work with Buildx

Open **Builds → Builder** and enter an existing name from `docker buildx ls`.
**Use builder** selects it in Wisp for this session. **Inspect** shows details
of the selected builder. **Start** asks Buildx to bootstrap a named builder and
may download its image. Choose a trusted builder. Its endpoint can be remote.

History, logs, trace export, cache usage and pruning follow the selection.
Confirm the builder name before pruning. Only the default Wisp builder requests
a Wisp disk trim. Wisp leaves your global Buildx selection unchanged.

Select a record and choose **Export trace**. Enter a new absolute file path.
Treat traces as private because they may include build details. Wisp accepts
up to 4 MiB and refuses to replace an existing file.

**Open file** reads Jaeger trace JSON or Buildx history JSON lines locally.
To save up to 100 history entries from a CI environment, redirect the output
of `docker buildx history ls --format json --no-trunc` into a UTF-8 file.
Wisp shows the imported summary without adding those records to the active
builder. Docker Desktop's binary build bundles are unsupported.
