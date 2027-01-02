# napl sync API

The hosted sync service: auth, tenancy and invitations, the I-09 wire protocol, the read query, the web pages, merge previews, the operator's stop switches, storage quotas and erasure. It runs against Postgres and an S3-compatible bucket. Nothing here needs a cloud account and nothing is published.

## Run it

```sh
export OWNER_DB_PASSWORD=$(openssl rand -hex 24)
export SERVICE_DB_PASSWORD=$(openssl rand -hex 24)
export S3_ACCESS_KEY=napl
export S3_SECRET_KEY=$(openssl rand -hex 24)
docker compose -f deploy/compose.yaml up --build
```

`migrate` runs once as the database owner, creates the `napl_sync_service` login with the password above and applies the SQL migrations. `sync-api` then runs with the service login only. That login is not a superuser, owns no table and has no `BYPASSRLS`, so row-level security per org binds it. The server refuses to start if its role could bypass it. The database is PostgreSQL 17 or newer; `migrate` and the server refuse an older one, which cannot end a transaction that takes too long.

Keep the two passwords: a later run needs the same ones.

This file is for one machine. Postgres and MinIO run beside the service without TLS, so every command in it carries `--allow-plaintext`. In production drop that flag, give the service a database and a bucket that speak TLS, and name a private authority in `SYNC_CAS_CA_FILE`: without the flag the service refuses to send a password or an object in clear to any host but loopback.

Hosted use has one more condition: put a proxy or a firewall before the server that limits how many connections each address holds at once. Without that limit one address that opens thousands of connections keeps everybody else out (see "Connections and crowds"). The limit does not help against many addresses.

## Operate it

```sh
docker compose -f deploy/compose.yaml run --rm operator provision --org acme --project app --owner alice@example.org --public-url "${PUBLIC_URL:-http://127.0.0.1:8787}"
docker compose -f deploy/compose.yaml run --rm operator approve BCDF-GHJK --principal alice@example.org
docker compose -f deploy/compose.yaml run --rm operator erase --principal alice@example.org
docker compose -f deploy/compose.yaml run --rm operator gc
```

`provision` prints an owner token once and, with `--public-url`, the owner's invitation link on a second line. `approve` signs a principal in without a link: run it with the code a client shows. `gc` deletes objects that have been unreachable for 30 days, deletes bytes in the bucket that no row names once they are a day old, and sweeps credentials that expired or were ended, expired invitations and prompt references, so run it daily. It prints how many of each, the second kind as `orphaned`. An upload cut off by a crash of the server, or a `gc` that stopped half way, is what leaves such bytes. Code that a client sends before its tree and that no move reaches stays, readable by the members of the project, until `gc` has found it twice, 30 days apart. `napl-sync` sends no code. The bucket key needs to list the bucket as well as read, write and delete in it.

`erase` and `gc` never keep a project or a name for longer than a second at a time, and `provision` for less than two. `erase` first ends all access of the person and then rewrites their rows in small steps, so it can take minutes for somebody who made a lot; `gc` works through a large project the same way. Neither waits for the person: their access ends in the first moment. If something else holds the project that `erase` or `provision` need, or the database is too slow to finish a step within a second, they let go, try again up to ten times, and then end with exit code 2 and a line that says what was held. That takes about ten seconds while the database takes connections. A try that has to open a new one waits up to 30 seconds for it, so with a database that takes none it can be five minutes. It also says whether anything has changed. `provision` has then changed nothing, or with `--owner` only ended the sign-ins to that name in the org: run it again. `erase` may have ended the person's access and rewritten a part: run it again, also after it was killed, and it finishes. Until it has, nothing signs that name in, `approve` and `provision --owner` refuse it, and `gc` reminds you of it. What somebody else writes about that person after `erase` began is not erased. `gc` leaves what it cannot get to the next `gc`, says so and goes on.

A command word or flag the binary does not know ends with exit code 2 and starts nothing. `--help` prints the commands. The server is `serve`, as in `compose.yaml`; with no command word it serves too.

## Bring people in

Send the owner the link `provision` printed. They run `napl-sync login --server <PUBLIC_URL>`, open the link, type the code their terminal shows and are signed in: no further operator command is needed. An owner then invites the others with `POST /v1/p/{project}/invitations` `{"principal": "bob@example.org", "role": "contributor"}` and sends each their link.

