mod plan;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use plan::{Plan, count, ms};
use postgres::{Client, error::SqlState, types::Json};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{
    io::{ErrorKind, Read, Write},
    path::Path,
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
    a.sort_by(|x, y| x.exec_ms.total_cmp(&y.exec_ms));
    b.sort_by(|x, y| x.exec_ms.total_cmp(&y.exec_ms));
    let range = |v: &[Plan]| (v[0].exec_ms, v[v.len() - 1].exec_ms);
    let (ra, rb) = (range(&a), range(&b));
    let (a, b) = (&a[a.len() / 2], &b[b.len() / 2]);

    println!("{}\n", verdict(a.exec_ms, b.exec_ms, ra, rb, runs));
    let row = |name: &str, x: String, y: String| println!("{name:<16}{x:>20}{y:>20}");
    row("", "old".into(), "new".into());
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
    if a.rows() != b.rows() {
        println!("\nWARNING: the row counts differ, so these queries are not equivalent.");
    }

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
        println!("  None: both queries use the same kinds of steps.");
    }
    for (sign, nodes) in [("-", removed), ("+", added)] {
        for n in nodes {
            println!("  {sign} {:>10}  {}", ms(n.self_ms), printable(&n.label));
        }
    }
    Ok(())
}

/// Only claims a winner when the slowest run of one beats the fastest run of the other.
fn verdict(a: f64, b: f64, ra: (f64, f64), rb: (f64, f64), runs: u32) -> String {
    if runs < 3 {
        return "Too few runs to call a winner; use --runs 3 or more.".into();
    }
    if rb.1 < ra.0 {
        format!("The new query is {:.1}x faster.", a / b)
    } else if ra.1 < rb.0 {
        format!("The new query is {:.1}x slower.", b / a)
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
    // The transaction rolls back when dropped.
    let mut tx = client
        .build_transaction()
        .read_only(!opts.allow_writes)
        .start()
        .map_err(describe)?;
    tx.batch_execute(&format!(
        "SET LOCAL statement_timeout = '{}s'",
        opts.timeout
    ))
    .map_err(describe)?;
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
        assert!(verdict(10.0, 2.0, (9.0, 11.0), (1.0, 3.0), 5).contains("5.0x faster"));
        assert!(verdict(2.0, 10.0, (1.0, 3.0), (9.0, 11.0), 5).contains("5.0x slower"));
        assert!(verdict(10.0, 9.0, (8.0, 12.0), (7.0, 11.0), 5).contains("No clear"));
        assert!(verdict(10.0, 2.0, (10.0, 10.0), (2.0, 2.0), 1).contains("Too few"));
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
