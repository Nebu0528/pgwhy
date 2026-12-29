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

    let left: i64 = client
        .query_one("SELECT count(*) FROM pgwhy_test.orders", &[])
        .unwrap()
        .get(0);
    assert_eq!(left, 200_000, "a rolled-back write changed the table");
    client
        .batch_execute("DROP SCHEMA pgwhy_test CASCADE")
        .unwrap();
}
