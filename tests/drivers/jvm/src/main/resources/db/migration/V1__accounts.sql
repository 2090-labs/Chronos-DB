create table drv_flyway_account (
    id bigserial primary key,
    email text not null unique,
    created_at timestamptz not null default now()
);
