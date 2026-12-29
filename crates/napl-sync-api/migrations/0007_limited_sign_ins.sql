alter table device_codes add column limited_to text null;
alter table refresh_tokens add column limited_to text null;
alter table sessions add column limited_to text null;
alter table web_links add column limited_to text null;
alter table web_sessions add column limited_to text null;
alter table approval_failures add column limited_to text null;
alter table approval_failures add column inviter text null;
create index approval_failures_by_inviter on approval_failures (inviter, at);
create table org_people (
    org text not null,
    principal text not null,
    primary key (org, principal)
);
create index org_people_by_principal on org_people (principal);
insert into principals (id)
    select distinct principal from members where principal not like 'erased:%' on conflict do nothing;
insert into org_people (org, principal)
    select distinct org, principal from members where principal not like 'erased:%';
alter table org_people enable row level security;
alter table org_people force row level security;
create policy tenant on org_people using (org = current_setting('app.org', true))
    with check (org = current_setting('app.org', true));
create policy admin_all on org_people to current_user using (true) with check (true);
create function remember_member() returns trigger as $$
begin
    insert into principals (id) values (new.principal)
        on conflict (id) do update set created_at = principals.created_at;
    insert into org_people (org, principal) values (new.org, new.principal) on conflict do nothing;
    return null;
end;
$$ language plpgsql;
create trigger members_remembered after insert on members
    for each row execute function remember_member();
create function forget_principal() returns trigger as $$
begin
    delete from org_people where principal = old.id;
    delete from approval_failures where inviter = old.id;
    return null;
end;
$$ language plpgsql;
create trigger principals_forgotten after delete on principals
    for each row execute function forget_principal();
alter table grants add column root text null;
with recursive made (hash, project, root) as (
    select hash, project, case created_by when 'operator' then 'operator:' || project else created_by end
        from grants where created_by not like 'token:%'
    union
    select g.hash, g.project, m.root from made m
        join grants g on g.project = m.project and g.created_by = 'token:' || left(m.hash, 8)
)
update grants g set root = m.root from made m where m.hash = g.hash;
update grants set root = created_by where root is null;
alter table grants alter column root set not null;
create index grants_by_root on grants (root, project);
create table standings (
    id bigint generated always as identity primary key,
    principal text not null,
    limited_to text null,
    unique nulls not distinct (principal, limited_to)
);
create table chains (
    chain text primary key,
    standing bigint not null,
    turn bigint not null default 1,
    expires_at timestamptz not null
);
create index chains_by_standing on chains (standing, expires_at);
alter table device_codes add column standing bigint null;
alter table refresh_tokens add column turn bigint not null default 0;
update refresh_tokens r set turn = o.turn from (
    select hash, row_number() over (partition by chain order by used desc, expires_at, hash) as turn from refresh_tokens
) o where o.hash = r.hash;
insert into standings (principal)
    select principal from refresh_tokens union select principal from device_codes where principal is not null;
insert into chains (chain, standing, turn, expires_at)
    select r.chain, s.id, r.turn, r.expires_at from refresh_tokens r join standings s on s.principal = r.principal
        where not r.used;
delete from refresh_tokens r using chains c where c.chain = r.chain and r.turn < c.turn - 100;
update device_codes d set standing = s.id from standings s where s.principal = d.principal;
drop index refresh_tokens_by_chain;
drop index sessions_by_chain;
create index refresh_tokens_by_turn on refresh_tokens (chain, turn);
create table grant_standings (
    id bigint generated always as identity primary key,
    org text not null,
    project text not null,
    root text not null,
    unique (project, root)
);
create index grant_standings_by_root on grant_standings (root);
insert into grant_standings (org, project, root) select distinct org, project, root from grants;
alter table grants add column standing bigint null;
update grants g set standing = s.id from grant_standings s where s.project = g.project and s.root = g.root;
alter table grants alter column standing set not null;
create index grants_by_standing on grants (standing, expires_at);
alter table grant_standings enable row level security;
alter table grant_standings force row level security;
create policy tenant on grant_standings using (org = current_setting('app.org', true))
    with check (org = current_setting('app.org', true));
create policy admin_all on grant_standings to current_user using (true) with check (true);
create policy grant_lookup on grant_standings for select
    using (id in (select standing from grants where hash = current_setting('app.token_hash', true)));
create table erasures (
    principal text primary key,
    tombstone text not null
);
