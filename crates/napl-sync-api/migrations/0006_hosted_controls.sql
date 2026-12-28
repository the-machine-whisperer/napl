alter table projects add column frozen boolean not null default false;
alter table projects add column suspended boolean not null default false;
create table service_freeze (
    frozen boolean not null
);
insert into service_freeze (frozen) values (false);
create table project_usage (
    org text not null,
    project text primary key references projects (id),
    used_bytes bigint not null default 0,
    quota_bytes bigint null check (quota_bytes >= 0)
);
insert into project_usage (org, project, used_bytes)
    select p.org, p.id, coalesce((select sum(o.size) from objects o where o.project = p.id), 0) from projects p;
create table invitations (
    hash text primary key,
    org text not null,
    project text not null references projects (id),
    principal text not null,
    role text not null check (role in ('owner', 'contributor', 'reviewer')),
    invited_by text null,
    expires_at timestamptz not null,
    unique (project, principal)
);
do $$
declare
    tenant text;
begin
    foreach tenant in array array['project_usage', 'invitations']
    loop
        execute format('alter table %I enable row level security', tenant);
        execute format('alter table %I force row level security', tenant);
        execute format(
            'create policy tenant on %I using (org = current_setting(''app.org'', true)) with check (org = current_setting(''app.org'', true))',
            tenant
        );
        execute format('create policy admin_all on %I to current_user using (true) with check (true)', tenant);
    end loop;
end;
$$;
create policy invitation_lookup on invitations for select using (hash = current_setting('app.token_hash', true));
create function count_stored_bytes() returns trigger as $$
begin
    if tg_op = 'INSERT' then
        update project_usage set used_bytes = used_bytes + new.size where project = new.project;
    else
        update project_usage set used_bytes = used_bytes - old.size where project = old.project;
    end if;
    return null;
end;
$$ language plpgsql;
create trigger objects_stored_bytes after insert or delete on objects
    for each row execute function count_stored_bytes();
create function project_starts_held() returns trigger as $$
begin
    new.frozen := coalesce((select frozen from service_freeze for share), false);
    return new;
end;
$$ language plpgsql;
create trigger projects_start_held before insert on projects
    for each row execute function project_starts_held();
create function project_starts_empty() returns trigger as $$
begin
    insert into project_usage (org, project) values (new.org, new.id);
    return null;
end;
$$ language plpgsql;
create trigger projects_start_empty after insert on projects
    for each row execute function project_starts_empty();
