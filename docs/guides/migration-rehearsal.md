# Migration rehearsal

Try a schema migration on a copy of the data before it reaches main:

```
chronos <folder> rehearse migration.sql [--checks checks.sql] [--json]
```

The copy is a world forked from main at one moment (`_rehearse_<stamp>`). The migration runs there one statement
at a time, each timed, and stops at the first one that fails. Then the report says:

- **each statement's time**, and the total;
- **rows rewritten**, per table (`DIFF WORLD` against main);
- **constraints**: rows of the copy that break a constraint of their table, the first 5 shown;
- **checks**: each query of `checks.sql` is a check, and any row it returns fails it (the first 5 rows shown).
  They run only once the migration ran to its end;
- **would merge**: the merge's dry run, with any conflict with main and anything that would refuse it.

A NOT NULL that fails says how many rows hold the null: a column added NOT NULL with no default (every row), or
`ALTER COLUMN ... SET NOT NULL` over rows that are null.

Nothing is merged and main is never written: the copy is dropped when the report is made. The exit code is 0 when
the migration ran to its end and broke nothing, 1 when it didn't, 2 for a file that can't be read.

## An example

```
$ cat migration.sql
alter table orders add column region text not null;

$ chronos ./data rehearse migration.sql
        ms  statement
       0.4  alter table orders add column region text not null
            failed: column "region" of relation "orders" contains null values (23502)
            12840 rows hold the null
       0.4  in all, 1 statement
rows rewritten: none
constraints: ok
would merge: no
```

With a default and a backfill:

```
$ cat migration.sql
alter table orders add column region text not null default 'eu';
update orders set region = 'us' where country = 'US';

$ cat checks.sql
select id from orders where region is null;
select id from orders where country = 'US' and region <> 'us';

$ chronos ./data rehearse migration.sql --checks checks.sql
        ms  statement
     212.3  alter table orders add column region text not null default 'eu'
      88.1  update orders set region = 'us' where country = 'US'
     300.4  in all, 2 statements
rows rewritten: orders 12840
constraints: ok
checks: 0 of 2 failed
would merge: yes
```

`--json` prints the same as one line: `ok`, `would_merge`, `ms`, `statements` (`sql`, `ms`, `error`, `bad_rows`),
`rewritten`, `violations`, `first_violations`, `checks_run`, `checks_failed`, `conflicts`, `blocked`.

## Limits

- The statements run one at a time, each committed in the copy, not as one transaction: leave BEGIN/COMMIT out.
  `chronos migrate` (a folder of files) runs each file in one transaction on the real world.
- The timings are this machine's, on the copy, with nothing else writing: a guide to a slow statement, not a
  promise of how long main takes.
- Run it on a folder no `chronos serve` holds open.
