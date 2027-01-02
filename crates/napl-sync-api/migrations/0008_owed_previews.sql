create table owed_previews (
    org text not null,
    project text primary key references projects (id),
    version bigint not null
);
alter table owed_previews enable row level security;
alter table owed_previews force row level security;
create policy tenant on owed_previews using (org = current_setting('app.org', true))
    with check (org = current_setting('app.org', true));
create policy admin_all on owed_previews to current_user using (true) with check (true);
create policy preview_lookup on owed_previews for select using (current_setting('app.previews', true) = 'look');
insert into owed_previews (org, project, version)
    select p.org, p.id, p.version from projects p
    where exists (select 1 from refs r where r.project = p.id and r.value is not null and r.name <> 'branches/main');
create index web_links_by_principal_and_limit on web_links (principal, limited_to);
drop index web_links_by_principal;
