# Codex Hindsight Bridge

A local Rust delivery worker for [Codex](https://developers.openai.com/codex/hooks/) and [Hindsight](https://hindsight.ai/oss/sdks/integrations/codex). Designed for one user, one trusted local Codex home and one static self-hosted memory bank.

The official coding-agents package still performs recall. Two small wrappers remove successful startup and recall previews while preserving model context and errors. A separate Stop handler registers the rollout path locally. The worker filters new text on the Mac before any retain request.

## What is captured

* Canonical UserMessage text plus assistant commentary and final answers with their original timestamps. Old clients below 0.100 have a fallback for user response items.
* Standalone browser completion directives and hidden automation updates are skipped. A visible standalone notification retains its message. With an accompanying full response, the response takes precedence over the notification preview. The filter strips trailing internal citations and turns recognized question replies into readable question and answer pairs with Russian labels. Unrecognized formats are kept for compatibility.
* Only user and assistant roles are serialized. The reference is stored in the document ID, context and metadata. The worker never sends a system header, tool events, argument objects, results, reasoning items or developer prompts.
* Recognized top-level CLI, exec and desktop rollouts are eligible. Subagents, agent-created threads, marked forks and unknown session sources are skipped. Images and other non-text blocks are skipped. Known memory markup is stripped.
* Text typed by a user or quoted by the assistant is still text. This is not a secret scrubber. Anything intentionally included in conversation text may be retained.

**Scope:** the watcher operates across the entire configured sessions directory, including new local CLI executions, even if a Stop event is missing. Use only where all eligible sessions belong in the same bank. Per-project opt-in, opt-out, routing, custom retain templates, private sessions and multiple users are outside this release's scope. Do not use it when that scope conflicts with your privacy settings. Other MCP writes and third-party imports are separate.

Starting in 0.1.1, each successful hook replaces its own private local marker (last-start.json, last-prompt.json or last-stop.json) in the bridge directory. Check its modification time, session UUID, version and outcome to identify the latest invocation. No conversation text is logged there. An older open chat may still use a previously loaded command. Existing queued payloads and server history are left untouched.

## Requirements

macOS user account, Python 3.11+, Node, an existing working Codex hooks.json installation of @vectorize-io/hindsight-coding-agents, and an HTTPS server supporting asynchronous idempotent append and document text storage. Tested against coding-agents 0.9.1, Codex 0.177.1 and Hindsight API 1.3.2. Only use with a static bank and autoSeed and manageBankConfig disabled. Pin the official package while validating upgrades. Install the Rust stable toolchain for source builds.

## Install on macOS

Close or finish in-flight turns first. Check that existing asynchronous writes have settled. Save your settings. Build from a reviewed checkout or use a verified Apple Silicon release binary with the matching installer.

```sh
cargo build --release --locked
python3 install.py
python3 install.py --confirm --cli /absolute/path/to/codex --token /path/to/protected-token
~/.local/bin/codex-hindsight-bridge doctor
codex-hindsight-bridge audit SESSION_UUID
```

The first installer invocation previews the three commands and exits without installing. The token file must be readable only by its owner. The optional --binary argument selects an existing build. The installer must run as the intended logged-in user. It snapshots settings, installs the binary, copies the credential to the login Keychain, disables the official Codex session writer, changes only the three recognized hook commands, registers their exact hashes from Codex hooks/list in the existing enabled entries, and starts a per-user LaunchAgent. Review those actions before using --confirm. The official package files are untouched. An existing launcher can still depend on its own credential file.

By default only events timestamped at or after cutover are eligible. The optional --resume file is a private JSON object mapping exact absolute rollout paths to inclusive UTC timestamps in the source format. Use only for audited boundaries. This can upload older conversation text. Missing history is never automatically rebuilt. Existing documents keep their IDs and historic content.

## Delivery model

1. Stop writes a durable wake-up event to SQLite and signals a local Unix datagram socket. A recursive filesystem watcher and a two-minute catch-up scan cover missed notifications. A quiet window coalesces file events. A long-running turn may be delivered in several parts.
2. The worker checks file identity and a short trailing fingerprint, skips incomplete final lines, and atomically commits the new offset and filtered batches. It reads the session header again to validate ownership. Initial registration may read a whole historical file. The guard cannot detect every edit earlier than its trailing window.
3. Each job carries a deterministic UUID and a JSONL delta, capped at 100 rows or 64 KiB except for single oversized messages. Only the oldest job per session may advance. A local process lock prevents a second daemon. The client only uses append. There is no replace recovery path.
4. The worker polls operation IDs. Network errors use bounded backoff. Failed, partial and ambiguous operations can block their own session. An expired operation can be reconciled against the exact stored rows. Successful delivery removes queued text and retains a technical receipt for 30 days. The service relies on server idempotency and completion reports. Verify important documents independently.
5. A binding protects the database from accidental bank, endpoint or cutoff changes. After initialization a missing database stops the worker. Never delete state to resolve a delivery error.

## Reliability in 0.1.2

* A session waiting 30 minutes from its first attempt is flagged as stalled. A pending server operation is polled once a minute after this point. The worker leaves its UUID and cursor intact. Other sessions can progress. If the server never resolves the operation, inspect it manually. Pre-upgrade jobs start their timer on first observation.
* New commentary-only batches waiting behind another job may merge for five minutes, within the usual size and row limits. This adds no timer to the first submission. Once the first attempt starts, the payload is frozen. Upgraded jobs, user turns and final answers are excluded from this merge.
* The worker keeps canonical BLAKE3 digests of up to 100 recently confirmed rows per session starting with this version. A changed session becomes eligible for a GET five minutes after confirmation, at most hourly after success. One due document is checked per two-minute scan. Each GET fetches the document (128 MiB response limit). A missing row, duplicate, changed order or intervening extra row fails verification. Failures retry after ten minutes with exponential backoff up to a day. Two failures raise an issue. A successful check clears it. Checks do not run inference or repair history. They cannot detect omissions before enqueue, changes outside the sample, or extra rows beyond the sample boundaries.
* The daemon checks hook commands, connector scripts, bank routing and the official session writer setting during scans. Changes in transcript structure are checked when reading new events. This cannot prove that a running Desktop process loaded or trusted the commands. Inspect local markers and Codex hook settings if in doubt.
* Status includes rolling 24-hour acknowledged rows, JSONL bytes, filtered events, saved requests and queue-to-acknowledgement delay in seconds. Measurements start on upgrade. Persistent errors may also produce a SessionStart warning. Unknown technical events increment the unknown counter. No payload is included in diagnostics.

## Changes in 0.1.3

Unknown message blocks, unsupported assistant phases and missing message timestamps pause ingestion of that rollout before committing the batch. Known images and other non-text inputs are skipped. A successful read clears the transcript issue. Unfamiliar technical events alone do not produce recurring startup warnings. The first scan removes stale schema alerts from 0.1.2.

The worker keeps failed Stop paths for retry after 30 seconds. A missing path, a transcript read failure, an incomplete directory scan and watcher registration failures are reported separately. A failed hook reports its mode until that mode succeeds again. Check the affected file or connector before taking action. No automatic rewrite of the original rollout is performed.

## Warning history in 0.1.4

Run `codex-hindsight-bridge history` for all open incidents and the last 500 recoveries. Status shows the five most recent entries and current issues. Each local SQLite entry records UTC times, a category, an opaque subject (session UUID, hash or fixed component), observation count, the latest diagnostic code and the code at notification time. No prompts, credentials, URLs or raw exception text are recorded in this journal. A dash means no value. History begins at upgrade, including problems still open then.

* A transient issue must recur at least five minutes after its first observation. Delivery errors also need at least five failed attempts. An idle clock or a status check cannot raise a warning.
* Blocked, partial and overlapping writes qualify immediately. Integrity and stalled operations already have confirmation gates (two failed checks and 30 minutes respectively).
* The next successful SessionStart without another warning claims all eligible incidents together across chats. Each episode is claimed once, including across restarts. A simultaneous delivery error and stall share a warning (`covered=1` on a suppressed sibling). Recovery allows a future episode to warn again. The notification time records the hook decision, not receipt by the UI.
* `attention=true` means a qualifying problem is still active, even if already reported. Inspect open issues and session errors for shorter failures. Provider warnings remain visible.

## Operating the bridge

```sh
codex-hindsight-bridge status
codex-hindsight-bridge history
codex-hindsight-bridge doctor
codex-hindsight-bridge audit SESSION_UUID
codex-hindsight-bridge inspect /path/to/rollout.jsonl
codex-hindsight-bridge verify SESSION_UUID
launchctl print gui/$(id -u)/io.github.wbe7.codex-hindsight-bridge
```

Status, stats and queue show the same per-session summary. Inspect is local only. Audit immediately checks the current digest sample using GET and records the outcome locally. Verify performs a GET and prints roles and a canonical BLAKE3 digest. Compare digests for clean new sessions after all jobs settle. Old documents intentionally differ. A queued pending operation is not proof of completed extraction.

State, backups and config.json live in ~/Library/Application Support/codex-hindsight-bridge. Error logs are in ~/Library/Logs/codex-hindsight-bridge. Protect both directories. SQLite temporarily contains plaintext conversation text. Backups may include credentials from the original settings. Keep FileVault enabled and never publish these files. launchd starts the agent at login and restarts it on exit. No listening TCP port is needed in production.

For blocked or overlapping jobs, preserve the database and WAL, inspect the operation and document, and compare the exact last confirmed timestamps. Do not advance the cursor manually or resend a full transcript. CLI diagnostics provide no automatic history repair. For parser errors inspect the local log and file structure. A changed or truncated file requires manual reconciliation.

## Upgrade and rollback

Check upstream changes to rollout fields and hook output on a test bank before upgrading. Run the test suite and verify a clean new conversation. Each release uses its own Keychain service name ending in the Cargo package version. During upgrades, run the new executable with `keychain` from its final path to provision it from the configured protected token file, then run `check-api` before restarting. A locked Keychain or missing permission leaves jobs queued and does not request interactive access during background reads. Remove obsolete credentials in Keychain Access only when rollback is no longer needed. To change the bridge build, drain the queue, stop the LaunchAgent, preserve the state and old executable, replace the executable atomically, check API access and bootstrap the same plist. Re-running the installer on an existing installation checks health only.

To restore the previous three settings files and unload the worker, drain the queue and run `python3 install.py --rollback`. This refuses to overwrite settings changed since installation. In that case merge the protected snapshots manually. The binary, local state and Keychain item remain available for recovery. Restoring the official writer can replay actions or overwrite a document if its cursor is stale. Reconcile cursors before resuming. A failed initial installation can leave staged files and a Keychain entry. Inspect them before retrying.

## Tests

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
python3 tests/acceptance.py
python3 tests/health.py
```

The black-box test uses synthetic data, a temporary state directory and loopback HTTP. It exercises ten appends, 429/500 responses, retries, process restarts, partial lines, missing operation status, failed jobs and truncation. Linux CI covers portable components only. Installation and Keychain integration target macOS.

Upstream discussions: [role filtering](https://github.com/hindsightai/hindsight/issues/7588), [async delivery gaps](https://github.com/hindsightai/hindsight/issues/7589), [quiet notices](https://github.com/hindsightai/hindsight/issues/7530).

MIT license. Independent community project.
