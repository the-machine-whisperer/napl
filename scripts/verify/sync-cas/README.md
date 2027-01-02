# sync-cas

The contention rig for S-07 (sync CAS under contention). It becomes the driver of V-23 once the C-17 sync API exists.

It stands up Postgres and MinIO with docker compose, drives randomized cycles of 4 writer clients (each with its own git
checkout, across 2 projects) against a sync API given by `--api <url>`, injects crashes, and checks every deterministic
S-07 bar after each cycle. Without `--api` it prints `cannot-decide/sut-absent` and exits 3, because the C-17 skeleton does
not exist yet.

## Files

| File | Job |
| --- | --- |
| `docker-compose.yml` | Postgres 17 and MinIO, both pinned by image digest, host ports bound to loopback and chosen by docker |
| `run.ts` | command line, summary line (Z-2), real run, `--self-test` |
| `campaign.ts` | the cycle loop: writers, crash injection, observation, convergence, probes, checks |
| `client.ts` | one writer, a separate process so that `kill -9` is real: git checkout, local object store, push and pull |
| `checker.ts` | the invariants, as pure functions over an observation |
| `faults.ts` | API process control (kill -9 and restart) and the per-cycle crash injector |
| `proxy.ts` | loopback HTTP proxy between clients and the API: knows what is in flight, can blackhole |
| `compose.ts` | `docker compose exec` wrappers: `psql`, `pg_isready`, `mc ready`, Postgres restart |
| `fake-server.ts` | the in-rig correct fake and the lossy fakes (`--mode correct`, `--mode lossy --kind <k>`) |
| `self-test.ts` | checker cases plus the lossy and correct fake runs |
| `rig.test.ts` | unit tests (`node:test`) of the checker cases, the schedule, the object envelope and its napl-store bridge round trip, the log reader and the percentile |
| `git.ts`, `wire.ts`, `util.ts`, `kinds.ts`, `summary.ts` | helpers and shared types; `wire.ts` also holds the object bodies and the calls to the envelope bridge |
| `crates/napl-bench/src/envelope.rs` | the envelope bridge, `napl-bench envelope frame\|verify\|fixtures`: napl-store's own framing and verification, so the rig never frames an object itself |

## Run

```sh
cargo build --release --locked -p napl-bench
node --experimental-strip-types scripts/verify/sync-cas/run.ts --self-test
node --experimental-strip-types --test scripts/verify/sync-cas/rig.test.ts
node --experimental-strip-types scripts/verify/sync-cas/run.ts --api http://127.0.0.1:8787 --api-cmd '<command that starts the API>'
```

The rig frames and verifies every object with `napl-bench envelope`. It reads the binary from `NAPL_BENCH`, else from
`target/release/napl-bench` under the repository root, so build `napl-bench` first or point `NAPL_BENCH` at a built copy.
If the bridge is missing, hangs past 10 s on a call, or does not answer `envelope fixtures` and one `frame` then `verify` round trip, the rig prints `cannot-decide` with reason `tool-absent:napl-bench` and exits 3 before it measures anything, in a real run and in `--self-test`.

The last line of stdout is one JSON line in the Z-2 shape (`rig` is `s19`). Exit codes: 0 pass, 1 fail, 2 usage error,
3 cannot-decide. Everything else goes to stderr. `--help` lists the options.

`--api-cmd` makes the rig own the API process, which it needs to `kill -9` and restart it. The command runs with
`SYNC_CAS_DATABASE_URL`, `SYNC_CAS_S3_ENDPOINT`, `SYNC_CAS_S3_BUCKET`, `SYNC_CAS_S3_ACCESS_KEY` and
`SYNC_CAS_S3_SECRET_KEY` set to the compose services. Without it the API crash kind is refused (exit 2); pass
`--crashes client,postgres,blackhole` to run against an API the rig does not own.

The compose services bind `127.0.0.1` on ports docker picks. Set `SYNC_CAS_PG_PORT` or `SYNC_CAS_S3_PORT` to pin one, and
`COMPOSE_PROJECT_NAME` to run two rigs side by side. `docker compose up --wait` starts them, `docker compose down -v`
removes the containers, network and volumes. The credentials in the file are throwaway values for the loopback services.

Scratch state (client checkouts, logs, specs) goes under `target/rigs/sync-cas`, which is gitignored. The checkouts hold
`.napl/HEAD` files of their own; they are never inside a tracked path and napl itself is never run.

## What a cycle does

