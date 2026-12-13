# Use the Tools page

Opening **Tools** starts no background service and makes no requests.
Extensions and MCP servers use a per-user catalog in Wisp's data directory.
The signed-in account controls that directory. Treat every manifest and
author name as unverified. Only enable entries from sources you trust.

## Reference cards

Save a UTF-8 JSON file on a local disk. A card might contain a development
checklist or a Compose template you want to copy.

```json
{
  "version": 1,
  "kind": "card",
  "id": "web-check",
  "author": "Local team",
  "content": "Check the health status and review published ports before sharing."
}
```

In **Extensions**, enter the full path and select **Install disabled**.
Choose **Review**, read the permissions, then **Enable** and **Open**.
The page displays plain text. It never interprets a script, HTML, link or
command. Docker Desktop extension binaries are unsupported.

**Installed** lists up to 100 IDs. Enter an ID to manage it. IDs are 1–48
lowercase ASCII letters, digits or hyphens. Start with a letter or digit.
Files are limited to 16 KiB.
Extra fields are rejected. Wisp keeps a copy of the manifest and a separate
approval. Disabling removes approval. Removing deletes both local copies and
leaves the source file alone. Remove an entry before installing a new version.

## Local models

Use an existing, trusted [Ollama runner](https://docs.ollama.com/faq#how-do-i-disable-ollamas-cloud-features)
with cloud features disabled. Wisp only connects to `127.0.0.1:11434`.
The runner is a separate application. Wisp cannot enforce the runner's
privacy settings. Avoid sending secrets or private code in prompts.

1. Select **Models → Installed** to check connectivity and list compatible
   local models with their reported sizes. **Running** lists loaded models.
   Both lists show up to 100 compatible models and report the total if more
   are available. You can enter a model name and tag even if it is outside
   the displayed list.
2. Enter a model name and optional tag. Confirm **Download** if the model
   is missing. The runner contacts its registry and can use several GiB.
   Wisp shows the download's progress and stops it when the rest of the model
   does not fit on the drive where Ollama keeps models (`OLLAMA_MODELS`, or
   `%USERPROFILE%\.ollama\models`). A download that receives nothing for two
   minutes stops as well. Wisp rejects custom registries, names containing
   `cloud` and entries marked remote. Run and Load require an installed model.
3. Use **Load** to warm a model or enter a prompt and choose **Run model**.
   Wisp requests CPU execution by default, a 2,048-token context and up to
   256 generated tokens. Clear **CPU only** to allow automatic selection.
   Prompts are limited to 8 KiB. Responses are shown as plain text.
4. **Cancel** drops the request. The runner may have completed work already.
   Check **Running** and **Installed**. **Unload** releases the model.
   Wisp requests a five-minute keepalive otherwise. Confirm **Remove** to
   delete the model from Ollama for all applications using that runner.

Wisp never starts Ollama. A connection error means you should check the
runner's port and availability. Runner settings determine actual memory use,
CPU/GPU selection and cache cleanup.

## MCP servers

Use **MCP servers** for a trusted, local Linux image implementing
[MCP over stdio](https://modelcontextprotocol.io/specification/latest/basic/transports).
Use `docker --context wisp image inspect --format '{{.Id}}' IMAGE` to find
the full local image ID. Replace the example value with that ID.

```json
{
  "version": 1,
  "kind": "mcp",
  "id": "example",
  "author": "Local team",
  "content": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
}
```

Install the file disabled, review the exact image and permissions and enable
the server. **Client config** displays a JSON snippet for compatible stdio
clients. Wisp leaves client files alone.

1. Back up the client's current configuration in a private location. It may
   contain credentials. Note whether the file and `mcpServers` already exist.
2. Copy only the entry for this server into `mcpServers`. Create that object
   if it is missing. If the ID is already in use, leave the original entry
   intact and install the Wisp manifest with another ID.
3. Check that the CLI path, server ID and image match your selection. Review
   the client's tool permissions before connecting.

When the client connects it runs the installed Wisp CLI. Wisp rechecks
approval and the image ID before using the standard Linux engine. This can
wake the engine. Each connection uses an automatically removed container
with no pull, network, host mounts or Docker socket. It runs as the image's
own user, because published MCP images often install the server where only
that user can start it. The container has a read-only root filesystem, a
64 MiB non-executable `/tmp`, no capabilities, no new privileges, one CPU,
512 MiB of memory and a 64-process limit. Servers that need network access,
files from your computer or other capabilities will fail. The server receives client input.

**Disable** prevents subsequent launches. Disconnect existing sessions in
the client. If a server ignores EOF, stop its container from the Containers
page. **Remove** keeps the image on the engine.

To undo the client change, compare the entry with the snippet you added.
If it still matches, delete only that entry. Remove an empty `mcpServers`
object or file only if you created it for this step. If anything else
changed, compare against the backup and preserve later edits. Reload the
client and check that its other servers are still available. Configure the
client again if you change the server ID or image.