A link works once, for seven days, and holds no password: whoever opens it first gets in, so send it where only that person reads. A project holds one open link per person, and `DELETE /v1/p/{project}/members/{principal}` withdraws it.

A name is one principal across every project of the server, and the service does not verify who holds it. An owner's link therefore signs in new people only, and that sign-in opens only the projects of the owner's org. Someone who is or was a member in that org first signs their browser in with `napl-sync web` and then opens the link. If they have no sign-in left, run `approve` with the code their terminal shows: that sign-in, like one from the link `provision` prints, opens every project they belong to. `provision --owner` ends the sign-ins that owners' links in the same org gave that name before. A person with a web session can also approve a new terminal's code for themselves at `<PUBLIC_URL>/app/approve`.

## Stop it

```sh
docker compose -f deploy/compose.yaml run --rm operator freeze --all
docker compose -f deploy/compose.yaml run --rm operator thaw --all
docker compose -f deploy/compose.yaml run --rm operator suspend --project app
docker compose -f deploy/compose.yaml run --rm operator resume --project app
```

A switch holds on the next request of every running server, with no restart. A frozen project (`--project` or `--all`) takes no writes: clients get 503 `frozen`, and reading, signing in and out, revoking tokens and removing members go on. `freeze --all` also freezes projects provisioned afterwards, until `thaw --all`. A suspended project answers 403 `suspended` to everything, reads and pages included. The server's own merge previews write nothing to a frozen or suspended project either: a waiting preview runs after the thaw or resume. One still waiting when the server stops is made after the next start, without a new push. `erase` and `gc` work in either state. Each change of a project is one audit row.

## Storage quota

A project may hold 5 GiB of objects. `serve --project-quota-bytes <n>` changes that for every project without a quota of its own, and one project gets its own with:

```sh
docker compose -f deploy/compose.yaml run --rm operator quota --project app --bytes 10737418240
```

The command prints what the project holds. An upload that does not fit is refused with 413 `quota-exceeded`. `gc` is what frees room; `erase` removes a person, not objects.

## Configuration

| Variable | Used by | Meaning |
| --- | --- | --- |
| `SYNC_CAS_DATABASE_URL` | all | the service login |
| `SYNC_CAS_ADMIN_DATABASE_URL` | migrate and operator commands | the database owner |
| `SYNC_CAS_S3_ENDPOINT`, `_BUCKET`, `_ACCESS_KEY`, `_SECRET_KEY` | serve, gc | the bucket |
| `SYNC_CAS_CA_FILE` | all | PEM authorities to trust for Postgres and the bucket, besides the web roots; optional |

`serve` also takes `--auth open|token` (default `token`; `open` is for the contention rig only and lets anyone read and write the `open` org), `--public-url`, `--q-timeout`, `--project-quota-bytes <n>` and `--client-address-header <name>`. An address may hold 20 unused sign-in codes, so behind a TLS edge name the header in which the edge puts the client address, for example `x-forwarded-for`; without it every client counts as the edge.

`q` and the pages that show a branch (spec, diff, drift, decisions, proposals) are worked out at most 4 at a time in one server, and at most 2 of those for one org, whoever of it asks. Who gets no place within 5 seconds is answered 503 `unavailable` with `retry-after: 1`. A place may be taken for as long as `--q-timeout` allows and for what it takes to fetch the branch, so two orgs with slow questions can still hold all 4.

## Connections and crowds

One server opens at most 37 connections to PostgreSQL: 24 for everybody, 12 that only endings use (removing or demoting a member, signing out, revoking a token) and one that finds out who asks for an ending. It opens the last 13 when it starts and does not start without them. A start, `migrate` and the operator's commands give the database 30 seconds to take a connection and then end with an error that says so; a request gives it 2. When a process of PostgreSQL falls silent in the middle of its work, the server closes that connection within 8 seconds and opens another; PostgreSQL goes on counting the silent one until it runs again or is killed, so add one for each. An operator command uses at most 3 more while it runs. PostgreSQL allows 100 as it ships and keeps 3 of them for administrators, so two servers and the operator fit. For more servers set `max_connections` to at least 37 for each, and 10 more.

