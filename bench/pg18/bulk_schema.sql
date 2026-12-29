-- A small accounting import: a parent, two referenced tables and two that receive the rows.
drop table if exists ledger_tags, ledger, accounts, partners, firms cascade;
create table firms (id bigserial primary key, name text not null unique);
create table partners (id bigserial primary key, firm_id bigint not null references firms (id) on delete cascade, code text not null, name text not null, unique (firm_id, code));
create table accounts (id bigserial primary key, firm_id bigint not null references firms (id) on delete cascade, number int not null, label text not null, unique (firm_id, number));
create table ledger (id bigserial primary key, firm_id bigint not null references firms (id) on delete cascade, partner_id bigint not null references partners (id), account_id bigint not null references accounts (id), import_id int not null, doc text not null, booked date not null, amount numeric(14,2) not null, memo text, meta jsonb not null default '{}', created_at timestamptz not null default now(), unique (firm_id, doc));
create index ledger_partner_idx on ledger (partner_id);
create index ledger_account_idx on ledger (account_id, booked);
create index ledger_import_idx on ledger (import_id);
create table ledger_tags (id bigserial primary key, ledger_id bigint not null references ledger (id) on delete cascade, tag text not null, unique (ledger_id, tag));
insert into firms (name) select 'firm ' || g from generate_series(1, 20) g;
insert into partners (firm_id, code, name) select 1 + g % 20, 'P' || g, 'partner ' || g from generate_series(1, 1000) g;
insert into accounts (firm_id, number, label) select 1 + g % 20, g, 'account ' || g from generate_series(1, 200) g;
insert into ledger (firm_id, partner_id, account_id, import_id, doc, booked, amount, memo) select 1 + g % 20, 1 + g % 1000, 1 + g % 200, 0, 'OLD' || g, date '2026-01-01' + g % 300, g * 1.25, 'memo ' || g from generate_series(1, 20000) g;
insert into ledger_tags (ledger_id, tag) select g, 'old' from generate_series(1, 20000) g;
