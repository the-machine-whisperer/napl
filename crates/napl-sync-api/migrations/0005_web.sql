create table web_links (
    hash text primary key,
    principal text not null,
    chain text not null,
    project text null,
    expires_at timestamptz not null
);
create index web_links_by_principal on web_links (principal);
create table web_sessions (
    hash text primary key,
    principal text not null,
    chain text not null,
    expires_at timestamptz not null
);
create index web_sessions_by_principal on web_sessions (principal);
