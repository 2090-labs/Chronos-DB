alter table drv_flyway_account add column balance numeric(12, 2) not null default 0;
create index drv_flyway_account_balance on drv_flyway_account (balance);
