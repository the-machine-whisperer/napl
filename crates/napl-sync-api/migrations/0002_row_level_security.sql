do $$
declare
    tenant text;
begin
    foreach tenant in array array[
        'orgs', 'projects', 'members', 'grants', 'objects', 'edges', 'closed', 'decisions',
        'decision_uploads', 'prompt_refs', 'refs', 'events', 'move_decisions', 'policies', 'audit'
    ]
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
create policy grant_lookup on grants for select using (hash = current_setting('app.token_hash', true));
create policy member_lookup on members for select using (principal = current_setting('app.principal', true));
