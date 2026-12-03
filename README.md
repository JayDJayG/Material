# Material

Boot a local always-on Rust worker with a real Atomik webhook gateway and private broker. The placeholder records one receipt per event, then acknowledges it. No model, account, API key, database server or host port is needed.

## Start and send an event

From `C:\git\Material`, with Docker Desktop running **Linux containers** and `C:\git\Atomik` checked out:

```powershell
docker compose up -d --build --wait
docker compose exec -T gateway /material demo
docker compose logs --tail 5 agent
```

`demo` signs a synthetic GitHub issue, POSTs it to the real gateway and waits for the worker ACK. Expect `"status":"accepted"` and `"dispatch_status":"acknowledged"` with the same `event_id` in the agent log. Pass a delivery ID (`/material demo my-first-issue`) twice to exercise deduplication: the second result is `duplicate`, not a second job.

## Run Supercritical instead

This starts a **separate** environment, `material-sc`, using the actual `worker` from `C:\git\Supercritical`. It can run beside the placeholder without sharing a queue, credentials, data or ports.

```powershell
$sc = '-f', 'compose.yaml', '-f', 'compose.supercritical.yaml'
docker compose @sc up -d --build --wait
$event = docker compose @sc exec -T gateway /material demo | ConvertFrom-Json
docker compose @sc exec -T agent /supercritical show-job $event.event_id
```

Expect a `queued` triage job. This runs **intake**, not inference: it neither starts a dispatcher nor loads `.env`, Pi, Node or Cerebras credentials. The builder uses the local Atomik worker crate instead of fetching Supercritical's private Git dependency. Neither checkout is modified. Set `ATOMIK_PATH` or `SUPERCRITICAL_PATH` to use other checkout locations with Docker.

## Wake Supercritical by opening a real GitHub issue

Use a **quiet test repository** with Issues enabled and permission to manage its webhooks. Create the labels `service:checkout-demo`, `env:poc`, and `sev:1` there if needed. The listener accepts **the first issue opened** in that repository within 30 minutes. Use synthetic issue content: Atomik stores the matching payload locally. This mode runs the real intake, dispatcher and agent factory with Supercritical's Rust model-process test double, not a cloud model.

