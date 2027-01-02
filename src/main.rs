mod plan;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use plan::{Plan, count, ms};
use postgres::{Client, Transaction, error::SqlState, types::Json};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{
    io::{ErrorKind, Read, Write},
    path::Path,
    time::Instant,
};

/// Like the standard println, but stops quietly when the reader goes away, as in `pgwhy ... | head`.
macro_rules! println {
    ($($arg:tt)*) => {
        match writeln!(std::io::stdout(), $($arg)*) {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => std::process::exit(0),
            result => result.expect("failed printing to stdout"),
        }
    };
}

/// Explains why a Postgres query is slow, and whether a rewrite is really faster.
///
/// Queries are actually executed, in a read-only transaction that is rolled back.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show where a query spends its time and what looks wrong
    Why {
        /// A .sql file, a quoted query, or - for stdin
        query: String,
        #[command(flatten)]
        opts: Opts,
    },
    /// Compare two versions of a query
    Diff {
        /// The current query: a .sql file, a quoted query, or - for stdin
        old: String,
        /// The rewritten query
        new: String,
        /// Timed runs of each query, after one warm-up run each
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
        runs: u32,
        #[command(flatten)]
        opts: Opts,
    },
    /// Test whether an index would speed up a query, without keeping it
    ///
    /// The index is really built, then rolled back. Until then, writes to the table have to wait.
    Index {
        /// A .sql file, a quoted query, or - for stdin
        query: String,
        /// What to index, as in CREATE INDEX ON ..., e.g. "orders (customer_id)"
        index: String,
        /// Timed runs with and without the index, after one warm-up run each
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
        runs: u32,
        #[command(flatten)]
        opts: Opts,
    },
}

#[derive(Args)]
struct Opts {
    /// Connection string, e.g. postgres://user@localhost/mydb
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    db: Option<String>,
    /// Give up on a run after this many seconds
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=86400))]
    timeout: u32,
    /// Allow INSERT/UPDATE/DELETE. They really run, then are rolled back; sequences
    /// still advance, rows stay locked meanwhile, and triggers fire
    #[arg(long)]
    allow_writes: bool,
}

fn main() {
    let result = match Cli::parse().command {
        Command::Why { query, opts } => why(&query, &opts),
        Command::Diff {
            old,
            new,
            runs,
            opts,
        } => diff(&old, &new, runs, &opts),
        Command::Index {
            query,
            index,
            runs,
            opts,
        } => try_index(&query, &index, runs, &opts),
    };
    if let Err(e) = result {
        eprintln!("error: {}", printable(&format!("{e:#}")));
        std::process::exit(1);
    }
}

fn why(query: &str, opts: &Opts) -> Result<()> {
    let sql = read_sql(query)?;
    let mut client = connect(opts)?;
    let p = match run(&mut client, &sql, opts, true) {
        Err(e) if e.is::<TimedOut>() => {
            // The timeout is still the result; the estimates are only a hint at the cause.
            if let Ok(p) = run(&mut client, &sql, opts, false) {
                print_estimates(&p);
            }
            return Err(e);
        }
        p => p?,
    };
    let triggers = p.trigger_ms();

    println!(
        "{} rows in {} (planning {})",
        count(p.rows()),
        ms(p.exec_ms),
        ms(p.planning_ms)
    );
    println!("{}", buffers(&p));

    println!("\nWhere the time goes");
    let mut steps: Vec<_> = p
        .nodes
        .iter()
        .map(|n| (n.self_ms, n.label.as_str()))
        .collect();
    if triggers > 0.0 {
        steps.push((triggers, "Triggers"));
    }
    steps.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (time, label) in steps.into_iter().take(5) {
        println!(
            "  {:>3.0}%  {:>10}  {}",
            p.pct(time),
            ms(time),
            printable(label)
        );
    }

    let findings = p.findings();
    println!("\nFindings");
    if findings.is_empty() {
        println!("  Nothing stands out.");
    }
    for f in findings {
        println!("  {}", printable(&f));
    }
    Ok(())
}

fn print_estimates(p: &Plan) {
    println!("The query did not finish, so these are Postgres's estimates, not measurements.");
    println!("\nWhere the time probably goes");
    for (pct, label) in p.costliest().into_iter().take(5) {
        println!("  {pct:>3.0}%  {}", printable(label));
    }
    let repeats = p.repeats();
    if !repeats.is_empty() {
        println!("\nProbable cause");
    }
    for r in repeats {
        println!("  {}", printable(&r));
    }
    println!();
}

