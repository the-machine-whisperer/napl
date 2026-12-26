alter table decisions add column surface text not null default '';
alter table device_codes add column source text not null default '';
create index device_codes_by_source on device_codes (source, expires_at);
create table spent_approvals (
    org text not null,
    project text not null,
    decision text not null,
    landing text not null,
    primary key (project, decision)
);
create table verified_landings (
    org text not null,
    project text not null,
    snapshot text not null,
    primary key (project, snapshot)
);
do $$
declare
    tenant text;
begin
    foreach tenant in array array['spent_approvals', 'verified_landings']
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