1. Each of the 4 clients gets 1 to 5 transitions on `branches/main`, `branches/dev` or `proposals/pr-1` of its project.
   Clients on the same project contend. A plan never repeats the same `proposals/*` item at two adjacent positions.
2. A branch transition is: pull (fast-forward or merge in git), write the snapshot object, `git commit`, upload the
   missing objects, CAS with `expected` set to the hosted head. A 409 pulls the objects, merges in git (the stand-in for
   `napl merge --repair-head`) and pushes again by fast-forward. A transition on `proposals/pr-1` retries once after a
   pull (I-09) and is reported as abandoned if the retry also loses.
3. One crash is injected, chosen by rotation so that 20 cycles cover every kind: `kill -9` of a client when one of its
   pushes is in flight, `kill -9` of the API when a CAS is in flight, a Postgres restart, or a network blackhole
   (`--blackhole-ms`, 10000 by default) in which the proxy holds every request and drops every response. A fifth slot in
   the rotation injects nothing.
4. Check 1, before convergence: the hosted state read straight from the API.
5. Converge: every client pulls, merges and pushes until its heads equal the hosted heads.
6. Check 2, after convergence, with the probes below.

## Invariants

The checker stops at the first violated invariant. Order within each check is the order below.

| Invariant | Violated when |
| --- | --- |
| `store-integrity` | a hosted object reachable from a head is absent or does not hash to its name, or a client store fails its own fsck |
| `lost-transition` | a CAS the client saw answered 200 (or found applied after a lost answer) is not an ancestor of the hosted head, or a client holds a transition that hosted lacks |
| `head-not-in-git` | a hosted `branches/*` value is in no client's git history (`.napl/HEAD` over `git log`), checked before convergence |
| `q-mismatch` | after convergence a client head or transition set differs from hosted |
| `losing-cas-not-409` | a CAS with a stale `expected` does not answer 409 carrying the hosted head |
| `409-changed-state` | the refs, the event count or the audit count changed across the probes, or an audit row carries the request id of a request that answered 409 |
| `audit-ref-move-mismatch` | the audit rows and the ref moves are not the same multiset, a move chain has a gap, the hosted value is not the last move, or an acknowledged request has no audit row |
| `non-fast-forward-move` | a `branches/*` move is not a fast-forward, or a CAS with the right `expected` and a non-descendant `next` answers 200 |
| `convergence-failure` | a client exits non-zero (other than the injected kill), or the clients do not settle |

The probes run once per project after convergence, while the system is quiet: for every ref, a CAS with a stale `expected`
(the parent of the head, or a value that was never current), and for every branch a CAS with the current head as
`expected` and an unrelated object as `next`. The state before and after the batch is compared.

Not gated here, because they need S-07's load shape (20 requests per second per project) or are sampled: CAS p95, payload
bytes and request count per amendment, visibility latency, and the `proposals/*` retry rate. The summary line reports what
was observed (`cas_p95_ms`, `proposals_retried`, `proposals_retry_converged`, `proposals_abandoned`) without a threshold.

## Self-test

`--self-test` needs no docker. It runs the checker against hand-built observations (one case per invariant, plus clean
cases), then the lossy fakes, then the correct fake.

| Fake | Defect | Expected first invariant |
| --- | --- | --- |
| `lww` | CAS ignores `expected` and fast-forward | `lost-transition` or `losing-cas-not-409` |
| `phantom-409` | a losing CAS answers 409 but writes an audit row | `409-changed-state` |
| `server-merge` | a stale branch CAS is merged by the server and answered 200 | `head-not-in-git` or `losing-cas-not-409` |
| `audit-skip` | every third ref move has no audit row | `audit-ref-move-mismatch` |
| `ack-early` | answers 200 and persists 150 ms later, so `kill -9` loses acknowledged moves | `lost-transition` or `audit-ref-move-mismatch` |
| `lww` without probes | as `lww`, but the post-convergence probes are off, so only writer contention can expose it | `lost-transition` or `non-fast-forward-move` |
| `server-merge` without probes | as `server-merge`, probes off | `head-not-in-git` |

The correct fake journals the ref move, the event and the audit row in one appended line, so a `kill -9` or a simulated
database restart can never split them. It must pass 20 cycles with all four crash kinds. In the self-test the blackhole is
1500 ms and the client request timeout 700 ms so that the run stays short; the real run uses the defaults. The fake stands in
for Postgres, so the Postgres restart there is a simulated outage of the fake's store (503 for 700 ms, in-flight work rolled
back, state reloaded from disk).

## What the rig assumes of the API

