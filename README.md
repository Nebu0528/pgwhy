# pgwhy

[<img alt="github" src="https://img.shields.io/badge/github-Nebu0528/pgwhy-8da0cb?style=for-the-badge&labelColor=555555&logo=github" height="20">](https://github.com/Nebu0528/pgwhy)
[<img alt="crates.io" src="https://img.shields.io/crates/v/pgwhy.svg?style=for-the-badge&color=fc8d62&logo=rust" height="20">](https://crates.io/crates/pgwhy)
[<img alt="postgres 14 to 19" src="https://img.shields.io/badge/postgres-14_to_19-66c2a5?style=for-the-badge&labelColor=555555&logo=postgresql&logoColor=white" height="20">](https://github.com/Nebu0528/pgwhy/blob/main/.github/workflows/ci.yml)
[<img alt="build status" src="https://img.shields.io/github/actions/workflow/status/Nebu0528/pgwhy/ci.yml?branch=main&style=for-the-badge" height="20">](https://github.com/Nebu0528/pgwhy/actions?query=branch%3Amain)

Explains why a Postgres query is slow, and whether a rewrite is really faster.

`pgwhy` runs `EXPLAIN ANALYZE` for you and reads the result, so you don't have to.
See it in action on the [website](https://nebu0528.github.io/pgwhy/).

<img alt="Terminal demo: pgwhy why finds that a slow query reads 40 million rows" src="https://raw.githubusercontent.com/Nebu0528/pgwhy/main/assets/demo.gif" width="800">

## Usage

Tell it which database to use:

```sh
export DATABASE_URL=postgres://user@localhost/mydb
```

A query can be a `.sql` file, a quoted string, or `-` for stdin.

### Why is this query slow?

```console
$ pgwhy why "select * from orders where status='refunded'"
100 rows in 12.68 ms (planning 0.26 ms)
4,129 blocks from Postgres's cache, 0 from outside it (8 kB each)

Where the time goes
   77%     9.77 ms  Parallel Seq Scan on orders
   23%     2.89 ms  Gather

Findings
  [77% of time] Parallel Seq Scan on orders read about 499,998 rows and kept 99.
    Filter: (status = 'refunded'::text)
    An index may help, if it matches the filter as written: an index on x is not used for lower(x).
```

It looks for:

- scans and joins that read many rows and throw most of them away
- large `OFFSET`s that read rows only to skip them
- row estimates that are far off
- sorts and hashes that spill to disk
- steps repeated thousands of times
- slow triggers, including foreign keys without an index
- index-only scans that still visit the table
- missing parallel workers and expensive JIT compilation

If the query takes too long to finish, `why` shows Postgres's estimates instead, and what is
probably slowing it down:

```console
$ pgwhy why "select count(*) from customers where id not in (select customer_id from orders)"
The query did not finish, so these are Postgres's estimates, not measurements.

Where the time probably goes
  100%  Seq Scan on customers

Probable cause
  A subquery goes through Seq Scan on orders again for every row of Seq Scan on customers.
    Rewriting it as a join, or NOT IN as NOT EXISTS, may help.

error: canceling statement due to statement timeout
  Pass --timeout <seconds> to wait longer.
```

### Is my rewrite faster?

<img alt="Terminal demo: pgwhy diff shows that a rewrite of the slow query is 9.8x faster" src="https://raw.githubusercontent.com/Nebu0528/pgwhy/main/assets/diff.gif" width="800">

```console
$ pgwhy diff "select * from orders where user_id+0=42" "select * from orders where user_id=42"
The new query is 405.2x faster.

                                 old                 new
median time                  8.11 ms             0.02 ms
fastest                      8.01 ms             0.02 ms
slowest                      8.31 ms             0.02 ms
8 kB blocks                    4,129                  34
temp blocks                        0                   0
rows                              31                  31

Plan changes
  -    2.26 ms  Gather
  -    5.84 ms  Parallel Seq Scan on orders
  +    0.01 ms  Bitmap Heap Scan on orders
  +    0.00 ms  Bitmap Index Scan using orders_user
```

`diff` warms up each query once, then alternates 5 timed runs of each (change this with
`--runs`). It only names a winner when the timings don't overlap. It warns when the row counts
differ, but matching counts do not prove that the results are the same.

### Would an index help?

<img alt="Terminal demo: pgwhy index shows that an index makes the slow query 2190x faster, then rolls the index back" src="https://raw.githubusercontent.com/Nebu0528/pgwhy/main/assets/index.gif" width="800">

```console
$ pgwhy index "select * from orders where customer_id = 42" "orders (customer_id)"
With the index, the query is 1002.0x faster.

                             without                with
median time                 13.03 ms             0.01 ms
fastest                     12.90 ms             0.01 ms
slowest                     13.19 ms             0.01 ms
8 kB blocks                    6,370                  53
temp blocks                        0                   0
rows                              50                  50

Plan changes
  -    2.09 ms  Gather
  -   10.94 ms  Parallel Seq Scan on orders
  +    0.01 ms  Bitmap Heap Scan on orders
  +    0.00 ms  Bitmap Index Scan using orders_customer_id_idx

The index took 200.65 ms to build and is 6.8 MB. It was rolled back, not kept.
To keep it, run:
  CREATE INDEX CONCURRENTLY ON orders (customer_id);
```

The second part is whatever you would write after `CREATE INDEX ON`, so partial indexes,
expressions and `USING gin` work too. `index` really builds it, times the query with and without
it, and rolls it back. If Postgres would not use the index, it says so.

## Safety

**Your query really runs.** That is how `EXPLAIN ANALYZE` measures it.

- It runs in a read-only transaction that is rolled back, so Postgres refuses any write.
- `--allow-writes` lets `INSERT`, `UPDATE` and `DELETE` run before being rolled back. Sequences
  still advance, triggers fire, and rows stay locked until the run ends.
- Read-only does not block everything. A query can still call functions that act outside the
  transaction, such as `pg_terminate_backend`, if your database user is allowed to.
- `pgwhy index` builds a real index before rolling it back. Until it is done, writes to that table
  have to wait, and the index takes up disk space. Use a copy if the database is busy. Your query
  itself still runs read-only.
- Each run is stopped after 30 seconds. Change this with `--timeout`.

Also worth knowing:

- Put passwords in `DATABASE_URL`, not `--db`. Command-line arguments end up in shell history and
  can be visible to other users on the machine.
- For a remote database, add `?sslmode=require` to the connection string. Without it, the
  connection is unencrypted if the server does not offer TLS.
- Output can include values from your query. Check it before you share it.

## Installation

With Rust 1.88 or newer:

```sh
cargo install pgwhy --locked
```

On Linux you also need the OpenSSL headers and `pkg-config` (`libssl-dev` and `pkg-config` on
Debian and Ubuntu).

## Development

```sh
cargo test
```

The tests in `tests/live.rs` need a Postgres server. They create and drop a schema called
`pgwhy_test`, so point them at a scratch database:

```sh
PGWHY_TEST_DB=postgres://postgres@localhost/scratch cargo test -- --ignored
```

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