fn diff(old: &str, new: &str, runs: u32, opts: &Opts) -> Result<()> {
    if old == "-" && new == "-" {
        bail!("only one query can come from stdin");
    }
    let (old, new) = (read_sql(old)?, read_sql(new)?);
    let mut client = connect(opts)?;
    let (mut a, mut b) = (Vec::new(), Vec::new());
    // Alternate, so load on the server affects both queries alike.
    for i in 0..=runs {
        let pa = run(&mut client, &old, opts, true).context("old query")?;
        let pb = run(&mut client, &new, opts, true).context("new query")?;
        if i > 0 {
            a.push(pa);
            b.push(pb);
        }
    }
    let (rows_a, rows_b) = (a[0].rows(), b[0].rows());
    compare(a, b, "The new query is", ["old", "new"]);
    if rows_a != rows_b {
        println!("\nWARNING: the row counts differ, so these queries are not equivalent.");
    }
    Ok(())
}

fn try_index(query: &str, index: &str, runs: u32, opts: &Opts) -> Result<()> {
    let sql = read_sql(query)?;
    let index = index.trim().trim_end_matches(';');
    let mut client = connect(opts)?;

    // The index goes first, so a typo in it shows up before any slow runs.
    let mut tx = begin(&mut client, opts, false)?;
    // A waiting CREATE INDEX makes later writes queue up behind it, so don't wait for long.
    tx.batch_execute("SET LOCAL lock_timeout = '3s'")
        .map_err(describe)?;
    let create = tx
        .prepare(&format!("CREATE INDEX ON {index}"))
        .map_err(describe)
        .context("index")?;
    let start = Instant::now();
    tx.execute(&create, &[])
        .map_err(describe)
        .context("building the index")?;
    let build_ms = start.elapsed().as_secs_f64() * 1000.0;
    // A partitioned table gets one index per partition.
    let created = tx
        .query(
            "SELECT c.relname::text, i.indcheckxmin, c.relkind = 'I', pg_relation_size(c.oid)
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
             WHERE c.xmin = pg_current_xact_id()::xid",
            &[],
        )
        .map_err(describe)?;
    if created.iter().any(|r| r.get(1)) {
        bail!(
            "the table was updated too recently for Postgres to use a new index on it\n  Try again once older transactions have finished."
        );
    }
    tx.batch_execute("SET LOCAL lock_timeout = 0")
        .map_err(describe)?;
    if !opts.allow_writes {
        // Postgres does not let the query switch this back.
        tx.batch_execute("SET TRANSACTION READ ONLY")
            .map_err(describe)?;
    }

    let names: Vec<String> = created.iter().map(|r| r.get(0)).collect();
    let plan = explain(tx.transaction().map_err(describe)?, &sql, false)?;
    if !plan.uses_index(&names) {
        println!("Postgres would not use this index for this query, so it would not help.");
        println!(
            "  It may not match the filter as written, the filter may keep too many rows, or the table may be small."
        );
        return Ok(());
    }
    let with = time_trial(tx, &sql, runs).context("query with the index")?;
    let faster = compare_trial(&mut client, &sql, with, "the index", runs, opts)?;

    let bytes: i64 = created.iter().map(|r| r.get::<_, i64>(3)).sum();
    println!(
        "\nThe index took {} to build and is {:.1} MB. It was rolled back, not kept.",
        ms(build_ms),
        bytes as f64 / 1048576.0
    );
    if faster {
        // Postgres cannot do it concurrently on a partitioned table.
        let how = if created.iter().any(|r| r.get(2)) {
            ""
        } else {
            " CONCURRENTLY"
        };
        println!(
            "To keep it, run:\n  CREATE INDEX{how} ON {};",
            printable(index)
        );
    }
    Ok(())
}

/// Times the query with the change made in `tx`, then rolls the change back.
fn time_trial(mut tx: Transaction, sql: &str, runs: u32) -> Result<Vec<Plan>> {
    let mut with = Vec::new();
    for i in 0..=runs {
        // Each run gets a savepoint, so a write does not change what the next run sees.
        let p = explain(tx.transaction().map_err(describe)?, sql, true)?;
        if i > 0 {
            with.push(p);
        }
    }
    tx.rollback().map_err(describe)?;
    Ok(with)
}