These are rig assumptions, not facts about C-17. I-09 names the endpoints but not every body, so the shapes live in
`wire.ts` and change in one place.

- Paths: `POST /v1/p/{project}/objects:missing` with `{names}` returning `{missing}`; `PUT` and `GET /v1/p/{project}/objects/{sha256}`
  with the envelope as the body; `GET /v1/p/{project}/refs` returning `{refs:[{ref,value,version}]}`;
  `GET /v1/p/{project}/refs/{ref}` returning `{ref,value,version}`; `POST /v1/p/{project}/refs/{ref}:cas` with
  `{v,expected,next,closure,reason}` (plus `decisions: [<hash>]` on `proposals/*` only; the field is omitted, never sent empty) returning 200 `{ref,value,version}`, 409 `{current}` or 422 `{missing}`.
- `GET /v1/p/{project}/events?after=<n>&wait=0&limit=1000` returns the I-09 `EventPage` `{v,events:[{version,ref,before,after}],last,more}`,
  one event per ref move, so that ref moves can be compared with audit rows without trusting the audit table. The rig starts at
  `after=0` and repeats with `after=last` while `more` is true. `wait=0` is the public I-09 parameter (it never blocks), not a private one.
- The audit rows are read from Postgres with `psql` through `docker compose exec`, by default from a table `audit(project,
  action, target, before, after, request_id)`. `--audit-sql <file>` replaces the query; it must return one JSON array of
  `{action,target,before,after,requestId}` and may use `{project}`.
- The API copies the `x-request-id` request header into `request_id`. If no audit row carries a `rig-` id the checker falls
  back to matching acknowledged CASes by `(ref, expected, next)` and skips the 409 request id check.
- Objects are real v5 envelopes: `napl-store <kind> v1 <len>` (`<len>` the payload's byte length), a newline, then the payload
  as canonical JSON, named by the sha256 of those bytes (I-09 1, 5.1). The rig never writes that framing: `wire.ts` hands a body
  to `napl-bench envelope frame <kind>`, which frames it with `napl-store`'s `canonical_json` and `envelope_bytes`, and the
  server side of the fake and the driver check every object they accept with `napl-bench envelope verify <name>`, which runs
  `verify_object`. Re-reading an object the rig already verified only checks its sha256 and reads its body.
- The rig uses kinds `snapshot`, `proposal` and `decision`, plus a fixed set of fixture objects (`blob`, `block-index`,
  `module-state`, `event` and a genesis `snapshot`) that every client uploads once so that a snapshot's `root` and a proposal's
  `base` name objects the server holds. A `snapshot` body is `napl-store`'s own `{parents, seq, root}` (0..2 `parents`, I-11;
  `seq` is one more than the largest parent `seq`), and its one `root` entry is keyed by the rig's transaction label. A `proposal`
  body is the I-06 `Proposal` fields and nothing else, which the server would refuse: its `rationale` holds the transaction
  label and, one line each, the amendment chain of `proposals/pr-1`, which I-06 does not have. A `decision` body is the I-07 `Decision` fields, its `note` holding the label.
  `proposal` and `decision` are not kinds of `napl-store`'s `ObjectKind` yet, so the bridge frames them in the same grammar
  (`napl-store <kind> v1 <len>`) and `napl fsck` cannot check them until the kinds land (s35, G7-7).
- A proposal is uploaded only after the approved `decision` object that names it (I-09 5.3, `subject.id` is the proposal hash), and
  the CAS on `proposals/*` lists that decision in `decisions`. The fake refuses a proposal PUT without one (422 `draft-not-syncable`), refuses a CAS on `proposals/*` whose `decisions` do not name a stored approving decision for its `next` (422 `draft-not-syncable`), and refuses any CAS that sends an empty `decisions` list (400).
- A CAS on `branches/*` whose `next` does not descend from `expected` is refused with 409 or 422. A CAS on `proposals/*` has
  no fast-forward rule.

## Limits

- The Postgres crash is `docker compose restart postgres` in the real run. A SIGKILL of Postgres itself is not injected.
- MinIO is started and checked (`mc ready`) but the rig does not read its bucket: key layout belongs to the API.
- The 4 clients and 2 projects are fixed by default (`--clients` is per project). Contention is between the 2 clients of a project.
- Image provenance: MinIO stopped publishing its images to Docker Hub and Quay in 2025. The compose file uses the frozen
  `bitnamilegacy/minio` build of 2025-07-23, pinned by digest, because it is public, needs no account and ships `mc` and `curl`.
