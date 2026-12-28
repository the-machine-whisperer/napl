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