/// Times the query without the change and prints the comparison with the runs from `time_trial`.
/// Returns whether the change, called `name` in the output, makes the query clearly faster.
fn compare_trial(
    client: &mut Client,
    sql: &str,
    mut with: Vec<Plan>,
    name: &str,
    runs: u32,
    opts: &Opts,
) -> Result<bool> {
    let mut without = Vec::new();
    for i in 0..=runs {
        match run(client, sql, opts, true) {
            // Often the reason for wanting the change in the first place.
            Err(e) if e.is::<TimedOut>() => {
                with.sort_by(|x, y| x.exec_ms.total_cmp(&y.exec_ms));
                println!(
                    "With {name}, the query takes {}. Without it, it did not finish in {} s.",
                    ms(with[with.len() / 2].exec_ms),
                    opts.timeout
                );
                return Ok(true);
            }
            p if i > 0 => without.push(p?),
            p => drop(p?),
        }
    }
    let subject = format!("With {name}, the query is");
    Ok(compare(without, with, &subject, ["without", "with"]))
}

/// Prints both sets of runs next to each other. Returns whether `b` is clearly faster.
fn compare(mut a: Vec<Plan>, mut b: Vec<Plan>, subject: &str, names: [&str; 2]) -> bool {
    let runs = a.len();
    a.sort_by(|x, y| x.exec_ms.total_cmp(&y.exec_ms));
    b.sort_by(|x, y| x.exec_ms.total_cmp(&y.exec_ms));
    let range = |v: &[Plan]| (v[0].exec_ms, v[v.len() - 1].exec_ms);
    let (ra, rb) = (range(&a), range(&b));
    let (a, b) = (&a[a.len() / 2], &b[b.len() / 2]);

    println!("{}\n", verdict(subject, a.exec_ms, b.exec_ms, ra, rb, runs));
    let row = |name: &str, x: String, y: String| println!("{name:<16}{x:>20}{y:>20}");
    row("", names[0].into(), names[1].into());
    row("median time", ms(a.exec_ms), ms(b.exec_ms));
    row("fastest", ms(ra.0), ms(rb.0));
    row("slowest", ms(ra.1), ms(rb.1));
    row(
        "8 kB blocks",
        count(a.buffers_hit() + a.buffers_read()),
        count(b.buffers_hit() + b.buffers_read()),
    );
    row(
        "temp blocks",
        count(a.temp_blocks()),
        count(b.temp_blocks()),
    );
    row("rows", count(a.rows()), count(b.rows()));

    println!("\nPlan changes");
    let mut added: Vec<_> = b.nodes.iter().collect();
    let mut removed = Vec::new();
    for n in &a.nodes {
        match added.iter().position(|m| m.label == n.label) {
            Some(i) => drop(added.remove(i)),
            None => removed.push(n),
        }
    }
    if removed.is_empty() && added.is_empty() {
        println!("  None: both use the same kinds of steps.");
    }
    for (sign, nodes) in [("-", removed), ("+", added)] {
        for n in nodes {
            println!("  {sign} {:>10}  {}", ms(n.self_ms), printable(&n.label));
        }
    }
    runs >= MIN_RUNS && rb.1 < ra.0
}

/// Fewer runs than this say too little about how much the timings vary.
const MIN_RUNS: usize = 3;

/// Only claims a winner when the slowest run of one beats the fastest run of the other.
fn verdict(subject: &str, a: f64, b: f64, ra: (f64, f64), rb: (f64, f64), runs: usize) -> String {
    if runs < MIN_RUNS {
        return "Too few runs to call a winner; use --runs 3 or more.".into();
    }
    if rb.1 < ra.0 {
        format!("{subject} {:.1}x faster.", a / b)
    } else if ra.1 < rb.0 {
        format!("{subject} {:.1}x slower.", b / a)
    } else {
        "No clear difference in time: the runs overlap.".into()
    }
}

fn buffers(p: &Plan) -> String {
    format!(
        "{} blocks from Postgres's cache, {} from outside it (8 kB each)",
        count(p.buffers_hit()),
        count(p.buffers_read())
    )
}

/// Names and messages come from the database, and could carry terminal control codes.
fn printable(s: &str) -> String {
    s.replace(|c: char| c.is_control() && !matches!(c, '\n' | '\t'), "?")
}

