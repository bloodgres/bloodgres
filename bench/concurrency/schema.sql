drop table if exists items cascade;
create table items (id bigserial primary key, firm_id int not null, code text not null, name text not null, qty int not null default 0, price numeric(12,2) not null default 0, meta jsonb not null default '{}', created_at timestamptz not null default now(), unique (firm_id, code));
create index items_name_idx on items (name);
create index items_firm_qty_idx on items (firm_id, qty);
insert into items (firm_id, code, name, qty, price) select 1, 'c' || g, 'name ' || g, g % 100, g * 1.5 from generate_series(1, 20000) g;
