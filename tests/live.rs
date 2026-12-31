//! Runs the real binary against a real server. See "Development" in the README.

use postgres::{Client, NoTls};
use std::process::{Command, Stdio};

fn pgwhy(db: &str, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_pgwhy"))
        .args(args)
        .env("DATABASE_URL", db)
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8(text).unwrap())
}

// One test, because every check shares the same tables.
#[test]
#[ignore = "needs a Postgres server in PGWHY_TEST_DB"]
fn live() {
    // Deliberately not DATABASE_URL, which may point at something that matters.
    let db = std::env::var("PGWHY_TEST_DB").expect("set PGWHY_TEST_DB");
    let mut client = Client::connect(&db, NoTls).unwrap();
    client
        .batch_execute(
            "DROP SCHEMA IF EXISTS pgwhy_test CASCADE;
             CREATE SCHEMA pgwhy_test;
             CREATE TABLE pgwhy_test.orders AS
                 SELECT g AS id, g % 1000 AS user_id, g % 7 AS total FROM generate_series(1, 200000) g;
             CREATE INDEX ON pgwhy_test.orders (user_id);
             ANALYZE pgwhy_test.orders;",
        )
        .unwrap();

    let ok = |args: &[&str], expected: &[&str]| {
        let (success, out) = pgwhy(&db, args);
        assert!(success, "{args:?} failed:\n{out}");
        for e in expected {
            assert!(out.contains(e), "{args:?}: no {e:?} in:\n{out}");
        }
    };
    let fails = |args: &[&str], expected: &str| {
        let (success, out) = pgwhy(&db, args);
        assert!(!success, "{args:?} should have failed:\n{out}");
        assert!(
            out.contains(expected),
            "{args:?}: no {expected:?} in:\n{out}"
        );
    };

    let slow = "select * from pgwhy_test.orders where user_id + 0 = 42";
    let fast = "select * from pgwhy_test.orders where user_id = 42";
    ok(
        &["why", slow],
        &["200 rows in", "Seq Scan on orders read about", "Filter: "],
    );
    ok(
        &["diff", slow, fast],
        &["x faster", "Seq Scan on orders", "using orders_user_id_idx"],
    );
    ok(
        &["diff", slow, "select 1"],
        &["WARNING: the row counts differ"],
    );
    // Rows and InitPlans are reported differently from Postgres 17 and 18 on.
    ok(
        &[
            "why",
            "with t as materialized (select user_id, sum(total) s from pgwhy_test.orders group by 1)
             select * from t where s > (select avg(total) from pgwhy_test.orders)",
        ],
        &["1,000 rows in", "Seq Scan on orders"],
    );

    let delete = "delete from pgwhy_test.orders";
    fails(&["why", delete], "--allow-writes");
    ok(&["why", "--allow-writes", delete], &["Delete on orders"]);
    fails(
        &[
            "why",
            "--allow-writes",
            "select 1; commit; drop table pgwhy_test.orders",
        ],
        "multiple commands",
    );
    fails(
        &["why", "select * from pgwhy_test.orders where id = $1"],
        "placeholders",
    );
    fails(
        &["why", "--timeout", "1", "select pg_sleep(5)"],
        "--timeout",
    );

    // The reader is gone before there is anything to print, as with `| head`.
    let mut child = Command::new(env!("CARGO_BIN_EXE_pgwhy"))
        .args(["why", "select pg_sleep(0.2)"])
        .env("DATABASE_URL", &db)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    assert!(child.wait().unwrap().success());

    let joins: String = (0..200)
        .map(|i| format!(" left join lateral (select t.x + 1 as y{i} offset 0) s{i} on true"))
        .collect();
    ok(
        &["why", &format!("select * from (select 1 as x) t{joins}")],
        &["1 rows in"],
    );

    // Too slow to finish, so it falls back to estimates. The subquery cannot be hashed.
    fails(
        &[
            "why",
            "--timeout",
            "1",
            "select count(*) from pgwhy_test.orders a where total >
            (select avg(total) from pgwhy_test.orders b where b.user_id + 0 = a.id)",
        ],
        "A subquery goes through Seq Scan on orders again for every row of",
    );
    // This subquery is hashed, so it runs once and is not to blame.
    let (_, out) = pgwhy(
        &db,
        &[
            "why",
            "--timeout",
            "1",
            "select pg_sleep(1) from pgwhy_test.orders
        where user_id in (select id from pgwhy_test.orders where id < 9) or id = 1",
        ],
    );
    assert!(
        out.contains("Postgres's estimates") && !out.contains("Probable cause"),
        "{out}"
    );

    let by_id = "select * from pgwhy_test.orders where id = 42";
    ok(
        &["index", by_id, "pgwhy_test.orders (id);"],
        &[
            "With the index, the query is",
            "x faster",
            "using orders_id_idx",
            "CREATE INDEX CONCURRENTLY ON pgwhy_test.orders (id);",
        ],
    );
    ok(
        &["index", by_id, "pgwhy_test.orders (total)"],
        &["would not use this index"],
    );
    fails(&["index", by_id, "pgwhy_test.orders (nope)"], "nope");
    fails(
        &["index", by_id, "pgwhy_test.orders (id); commit"],
        "multiple commands",
    );
    // Building the index needs a writable transaction, but the query must not get one.
    let delete = "delete from pgwhy_test.orders where id = 42 returning id";
    fails(
        &["index", delete, "pgwhy_test.orders (id)"],
        "--allow-writes",
    );
    fails(
        &[
            "index",
            "select set_config('transaction_read_only', 'off', true) from pgwhy_test.orders where id = 42",
            "pgwhy_test.orders (id)",
        ],
        "read-write mode",
    );
    // Every run has to find the row again, or the row counts would drop to 0.
    let (_, out) = pgwhy(
        &db,
        &["index", "--allow-writes", delete, "pgwhy_test.orders (id)"],
    );
    let rows = out.lines().find(|l| l.starts_with("rows")).expect(&out);
    assert_eq!(
        rows.split_whitespace().collect::<Vec<_>>(),
        ["rows", "1", "1"]
    );
    ok(
        &[
            "index",
            "--timeout",
            "3",
            "--runs",
            "1",
            "select count(*) from pgwhy_test.orders a where user_id < 100 and total >=
            (select avg(total) from pgwhy_test.orders b where b.id = a.id)",
            "pgwhy_test.orders (id)",
        ],
        &["did not finish in 3 s", "To keep it"],
    );

    client
        .batch_execute(
            "CREATE TABLE pgwhy_test.parts (id int, day int) PARTITION BY LIST (day);
             CREATE TABLE pgwhy_test.p1 PARTITION OF pgwhy_test.parts FOR VALUES IN (1);
             CREATE TABLE pgwhy_test.p2 PARTITION OF pgwhy_test.parts FOR VALUES IN (2);
             INSERT INTO pgwhy_test.parts SELECT g, 1 + g % 2 FROM generate_series(1, 100000) g;
             ANALYZE pgwhy_test.parts;
             CREATE TABLE pgwhy_test.busy WITH (fillfactor = 50, autovacuum_enabled = off) AS
                 SELECT g AS id FROM generate_series(1, 50000) g;
             ANALYZE pgwhy_test.busy;",
        )
        .unwrap();
    ok(
        &[
            "index",
            "select * from pgwhy_test.parts where id = 42",
            "pgwhy_test.parts (id)",
        ],
        &["x faster", "CREATE INDEX ON pgwhy_test.parts (id);"],
    );

    // Postgres ignores a new index while an older transaction can still see a replaced row.
    let on_busy = [
        "index",
        "select * from pgwhy_test.busy where id = 42",
        "pgwhy_test.busy (id)",
    ];
    let mut other = Client::connect(&db, NoTls).unwrap();
    other
        .batch_execute(
            "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1 FROM pgwhy_test.busy LIMIT 1",
        )
        .unwrap();
    client
        .batch_execute("UPDATE pgwhy_test.busy SET id = -id WHERE id = 7")
        .unwrap();
    fails(&on_busy, "updated too recently");
    other.batch_execute("ROLLBACK").unwrap();
    ok(&on_busy, &["x faster"]);
    other
        .batch_execute("BEGIN; LOCK TABLE pgwhy_test.busy IN ROW EXCLUSIVE MODE")
        .unwrap();
    fails(&on_busy, "Something else is writing to the table");
    drop(other);

    let indexes: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_indexes WHERE schemaname = 'pgwhy_test'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(indexes, 1, "a trial index was kept");

    let left: i64 = client
        .query_one("SELECT count(*) FROM pgwhy_test.orders", &[])
        .unwrap()
        .get(0);
    assert_eq!(left, 200_000, "a rolled-back write changed the table");
    client
        .batch_execute("DROP SCHEMA pgwhy_test CASCADE")
        .unwrap();
}
