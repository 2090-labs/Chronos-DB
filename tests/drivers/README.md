# Drivers and ORMs against Chronos

Each folder or file here is one client talking to `chronos serve` over the Postgres protocol, the way an
application would: make a table, write rows with typed parameters, read them back, use a transaction, and read
a constraint error's SQLSTATE. The ORMs also make their tables the way they do in an application (`synchronize`,
`sync`, `AutoMigrate`, `hbm2ddl`, migrations), which reads the catalog.

**Running them.** `tools/drivers.sh` runs them all on this machine against a `chronos serve` of its own, with each
language's packages pinned and downloaded into a temporary folder:

    ctest exec -- cargo build --release --locked --bin chronos
    ctest exec -- tools/drivers.sh                  # every client
    ctest exec -- tools/drivers.sh "" TypeORM GORM  # only those

A client whose toolchain isn't installed says `skipped: <tool> not installed`. Run it for each release
(`RELEASING.md` step 3c). `cloudbuild/drivers.yaml` ran the first nine in GCP Cloud Build while it was on.

Each takes the server from `CHRONOS_URL` (default `postgres://tester@127.0.0.1:5433/main`) and prints `ok` last.

| Client | File |
|---|---|
| psycopg 3 (Python) | `psycopg_smoke.py` |
| SQLAlchemy 2 (Python, over psycopg) | `sqlalchemy_smoke.py` |
| Django ORM (Python) | `django_smoke.py` |
| node-postgres | `node_pg_smoke.mjs` |
| pgx v5 (Go) | `pgx/main.go` |
| JDBC (pgjdbc) | `jdbc/Smoke.java` |
| Prisma | `prisma/` |
| Alembic migrations (Python) | `alembic_smoke.py` |
| Knex migrations (node) | `knex_migrate.mjs` |
| TypeORM 0.3 (node) | `typeorm_smoke.mjs` |
| Sequelize 6 (node) | `sequelize_smoke.mjs` |
| GORM (Go, over pgx) | `gorm/` |
| Flyway 10 (JVM) | `jvm/` (`gradle flyway`) |
| Hibernate ORM 6 (JVM) | `jvm/` (`gradle hibernate`) |
| LangGraph checkpointer, pytest fixture (Python client, HTTP API) | `clients/python/test_chronos_langgraph.py`, `test_chronos_pytest.py` |
