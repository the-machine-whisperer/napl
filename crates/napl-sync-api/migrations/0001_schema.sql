create table orgs (
    org text primary key
);
create table projects (
    id text primary key,
    org text not null references orgs (org),
    version bigint not null default 0
);
create table principals (
    id text primary key,
    created_at timestamptz not null default now()
);
create table members (
    org text not null,
    project text not null references projects (id),
    principal text not null,
    role text not null check (role in ('owner', 'contributor', 'reviewer', 'ci')),
    primary key (project, principal)
);
create index members_by_principal on members (principal);
create table grants (
    hash text primary key,
    org text not null,
    project text not null references projects (id),
    role text not null check (role in ('owner', 'contributor', 'reviewer', 'ci')),
    created_by text not null,
    expires_at timestamptz null,
    created_at timestamptz not null default now()
);
create table sessions (
    hash text primary key,
    principal text not null,
    chain text not null,
    expires_at timestamptz not null
);
create index sessions_by_chain on sessions (chain);
create table refresh_tokens (
    hash text primary key,
    principal text not null,
    chain text not null,
    used boolean not null default false,
    expires_at timestamptz not null
);
create index refresh_tokens_by_chain on refresh_tokens (chain);
create table device_codes (
    device_hash text primary key,
    user_hash text not null unique,
    principal text null,
    consumed boolean not null default false,
    last_poll_at timestamptz null,
    expires_at timestamptz not null
);
create table approval_failures (
    principal text not null,
    at timestamptz not null default now()
);
create index approval_failures_by_principal on approval_failures (principal, at);
create table objects (
    org text not null,
    project text not null,
    hash text not null,
    kind text not null,
    size integer not null,
    uploaded_by text not null,
    created_at timestamptz not null default now(),
    unreachable_since timestamptz null,
    primary key (project, hash)
);
create table edges (
    org text not null,
    project text not null,
    src text not null,
    dst text not null,
    role text not null,
    promisable boolean not null,
    primary key (project, src, dst, role)
);
create index edges_by_src on edges (project, src);
create index edges_by_dst on edges (project, dst, role);
create table closed (
    org text not null,
    project text not null,
    hash text not null,
    primary key (project, hash)
);
create table decisions (
    org text not null,
    project text not null,
    hash text not null,
    subject_kind text not null,
    subject_id text not null,
    outcome text not null,
    declared_principal text not null,
    primary key (project, hash)
);
create index decisions_by_subject on decisions (project, subject_id);
create table decision_uploads (
    org text not null,
    project text not null,
    hash text not null,
    principal text not null,
    primary key (project, hash, principal)
);
create table prompt_refs (
    org text not null,
    project text not null,
    proposal text not null,
    ref_id text not null,
    hmac text null,
    harness text null,
    session text null,
    excerpt text null,
    principal text not null,
    created_at timestamptz not null default now(),
    primary key (project, proposal, ref_id)
);
create table refs (
    org text not null,
    project text not null,
    name text not null,
    value text null,
    version bigint not null default 0,
    updated_by text not null,
    updated_at timestamptz not null default now(),
    primary key (project, name)
);
create table events (
    org text not null,
    project text not null,
    version bigint not null,
    ref text not null,
    before text null,
    after text null,
    reset boolean not null default false,
    at timestamptz not null default now(),
    request_id text null,
    primary key (project, version)
);
create table move_decisions (
    org text not null,
    project text not null,
    version bigint not null,
    decision text not null,
    primary key (project, version, decision)
);
create table policies (
    org text not null,
    project text primary key references projects (id),
    document text not null,
    protected_refs text[] not null,
    retention_days integer null,
    updated_by text not null,
    updated_at timestamptz not null default now()
);
create table audit (
    seq bigserial primary key,
    v smallint not null default 1,
    at timestamptz not null default now(),
    org text not null,
    project text not null,
    actor text not null,
    action text not null,
    target text not null,
    before text null,
    after text null,
    request_id text not null
);
create index audit_by_project on audit (project, action);
create function audit_is_insert_only() returns trigger as $$
begin
    if tg_op = 'UPDATE'
        and current_setting('napl.erasing', true) = 'on'
        and new.seq = old.seq
        and new.v = old.v
        and new.at = old.at
        and new.org = old.org
        and new.project = old.project
        and new.action = old.action
        and new.target = old.target
        and new.request_id = old.request_id then
        return new;
    end if;
    raise exception 'the audit log is insert-only';
end;
$$ language plpgsql;
create trigger audit_no_change before update or delete on audit
    for each row execute function audit_is_insert_only();
create trigger audit_no_truncate before truncate on audit
    for each statement execute function audit_is_insert_only();
