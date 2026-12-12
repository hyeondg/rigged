# Rigged local protocol v1

The sidecar command is `rigged serve --db <absolute SQLite file> --root <project root>`.
stdin/stdout are UTF-8 JSON lines; stderr is diagnostics. Each frame is limited to
8 MiB. Client requests have `{"v":1,"id":"request-id","method":"...","params":{}}`.
Responses have `{"v":1,"id":"...","result":...}` or
`{"v":1,"id":"...","error":{"code":"...","message":"..."}}`.
Notifications have `{"v":1,"event":"...","data":...}`. The frontend must frame
partial reads, schedule UI work, and fail pending requests on sidecar exit.
Request IDs are deduplicated within one connection. The client never retries an
uncertain mutation automatically after reconnect; it resumes durable state.
Proposal and completion admission also checks encoded JSON size, with envelope
headroom. An oversized result fails its run without terminating the sidecar.

## Shared values

`BufferLease = {editor_id:string, bufnr:integer, generation:string, changedtick:string}`.
The two counters use decimal strings. `generation` is an attachment epoch.
`Snapshot = {id,session_id,path,lines,content_hash,endofline,fileformat,lease}`.
`path` is normalized relative to the service root. `lines` is a nonempty list of
UTF-8 lines with no LF or NUL characters. SHA-256 hashes `lines.join("\n")` as UTF-8,
without an implicit final newline. Final newline and fileformat are separate
preconditions. MVP supports UTF-8, unix/dos line endings and regular named files.
Symlinks, binary buffers, non-UTF-8 encodings, unnamed and special buffers are
rejected. Files are captured on demand, not as continuous keystroke history.

`Session = {id,title,root,created_at}`.
`Run = {id,session_id,snapshot_id,prompt,provider,model,status,generation,answer}`;
`generation` is a decimal string. `Proposal = {id,session_id,run_id,run_generation,
base:Snapshot,replacement_lines,reason,status,apply_token}`. Nullable fields use null.
`Event = {sequence,id,session_id,run_id,kind,payload,created_at}`; sequence is a decimal
string for reconnect/display, not causal order. Parent event identities are stored
separately. A model request identifies its actual snapshot, prompt and prior messages.

## Requests

| Method | Params | Result |
| --- | --- | --- |
| `hello` | `{}` | `{name:"rigged",protocol_version:1,version,root}` |
| `session.open` | `{title?:string}` | Session |
| `session.list` | `{}` | `{sessions:[Session]}` |
| `session.resume` | `{session_id}` | `{session:Session,events:[Event],proposals:[Proposal]}` |
| `buffer.capture` | `{session_id,path,lines,endofline,fileformat,lease}` | Snapshot |
| `run.start` | `{session_id,snapshot_id,prompt,provider?:"openai"|"mock",model?:string,mock_replacement_lines?:[string],mock_delay_ms?:integer}` | Run; execution continues asynchronously |
| `run.cancel` | `{run_id}` | Run, with incremented generation and durable cancellation |
| `proposal.get` | `{proposal_id}` | Proposal |
| `proposal.prepare` | `{proposal_id}` | Proposal, with persisted `applying` state and fresh apply_token |
| `proposal.record` | `{proposal_id,apply_token,status:"applied"|"stale"|"failed"|"unknown",observed_hash?:string,detail?:string}` | Proposal |
| `proposal.reject` | `{proposal_id}` | Proposal |
| `memory.search` | `{query,limit?:integer}` | `{events:[Event]}` using project-scoped FTS |

`session.resume` returns a bounded recent view (at most 200 events and 16 proposals,
subject to a byte budget), with `events_truncated` and `proposals_truncated` flags.
Very large event payloads are summarized in that view. Original records remain in
SQLite. `proposal.get` retrieves the exact proposal, including its captured base.

`run.start` never chooses the mock provider implicitly. `openai` is default and
requires OPENAI_API_KEY. Mock is an explicit offline fixture: the replacement is
`mock_replacement_lines`, or the prompt split into lines when omitted. No model API
call is made in mock mode. The frontend exposes mock mode only by explicit setup.

## Notifications

`run.started` => Run; `tool.called` and `tool.result` =>
`{run_id,session_id,name,arguments|result}`; `run.proposal` => Proposal;
`run.completed` => Run; `run.failed` => `{run_id,session_id,message}`;
`run.cancelled` => Run. Persist domain events before emitting corresponding
notifications. No notifications should be required to recover a completed session.
Oversized tool arguments/results are summarized in live notifications with a
`truncated` marker, encoded byte count, and hash; the complete event remains in SQLite.

## Apply and cancellation

The frontend obtains `proposal.prepare` before touching a buffer. In a single
non-yielding Lua callback it verifies active run generation, editor identity,
attachment epoch, valid/loaded/modifiable buffer, path, tick, exact base lines,
endofline and fileformat. It then applies the replacement and reports a receipt.
It never saves the file automatically. Agent edits form one undo operation.
Use a local set of admitted apply tokens to prevent an identical request applying
twice. A lost receipt leaves an unknown outcome; startup must never reapply it.

The frontend fences its run locally before sending `run.cancel`; the sidecar
updates durable generation and aborts the provider task. Apply already admitted
before cancellation may complete. Cancellation does not undo edits.

On sidecar startup, unfinished model runs become interrupted; applying proposals
become unknown. Session resume restores history and proposals but never reruns
an ambiguous effect. Persist successful structured Rig message suffixes for later
turns; prompt history is project/session-scoped and tool-result pairs stay intact.