An owner's removal of a member therefore goes through at once while others flood the server, whether they are signed in or not, and so do the other endings, with one exception: while one person sends removals from 45 orgs at once, a removal in another org may take longer than 10 seconds on a host far beyond its load (measured: 31 seconds at a load of 119 to 131, 5.9 seconds at 30), and one read after `suspend` took 3,078 milliseconds where 3,000 is the aim. One person's endings wait behind each other: two removals or role changes at a time and one more with all their tokens together, and two at a time of what ends a sign-in, a browser session or a token itself. When 50 of a kind are waiting, the next gets `unavailable`. Of the removals and role changes of one org, whoever asks and under however many names, four are at the database at once; the others wait, 10 seconds at most. A name is one across the server and nobody has checked who holds it, so all of this is counted for a name together with the org its sign-in is limited to, or the org of a token, and a sign-in without a limit is counted by itself: an owner of another org who invites the same name and signs in under it waits in lines of their own, never in the person's. The operator's commands do not pass through the server at all: `suspend` and `erase` work whatever it is doing, unless PostgreSQL itself is stuck or one of its processes has stopped (below).

A removal or role change that has its turn, and a sign-out, revocation or reuse from its start, keeps its connection from being closed for a new one. One that waits in a line is as idle as any other request. Only so many are kept so at once, whatever names, tokens and sign-ins they come with: **512 in all**, an eighth of the places, and of those **64 for one org**, a sixty-fourth (never fewer than 4 of either). A removal or role change counts for the org of the project it asks about. A sign-out, a revocation, a reuse or a browser that signs out counts for the org of its token or limited sign-in, apart from that org's removals, and with a sign-in without a limit, which asks about no project, for its name by itself, with 64 of its own. Beyond a bound a connection counts as idle: it is answered as usual unless all places are taken and it is the next to close. A removal or role change whose connection is closed while it waits in a line is not made: send it again. An ending that has its turn goes on without its client, and a sign-out, revocation or reuse is carried out even before its turn.

Whoever gets hold of a token of somebody cannot keep that person from signing out or from revoking that token, however many further tokens they make with it. Two things they can hold off for as long as they go on: the revocation of tokens that were made with a token, when it is asked for with those tokens themselves, and removals and role changes that the person sends with a token instead of signed in. Revoking a token ends every token made with it, and with those, however deep; tokens that the same person made signed in or with another token stay. So do not revoke a token with which you made its successor. A row of tokens, each made with the one before, is at most 100 long. An owner ends all tokens of a person in the project at once by removing the person or taking the role of owner from them, and can give it back afterwards.

A server keeps at most 4,096 connections of clients, fewer if it may open fewer files (it keeps 512 for itself, so give it a limit of 4,608 open files or more). When one more comes, it closes an idle one whose last two requests were refused or whose request waits its turn, the one that is idle for longest, and when there is none, the one that is idle for longest of all. While every place is taken, a request on a connection whose last request was refused waits its turn. 64 have a turn at a time, each until its caller is let in or it is answered, so that a crowd that sends again and again does not keep everybody else's requests waiting. A request that is closed while it waits was not carried out, a sign-out or revocation too: send it again. This does not hold off a crowd that has a served request, `/healthz` for one, between its refused ones: beside 4,950 such connections the connections of others are closed before they are answered, for as long as it goes on. Only a limit of connections for each address (below) holds that off. A connection is idle while it has no request, or one of somebody who was not let in, however many bytes it sends. An upload or a download of somebody let in is not idle while at least 4 KiB pass in 5 seconds, and a long poll is not while it waits. That holds for 64 connections at a time of one name in one org, tokens of that org included (a sign-in without a limit has 64 of its own), and for half of the places in all; more count as idle. What a client sends before the server knows who it is may be 16 KiB long, a list of objects to look up excepted. The log (one line a request on standard output) is written by a thread of its own, so a slow disk or a slow reader of the log does not hold requests up until 8,192 lines wait; lines that still wait when the process is killed are lost.

The server cannot hold off everything itself. Put a proxy or a firewall before it that