fn read_sql(arg: &str) -> Result<String> {
    let sql = if arg == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        s
    } else if Path::new(arg).exists() {
        // Not is_file, which is false for `<(command)`.
        std::fs::read_to_string(arg).with_context(|| format!("reading {arg}"))?
    } else if arg.contains(char::is_whitespace) && !arg.ends_with(".sql") {
        arg.to_string()
    } else {
        bail!("no such file: {arg}");
    };
    if sql.trim().is_empty() {
        bail!("the query is empty");
    }
    Ok(sql)
}

fn connect(opts: &Opts) -> Result<Client> {
    let db = opts.db.as_deref().context(
        "no database given\n  Set DATABASE_URL or pass --db, e.g. postgres://user@localhost/mydb",
    )?;
    let tls = postgres_native_tls::MakeTlsConnector::new(native_tls::TlsConnector::new()?);
    Client::connect(db, tls)
        .map_err(describe)
        .context("could not connect")
}

/// Without `analyze` the query is only planned, not executed.
fn run(client: &mut Client, sql: &str, opts: &Opts, analyze: bool) -> Result<Plan> {
    // Postgres itself enforces read-only, so there is no need to guess what a query does.
    explain(begin(client, opts, !opts.allow_writes)?, sql, analyze)
}

/// The transaction rolls back when dropped.
fn begin<'a>(client: &'a mut Client, opts: &Opts, read_only: bool) -> Result<Transaction<'a>> {
    let mut tx = client
        .build_transaction()
        .read_only(read_only)
        .start()
        .map_err(describe)?;
    tx.batch_execute(&format!(
        "SET LOCAL statement_timeout = '{}s'",
        opts.timeout
    ))
    .map_err(describe)?;
    Ok(tx)
}

/// Rolls back `tx`, along with anything the query did.
fn explain(mut tx: Transaction, sql: &str, analyze: bool) -> Result<Plan> {
    // Postgres refuses to prepare more than one statement at a time. That is what stops
    // "SELECT 1; COMMIT; DROP ..." from escaping the transaction.
    let explain = tx
        .prepare(&format!(
            "EXPLAIN (ANALYZE {analyze}, BUFFERS {analyze}, FORMAT JSON) {sql}"
        ))
        .map_err(describe)?;
    if !explain.params().is_empty() {
        bail!("the query has placeholders like $1; replace them with real values");
    }
    let row = tx.query_one(&explain, &[]).map_err(describe)?;
    let Json(raw) = row.try_get::<_, Json<Box<RawValue>>>(0).map_err(describe)?;
    tx.rollback().map_err(describe)?;
    // By default serde_json gives up on plans about 60 steps deep.
    let mut json = serde_json::Deserializer::from_str(raw.get());
    json.disable_recursion_limit();
    Plan::parse(&Value::deserialize(&mut json)?)
}

#[derive(Debug)]
struct TimedOut(String);

impl std::error::Error for TimedOut {}

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}\n  Pass --timeout <seconds> to wait longer.", self.0)
    }
}

fn describe(e: postgres::Error) -> anyhow::Error {
    let Some(db) = e.as_db_error() else {
        let untrusted = e.to_string().contains("TLS handshake");
        let e = anyhow::Error::from(e);
        return if untrusted {
            anyhow!(
                "{e:#}\n  If this is a local server with a self-signed certificate, add ?sslmode=disable to the connection string."
            )
        } else {
            e
        };
    };
    let hint = match *db.code() {
        SqlState::READ_ONLY_SQL_TRANSACTION => {
            "\n  Pass --allow-writes to run it and roll it back."
        }
        SqlState::LOCK_NOT_AVAILABLE => {
            "\n  Something else is writing to the table. Try again when it is less busy."
        }
        SqlState::QUERY_CANCELED => return TimedOut(db.message().into()).into(),
        _ => "",
    };
    anyhow!("{}{hint}", db.message())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_needs_separate_ranges() {
        assert!(verdict("It is", 10.0, 2.0, (9.0, 11.0), (1.0, 3.0), 5).contains("5.0x faster"));
        assert!(verdict("It is", 2.0, 10.0, (1.0, 3.0), (9.0, 11.0), 5).contains("5.0x slower"));
        assert!(verdict("It is", 10.0, 9.0, (8.0, 12.0), (7.0, 11.0), 5).contains("No clear"));
        assert!(verdict("It is", 10.0, 2.0, (10.0, 10.0), (2.0, 2.0), 1).contains("Too few"));
    }

    #[test]
    fn strips_terminal_codes() {
        assert_eq!(printable("a\x1b[31mb\x07\u{9b}\n\tc"), "a?[31mb??\n\tc");
    }

    #[test]
    fn clap_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
