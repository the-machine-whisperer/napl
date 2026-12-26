# napl sync API

The hosted sync service: auth, tenancy, the I-09 wire protocol, the read query, the read-only web pages, merge previews and erasure. It runs against Postgres and an S3-compatible bucket. Nothing here needs a cloud account and nothing is published.

## Run it

```sh
export OWNER_DB_PASSWORD=$(openssl rand -hex 24)
export SERVICE_DB_PASSWORD=$(openssl rand -hex 24)
export S3_ACCESS_KEY=napl
export S3_SECRET_KEY=$(openssl rand -hex 24)
docker compose -f deploy/compose.yaml up --build
```

`migrate` runs once as the database owner, creates the `napl_sync_service` login with the password above and applies the SQL migrations. `sync-api` then runs with the service login only. That login is not a superuser, owns no table and has no `BYPASSRLS`, so row-level security per org binds it. The server refuses to start if its role could bypass it.

Keep the two passwords: a later run needs the same ones.

This file is for one machine. Postgres and MinIO run beside the service without TLS, so every command in it carries `--allow-plaintext`. In production drop that flag, give the service a database and a bucket that speak TLS, and name a private authority in `SYNC_CAS_CA_FILE`: without the flag the service refuses to send a password or an object in clear to any host but loopback.

## Operate it

```sh
docker compose -f deploy/compose.yaml run --rm operator provision --org acme --project app --owner alice@example.org
docker compose -f deploy/compose.yaml run --rm operator approve BCDF-GHJK --principal alice@example.org
docker compose -f deploy/compose.yaml run --rm operator erase --principal alice@example.org
docker compose -f deploy/compose.yaml run --rm operator gc
```

`provision` prints an owner token once. `approve` signs a principal in: run it with the code a client shows. `gc` deletes objects that have been unreachable for 30 days and sweeps expired credentials and prompt references, so run it daily.

## Configuration

| Variable | Used by | Meaning |
| --- | --- | --- |
| `SYNC_CAS_DATABASE_URL` | all | the service login |
| `SYNC_CAS_ADMIN_DATABASE_URL` | migrate and operator commands | the database owner |
| `SYNC_CAS_S3_ENDPOINT`, `_BUCKET`, `_ACCESS_KEY`, `_SECRET_KEY` | serve, gc | the bucket |
| `SYNC_CAS_CA_FILE` | all | PEM authorities to trust for Postgres and the bucket, besides the web roots; optional |

`serve` also takes `--auth open|token` (default `token`; `open` is for the contention rig only and lets anyone read and write the `open` org), `--public-url`, `--q-timeout` and `--client-address-header <name>`. An address may hold 20 unused sign-in codes, so behind a TLS edge name the header in which the edge puts the client address, for example `x-forwarded-for`; without it every client counts as the edge.

## Read it in a browser

The service also serves read-only pages under `/app`: the spec of a branch, the difference between two branches, drift, decisions, approved proposals still waiting and predicted conflicts. There is no password and no sign-up. In a linked checkout, `napl-sync web` prints a link that signs you in once, for five minutes, and the session lasts an hour.

`PUBLIC_URL` must be the root of the service, because the pages link from `/`. Over anything but loopback the session cookie is `Secure`, so sign-in needs the TLS edge. An edge that logs query strings logs the sign-in links, which are dead after one use or five minutes.

## What it does not do

The service speaks plain HTTP to clients: put it behind a TLS edge. Logs are JSON lines on standard output with the route template, status and timing, and never a body, token or ref value.

Probes are `GET /healthz` and `GET /readyz`. `GET /openapi.json` describes every route.

## Protected branches

When the policy asks for an approver other than the author, a branch in `protectedRefs` takes a spec change only as the landing of a proposal that enough of those approvers approved, each approval once. A second approver adds theirs with `napl review` in their own linked checkout, which offers a proposal approved but not yet landed, and then runs `napl-sync push`. History that was never proposed, such as the first push of an existing project, needs an owner: push it before the policy is set, or move the ref with `"reset": true`.