- limits how many connections each address holds at once, and how many it opens and how fast. A server needs this limit: the bounds above only keep those who wait for an ending from taking the places, and one address that opens thousands of connections can still crowd everybody else out. When thousands of new ones arrive in the time a client needs to send its request, a new one is closed before it has sent it.
- limits the requests per second of one address. Reading and refusing a request costs processor time, and a flood that uses all of it slows everybody down, endings included.
- limits the size of the request head to 16 KiB and waits for a whole head and body before it passes a request on. Unfinished heads, and the large bodies of people who are signed in, take memory here.

Without a proxy that waits for whole requests, thousands of connections that each begin a request and do not finish its body can make a removal wait for seconds, or close it without an answer. Send it again then: the next try goes through, or the one after. `suspend` and `erase` do not pass there and work at once.

Not even a proxy sees that several people who are signed in send endings without a pause to make others wait. Suspend their project, or erase them.

## A database process that stopped

A process of PostgreSQL that has stopped (it was sent SIGSTOP, a debugger holds it, or it hangs on a disk) keeps the locks it has, and the 900 milliseconds a transaction of the server gets cannot end it. What does not need those locks goes on. What needs them is answered late or refused until the process goes on or is killed.

- While it holds a project: removals, role changes, invitations, new tokens, a new policy and moves of branches in that project get `unavailable` after 2.5 seconds, and `freeze` and `suspend` of that project wait for it.
- While it holds a name, which is while it writes for a person or with one of their tokens: an ending of that person takes the access away at once and says so after 10 seconds, with `unavailable` and a detail that the access has ended. Further endings of theirs wait for their turn behind it, and until it has its turn one has ended nothing. `erase` and `provision --owner` of that name stop short; run them again afterwards.

Look for a transaction of the server, or of an operator's command, that has been open for seconds. One that a second look a few seconds later still shows is stuck; `usename` says whose it is, `napl_sync_service` the server's and `napl_owner` a command's:

```sh
docker compose -f deploy/compose.yaml exec postgres psql -U napl_owner -d napl_sync -c "select pid, usename, state, now() - xact_start as open_for, query from pg_stat_activity where usename in ('napl_sync_service', 'napl_owner') and xact_start < now() - interval '5 seconds'"
```

Let the process go on (`docker compose -f deploy/compose.yaml exec postgres kill -CONT <pid>`, or remove what holds it): the database then ends its transaction at once. `pg_terminate_backend` does nothing while the process is stopped. If it cannot be made to go on, `exec postgres kill -9 <pid>` ends it: PostgreSQL then ends every other session too and recovers before it takes new ones, and the server connects again by itself. A process that hangs on a disk ends only when the disk answers.

## Read it in a browser

The service also serves pages under `/app`: the spec of a branch, the difference between two branches, drift, decisions, approved proposals still waiting and predicted conflicts, which only read, and the page at `/app/approve` that signs a terminal in. There is no password and no sign-up. In a linked checkout, `napl-sync web` prints a link that signs you in once, for five minutes, and the session lasts eight hours.

`PUBLIC_URL` must be the root of the service, because the pages link from `/`. Over anything but loopback the session cookie is `Secure`, so sign-in needs the TLS edge. An edge that logs query strings logs the sign-in links, which are dead after one use or five minutes, and the invitation links, which live until used or for seven days: do not log query strings.

## What it does not do

The service speaks plain HTTP to clients: put it behind a TLS edge. Logs are JSON lines on standard output with the route template, status and timing, and never a body, token or ref value.

Probes are `GET /healthz` and `GET /readyz`. `GET /openapi.json` describes every route.

## Protected branches

When the policy asks for an approver other than the author, a branch in `protectedRefs` takes a spec change only as the landing of a proposal that enough of those approvers approved, each approval once. A second approver adds theirs with `napl review` in their own linked checkout, which offers a proposal approved but not yet landed, and then runs `napl-sync push`. History that was never proposed, such as the first push of an existing project, needs an owner: push it before the policy is set, or move the ref with `"reset": true`.

## Backups

napl makes no backup of its own and promises none. What follows is for whoever runs the server.

A backup of the database or of the bucket holds an erased person until it expires. Set backups of both to expire within 30 days.

After a restore from a backup, run `erase` again for every person erased since that backup was made, and do it before the server takes requests: a restore brings their rows and their sign-ins back. The server cannot tell you who they are, because an erasure leaves only a tombstone. Keep your own note of whom you erased and when, outside the database and its backups, and delete each entry once the last backup that holds the person has expired.