In PowerShell 7 from `C:\git\Material`, with `gh` signed in, install [GitHub's development forwarder](https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/using-the-github-cli-to-forward-webhooks-for-testing) once: `gh extension install cli/gh-webhook`. If already installed, verify `gh webhook forward --help` lists `--secret`; upgrade the extension if needed.

```powershell
$repo = gh api repos/OWNER/REPO | ConvertFrom-Json  # replace OWNER/REPO
if (-not $repo.id) { throw 'Cannot read test repository' }
$env:MATERIAL_GITHUB_REPO = $repo.full_name
$env:MATERIAL_GITHUB_REPO_ID = [string]$repo.id
$project = 'sc-issue-' + [guid]::NewGuid().ToString('N').Substring(0,8)
$lab = '-p',$project,'-f','compose.yaml','-f','compose.supercritical.yaml','-f','compose.github-test.yaml'
docker compose @lab up -d --build --wait
if ($LASTEXITCODE) { throw 'Test environment did not start' }
$addr = docker compose @lab port gateway 18787
$hook = docker compose @lab exec -T gateway /material github-hook | ConvertFrom-Json
Write-Host "Watch in a second terminal: docker logs --follow ${project}-dispatcher-1"
gh webhook forward --repo $repo.full_name --events issues --url "http://$addr/l/$($hook.listener_id)" --secret $hook.secret
```

Wait for `Forwarding Webhook events from GitHub...`. Leave that terminal running. In your browser, open a **new** issue, select **all three labels before submitting**, and create the issue. Adding labels later does not trigger intake. No public URL is needed: the host-side forwarder preserves GitHub's signature and sends to a loopback-only gateway port. The broker is never published. Keep `$hook.secret` private.

Watch the dispatcher in the second terminal using the printed command; GitHub CLI may not log successful deliveries. When the dispatcher prints `completed`, press **Ctrl+C** in the forwarding terminal. This stops forwarding, not Docker. Verify the actual job there:

```powershell
$listener = docker compose @lab exec -T gateway /material inbox show $hook.listener_id | ConvertFrom-Json
$id = $listener.events[0].event_id
if (-not $id) { throw 'No issue matched the listener' }
docker compose @lab exec -T agent /supercritical show-job $id
docker compose @lab logs --tail 10 dispatcher
```

Pass = `completed` for that event ID, with `assessment.status: insufficient_evidence` and a `next_check`. `accepted` or `acknowledged` alone is not a wake. If still `queued` or `running`, check again in a few seconds. `skipped` includes the intake reason. For another attempt use a fresh project. Finish with `docker compose @lab down -v --rmi local` to remove **only this test** and close the test issue on GitHub.

## Run real triage and post the assessment as a comment

Adds `compose.live.yaml` to the issue test above: the dispatcher runs **real Pi 1.3.0 on Cerebras**, reads the issue from GitHub (read-only) plus Supercritical's **synthetic** checkout telemetry, and relays its assessment through **Atomik's outbox**. Atomik signs and delivers it to Supercritical's `publish-comments` receiver, the only service holding a GitHub write token, which posts one comment on the issue. The comment is labelled advisory and names the synthetic evidence.

Use two [fine-grained tokens](https://github.com/settings/personal-access-tokens/new) limited to the test repository: a **read** token with *Issues: Read-only*, and a **comment** token with *Issues: Read and write*. Enter credentials at the masked prompts below. Docker passes them to the live containers as environment variables; do not share `docker inspect` or expanded `docker compose config` output from that stack.

```powershell
$env:CEREBRAS_API_KEY = Read-Host 'Cerebras API key' -MaskInput
$env:SUPERCRITICAL_GITHUB_READ_TOKEN = Read-Host 'Read token' -MaskInput
$env:SUPERCRITICAL_GITHUB_COMMENT_TOKEN = Read-Host 'Comment token' -MaskInput
```

Then follow the issue steps above with this `$lab` instead:

```powershell
$lab = '-p',$project,'-f','compose.yaml','-f','compose.supercritical.yaml','-f','compose.github-test.yaml','-f','compose.live.yaml'
```

The first build downloads Node and Pi. After opening the issue, watch `docker compose @lab logs --follow dispatcher publisher outbox`. Pass = the job is `completed` with a validated assessment citing evidence IDs, `show-job` reports `comment.status: relayed` (accepted into Atomik's outbox), the publisher logs `"outcome":"posted"` (`already_posted` after a retry), and **one** Supercritical comment appears on the issue. Restarts and redelivery do not post duplicates. Finish with `docker compose @lab down -v --rmi local`, close the issue, and clear the keys: `Remove-Item Env:CEREBRAS_API_KEY, Env:SUPERCRITICAL_GITHUB_READ_TOKEN, Env:SUPERCRITICAL_GITHUB_COMMENT_TOKEN`.

## Develop

- **Change the placeholder:** edit `handle` in `src/agent.rs`, then `docker compose up -d --build --wait`. Keep the event ID as the idempotency key and commit work before ACK; Atomik leases can be delivered again. For Supercritical edits, rebuild with the same `$sc` arguments.
- **Send your own fixture:** `Get-Content -Raw .\issue.json | docker compose exec -T gateway /material send`. Input is a GitHub `issues` payload for `repository.full_name = "local/fixture"`. `send` returns the gateway receipt without waiting; the demo uses repository ID `4242` and labels `service:checkout-demo`, `env:poc`, `sev:1`. Use synthetic inputs: Atomik keeps matched payloads in the local SQLite volume, unencrypted.
- **Inspect Atomik:** `docker compose exec -T gateway /material inbox ls --all`. Use `inbox show <listener-id>` for the event history. Only the gateway and broker can access the registry volume. The worker sees a read-only scoped grant and its own writable data volume.
- **Boot another independent copy:** `docker compose -p experiment up -d --build --wait`. Use `-p experiment` for its subsequent commands. Each project has its own loopback namespace: no ingress from the host or LAN and no runtime Internet access. Use `exec` to inject local test inputs.
- **Stop without losing state:** `docker compose down` (or `docker compose @sc down`). Bring it back with `up -d --wait`. Use `down -v` **only to erase that project's registry, credentials and receipts/jobs**.

The agent waits whenever Docker is running (`restart: unless-stopped`); it does not keep a chat or model session open. The fixture listener is deliberately bounded to 7 days or 100 matches. Once it is spent, let queued work finish and use `down` / `up` without `-v` to issue a fresh binding. A restart does not replace a listener with pending or leased work.

The default stack uses stripped Rust binaries on `scratch`; each service is non-root, has a read-only root filesystem and a 64 MiB limit. The optional live dispatcher includes Node and Pi and has a 512 MiB limit. The first build downloads a Rust toolchain image and crates; those stay in the local build cache, not the running images. A local Linux Docker engine with Compose v2 and BuildKit is the only host dependency for the default lab (run here with Engine 28.4 and Compose 2.39). For native Rust tests with the sibling `Atomik` checkout: `cargo test --locked`.
