# napl sync API

The hosted sync service: auth, tenancy, the I-09 wire protocol, the read query, merge previews and erasure. It runs against Postgres and an S3-compatible bucket. Nothing here needs a cloud account and nothing is published.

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

`serve` also takes `--auth open|token` (default `token`; `open` is for the contention rig only and lets anyone read and write the `open` org), `--public-url` and `--q-timeout`.

## What it does not do

The service speaks plain HTTP to clients, Postgres and the bucket. Put it behind a TLS edge and keep the database and bucket on a private network. It does not rescan uploads for secrets. Logs are JSON lines on standard output with the route template, status and timing, and never a body, token or ref value.

Probes are `GET /healthz` and `GET /readyz`.
