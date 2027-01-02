//! Turns `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)` output into timed nodes and findings.

use anyhow::{Context, Result};
use serde_json::Value;

pub struct Plan {
    /// Pre-order: a parent always comes before its children.
    pub nodes: Vec<Node>,
    pub exec_ms: f64,
    pub planning_ms: f64,
    raw: Value,
}

pub struct Node {
    pub label: String,
    /// Wall time in this node and everything below it, across all loops.
    pub total_ms: f64,
    /// Wall time in this node alone.
    pub self_ms: f64,
    kind: String,
    parent: Option<usize>,
    loops: f64,
    /// The parent may stop reading this node early, so a low row count is not a bad estimate.
    may_stop_early: bool,
    raw: Value,
}

impl Node {
    fn num(&self, key: &str) -> f64 {
        num(&self.raw, key)
    }
    fn text(&self, key: &str) -> &str {
        text(&self.raw, key)
    }
}

fn num(v: &Value, key: &str) -> f64 {
    v[key].as_f64().unwrap_or(0.0)
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

impl Plan {
    pub fn parse(json: &Value) -> Result<Plan> {
        let raw = json.get(0).context("empty EXPLAIN output")?.clone();
        let root = raw.get("Plan").context("EXPLAIN output has no plan")?;
        let mut nodes = Vec::new();
        walk(root, None, 1.0, 1.0, false, &mut nodes);
        set_self_times(&mut nodes);
        Ok(Plan {
            nodes,
            exec_ms: num(&raw, "Execution Time"),
            planning_ms: num(&raw, "Planning Time"),
            raw,
        })
    }

    pub fn uses_index(&self, names: &[String]) -> bool {
        self.nodes
            .iter()
            .any(|n| names.iter().any(|i| n.raw["Index Name"] == i.as_str()))
    }

    pub fn rows(&self) -> f64 {
        self.nodes[0].num("Actual Rows")
    }
    pub fn buffers_hit(&self) -> f64 {
        self.nodes[0].num("Shared Hit Blocks")
    }
    pub fn buffers_read(&self) -> f64 {
        self.nodes[0].num("Shared Read Blocks")
    }
    pub fn temp_blocks(&self) -> f64 {
        self.nodes[0].num("Temp Read Blocks") + self.nodes[0].num("Temp Written Blocks")
    }
    /// Triggers run outside the plan's nodes, so no node's time includes them.
    pub fn trigger_ms(&self) -> f64 {
        self.raw["Triggers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| num(t, "Time"))
            .sum()
    }
    /// Share of execution time, 0-100.
    pub fn pct(&self, ms: f64) -> f64 {
        if self.exec_ms > 0.0 {
            (100.0 * ms / self.exec_ms).min(100.0)
        } else {
            0.0
        }
    }

    fn children(&self, i: usize) -> impl Iterator<Item = &Node> {
        self.nodes.iter().filter(move |c| c.parent == Some(i))
    }

    /// Each node's own share of the estimated cost, 0-100. Works without ANALYZE.
    fn cost_shares(&self) -> Vec<f64> {
        let cost = |i: usize| self.nodes[i].num("Total Cost");
        let mut scale = vec![1.0; self.nodes.len()];
        let mut own = vec![cost(0); self.nodes.len()];
        for i in 1..self.nodes.len() {
            let p = self.nodes[i].parent.unwrap_or(0);
            // A Limit's child is priced as if it ran to the end.
            let part = if self.nodes[p].kind == "Limit" {
                (cost(p) / cost(i)).min(1.0)
            } else {
                1.0
            };
            scale[i] = scale[p] * part;
            own[i] = cost(i) * scale[i];
            own[p] -= own[i];
        }
        own.iter()
            .map(|c| (100.0 * c / cost(0)).clamp(0.0, 100.0))
            .collect()
    }

    /// The most expensive steps by estimate, biggest first.
    pub fn costliest(&self) -> Vec<(f64, &str)> {
        let labels = self.nodes.iter().map(|n| n.label.as_str());
        let mut steps: Vec<_> = self
            .cost_shares()
            .into_iter()
            .zip(labels)
            .filter(|s| s.0 >= 1.0)
            .collect();
        steps.sort_by(|a, b| b.0.total_cmp(&a.0));
        steps
    }

    /// The step that reads a table, at or below `i`, rather than a Materialize or Memoize on top.
    fn table_under(&self, i: usize) -> &Node {
        self.nodes
            .iter()
            .enumerate()
            .skip(i)
            .take_while(|(j, m)| *j == i || m.parent >= Some(i))
            .find(|(_, m)| m.raw["Relation Name"].is_string())
            .map_or(&self.nodes[i], |(_, m)| m)
    }

    /// Expensive steps that go through a table again for every row of another step.
    pub fn repeats(&self) -> Vec<String> {
        let shares = self.cost_shares();
        let mut found = Vec::new();
        for (i, n) in self.nodes.iter().enumerate() {
            // The parent's cost includes the repeats; a child is priced for one run.
            let Some(p) = n.parent.filter(|&p| shares[p] >= 25.0) else {
                continue;
            };
            let parent = &self.nodes[p];
            let table = self.table_under(i);
            let label = &table.label;
            let rel = n.text("Parent Relationship");
            if rel == "Inner" && parent.kind == "Nested Loop" {
                let outer = self.children(p).next().map_or(0.0, |o| o.num("Plan Rows"));
                if outer >= 1000.0 {
                    found.push(format!(
                        "The join goes through {label} at least {} times, once per row of its other side.\n    Joining on equal columns, or an index on the inner table, may help.",
                        count(outer)
                    ));
                }
            // A hashed subquery runs only once.
            } else if rel == "SubPlan"
                && !parent
                    .raw
                    .to_string()
                    .contains(&format!("hashed {})", n.text("Subplan Name")))
            {
                // With a filter, it looks up something different for each row.
                let hint = if table.raw["Filter"].is_string() {
                    "An index on the columns it filters by may help, or rewriting it as a join."
                } else {
                    "Rewriting it as a join, or NOT IN as NOT EXISTS, may help."
                };
                found.push(format!(
                    "A subquery goes through {label} again for every row of {}.\n    {hint}",
                    parent.label
                ));
            }
        }
        found
    }

    /// Things worth looking at, biggest share of the runtime first.
    pub fn findings(&self) -> Vec<String> {
        let mut found: Vec<(f64, String)> = Vec::new();
        for (i, n) in self.nodes.iter().enumerate().filter(|(_, n)| n.loops > 0.0) {
            let label = &n.label;
            let mut add = |ms: f64, msg: String| found.push((ms, msg));

            let kept = n.num("Actual Rows") * n.loops;
            let dropped = n.num("Rows Removed by Filter") * n.loops;
            let scanned = kept + dropped;
            if scanned >= 10_000.0
                && dropped / scanned >= 0.95
                && n.raw["Relation Name"].is_string()
            {
                let filter = n.text("Filter");
                let hint = if n.kind != "Seq Scan" {
                    "The index finds too many rows; adding the filtered columns to it may help."
                } else if filter.contains("~~ '%") || filter.contains("~~* '%") {
                    "A normal index cannot search for LIKE '%...'; a trigram index (pg_trgm) can."
                } else {
                    "An index may help, if it matches the filter as written: an index on x is not used for lower(x)."
                };
                // Averages under half a row per loop are reported as 0 before Postgres 18.
                let kept_text = if kept == 0.0 && n.loops > 1.0 {
                    format!("at most {}", count((n.loops / 2.0).floor()))
                } else {
                    count(kept)
                };
                add(
                    n.self_ms,
                    format!(
                        "{label} read about {} rows and kept {}.\n    Filter: {}\n    {hint}",
                        count(scanned),
                        kept_text,
                        n.text("Filter")
                    ),
                );
            }

            let dropped = n.num("Rows Removed by Join Filter") * n.loops;
            if dropped >= 100_000.0 && dropped > kept * 10.0 {
                add(
                    n.self_ms,
                    format!(
                        "{label} compared and discarded about {} row pairs.\n    Join filter: {}\n    An equality join condition or an index on the inner table may help.",
                        count(dropped),
                        n.text("Join Filter")
                    ),
                );
            }

            if n.kind == "Limit" {
                let read: f64 = self
                    .children(i)
                    .map(|c| c.num("Actual Rows") * c.loops)
                    .sum();
                if read >= 10_000.0 && read >= kept * 10.0 {
                    add(
                        n.total_ms,
                        format!(
                            "OFFSET read {} rows to return {}.\n    Later pages get slower. Filtering on the last value seen (WHERE x > last ORDER BY x) avoids the skipping.",
                            count(read),
                            count(kept)
                        ),
                    );
                }
            }

            // Only report where a bad estimate starts, not every node it spreads to.
            let child_is_off = self.children(i).any(|c| misestimate(c).is_some());
            let is_join = |n: &Node| n.kind == "Nested Loop" || n.kind.ends_with("Join");
            let hint = if let Some(rel) = n.raw["Relation Name"].as_str() {
                Some(format!(
                    "Try ANALYZE {rel}; if that changes nothing, see CREATE STATISTICS."
                ))
            } else if is_join(n) {
                Some(
                    "The joined columns may be skewed or related in a way the planner cannot see."
                        .into(),
                )
            } else if std::iter::successors(n.parent, |&p| self.nodes[p].parent)
                .any(|p| is_join(&self.nodes[p]))
            {
                Some("Postgres keeps no statistics on this step. If the joins above it are slow, try putting its rows in a temporary table and running ANALYZE on that.".into())
            } else {
                // Nothing to act on: no statistics to fix, and no join choice that depends on it.
                None
            };
            if let (Some(factor), Some(hint), false) = (misestimate(n), hint, child_is_off) {
                add(
                    n.total_ms,
                    format!(
                        "{label}: planner expected {} rows, got {} ({factor:.0}x off).\n    {hint}",
                        count(n.num("Plan Rows")),
                        count(n.num("Actual Rows"))
                    ),
                );
            }

            let workers = || n.raw["Workers"].as_array().into_iter().flatten();
            let disk_kb: f64 = std::iter::once(&n.raw)
                .chain(workers())
                .map(|v| {
                    let sort = if text(v, "Sort Space Type") == "Disk" {
                        num(v, "Sort Space Used")
                    } else {
                        0.0
                    };
                    sort + num(v, "Disk Usage")
                })
                .sum();
            if disk_kb > 0.0 {
                add(
                    n.self_ms,
                    format!(
                        "{label} spilled {:.1} MB to disk.\n    A higher work_mem would keep it in memory.",
                        disk_kb / 1024.0
                    ),
                );
            } else if n.num("Hash Batches") > 1.0 {
                // The join does the re-reading, so weigh this by the join's time.
                let ms = n
                    .parent
                    .map_or(n.self_ms, |p| self.nodes[p].self_ms + n.self_ms);
                add(
                    ms,
                    format!(
                        "{label} did not fit in memory and was split into {} batches on disk.\n    A higher work_mem would keep it in memory.",
                        count(n.num("Hash Batches"))
                    ),
                );
            }

            let rel = n.text("Parent Relationship");
            let repeated = rel == "SubPlan"
                || (rel == "Inner"
                    && n.parent
                        .is_some_and(|p| self.nodes[p].kind == "Nested Loop"));
            if repeated && n.loops >= 1000.0 && self.pct(n.total_ms) >= 25.0 {
                let hint = if rel == "SubPlan" {
                    "It runs once per outer row; a join that reads the table once may be cheaper."
                } else {
                    "It runs once per row of the other side of the join. Filtering or grouping those rows before joining may help."
                };
                add(
                    n.total_ms,
                    format!(
                        "{} was checked for {} rows, {} in total.\n    {hint}",
                        self.table_under(i).label,
                        count(n.loops),
                        ms(n.total_ms)
                    ),
                );
            }

            let fetches = n.num("Heap Fetches");
            if fetches >= 1000.0 && fetches > kept * 0.1 {
                add(
                    n.self_ms,
                    format!(
                        "{label} still visited the table {} times.\n    VACUUM {} would let it answer from the index alone.",
                        count(fetches),
                        n.text("Relation Name")
                    ),
                );
            }

            let (planned, launched) = (n.num("Workers Planned"), n.num("Workers Launched"));
            if launched < planned {
                add(
                    n.total_ms,
                    format!(
                        "{label} got {launched} of {planned} parallel workers.\n    The server was short on workers, so this timing may not be typical."
                    ),
                );
            }
        }

        // Neither of these shows up in any node's time.
        let jit = num(&self.raw["JIT"]["Timing"], "Total");
        if self.pct(jit) >= 25.0 {
            found.push((
                jit,
                format!(
                    "JIT compilation took {}.\n    Compare with SET jit = off.",
                    ms(jit)
                ),
            ));
        }
        for t in self.raw["Triggers"].as_array().into_iter().flatten() {
            let time = num(t, "Time");
            if self.pct(time) >= 10.0 {
                let name = match text(t, "Constraint Name") {
                    "" => text(t, "Trigger Name"),
                    c => c,
                };
                found.push((time, format!(
                    "Trigger {name} took {} over {} calls.\n    For a foreign key, check that the referencing column is indexed.",
                    ms(time), count(num(t, "Calls"))
                )));
            }
        }

        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        found
            .into_iter()
            .filter(|(ms, _)| self.pct(*ms) >= 5.0)
            .map(|(ms, msg)| format!("[{:.0}% of time] {msg}", self.pct(ms)))
            .collect()
    }
}

fn walk(
    v: &Value,
    parent: Option<usize>,
    procs: f64,
    min_procs: f64,
    may_stop_early: bool,
    out: &mut Vec<Node>,
) {
    let loops = num(v, "Actual Loops");
    // Times are averages per loop, and loops are summed over parallel processes.
    // Dividing by the processes that took part turns the sum back into wall time.
    // `min_procs` is for Parallel Append, whose children share the processes out: a child
    // that ran in 2 of 3 took up only part of the time all 3 were busy.
    let total_ms = num(v, "Actual Total Time") * loops / procs.min(loops).max(min_procs);
    let kind = text(v, "Node Type").to_string();
    let mut raw = v.clone();
    let children = raw.as_object_mut().and_then(|o| o.remove("Plans"));
    let me = out.len();
    out.push(Node {
        label: label(v),
        total_ms,
        self_ms: total_ms,
        kind: kind.clone(),
        parent,
        loops,
        may_stop_early,
        raw,
    });

    let procs = if kind.starts_with("Gather") {
        num(v, "Workers Launched") + 1.0
    } else {
        procs
    };
    let min_procs = if kind == "Append" && v["Parallel Aware"] == true {
        procs
    } else {
        min_procs
    };
    let reads_all = matches!(kind.as_str(), "Sort" | "Hash")
        || (kind == "Aggregate" && text(v, "Strategy") != "Sorted");
    let stops = matches!(kind.as_str(), "Limit" | "Merge Join")
        || matches!(text(v, "Join Type"), "Semi" | "Anti")
        || (may_stop_early && !reads_all);
    for c in children.iter().filter_map(Value::as_array).flatten() {
        let sub = matches!(text(c, "Parent Relationship"), "SubPlan" | "InitPlan");
        walk(c, Some(me), procs, min_procs, stops || sub, out);
    }
}

fn label(v: &Value) -> String {
    let kind = text(v, "Node Type");
    let mut s = match (kind, text(v, "Strategy")) {
        ("Aggregate", "Hashed") => "HashAggregate".to_string(),
        ("Aggregate", "Sorted") => "GroupAggregate".to_string(),
        ("ModifyTable", _) => text(v, "Operation").to_string(),
        _ => kind.to_string(),
    };
    if v["Parallel Aware"] == true {
        s.insert_str(0, "Parallel ");
    }
    if let "Left" | "Right" | "Full" | "Semi" | "Anti" = text(v, "Join Type") {
        s += &format!(" ({})", text(v, "Join Type"));
    }
    if let Some(index) = v["Index Name"].as_str() {
        s += &format!(" using {index}");
    }
    if let Some(on) = ["Relation Name", "CTE Name", "Function Name"]
        .iter()
        .find_map(|k| v[*k].as_str())
    {
        s += &format!(" on {on}");
    }
    s
}

/// Self time is total time minus children. The exception is CTEs and InitPlans: they are
/// listed under one node, but the clock runs in whichever node first asks for their result.
fn set_self_times(nodes: &mut [Node]) {
    // Postgres rounds the time per loop to 0.001 ms, which adds up over millions of loops.
    // Steps cannot take longer than the one they are part of, so trim the most repeated one.
    for p in 0..nodes.len() {
        let children: Vec<usize> = (p + 1..nodes.len())
            .filter(|&c| {
                nodes[c].parent == Some(p) && nodes[c].text("Parent Relationship") != "InitPlan"
            })
            .collect();
        let excess = children.iter().map(|&c| nodes[c].total_ms).sum::<f64>() - nodes[p].total_ms;
        let most = children
            .into_iter()
            .max_by(|&a, &b| nodes[a].loops.total_cmp(&nodes[b].loops));
        if let Some(c) = most.filter(|_| excess > 0.0) {
            nodes[c].total_ms = (nodes[c].total_ms - excess).max(0.0);
            nodes[c].self_ms = nodes[c].total_ms;
        }
    }
    for i in 1..nodes.len() {
        let payer = if nodes[i].text("Parent Relationship") == "InitPlan" {
            let name = nodes[i].text("Subplan Name").to_string();
            (0..nodes.len())
                .filter(|&j| j != i && uses_subplan(&nodes[j], &name))
                .max_by(|&a, &b| nodes[a].total_ms.total_cmp(&nodes[b].total_ms))
        } else {
            None
        };
        if let Some(p) = payer.or(nodes[i].parent) {
            nodes[p].self_ms -= nodes[i].total_ms;
        }
    }
    for n in nodes {
        n.self_ms = n.self_ms.max(0.0);
    }
}

fn uses_subplan(n: &Node, name: &str) -> bool {
    if let Some(cte) = name.strip_prefix("CTE ") {
        return n.text("CTE Name") == cte;
    }
    // "InitPlan 1 (returns $0)" is used as `$0` up to Postgres 16, "InitPlan 1" as `(InitPlan 1).col1` after.
    let token = match name.split_once("(returns ") {
        Some((_, r)) => r
            .trim_end_matches(')')
            .split(',')
            .next()
            .unwrap_or(r)
            .to_string(),
        None => format!("({name})"),
    };
    let hit = |s: &str| {
        s.match_indices(&token)
            .any(|(at, _)| !s[at + token.len()..].starts_with(|c: char| c.is_ascii_digit()))
    };
    n.raw
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| *k != "Subplan Name")
        .any(|(_, v)| match v {
            Value::String(s) => hit(s),
            Value::Array(a) => a.iter().filter_map(Value::as_str).any(hit),
            _ => false,
        })
}

/// How many times off the row estimate was, if it was off enough to matter.
fn misestimate(n: &Node) -> Option<f64> {
    // Bitmap And/Or always report 0 rows.
    if n.loops == 0.0 || matches!(n.kind.as_str(), "BitmapAnd" | "BitmapOr" | "ModifyTable") {
        return None;
    }
    let (plan, actual) = (n.num("Plan Rows"), n.num("Actual Rows"));
    if actual < plan && n.may_stop_early {
        return None;
    }
    let factor = plan.max(actual) / plan.min(actual).max(1.0);
    (factor >= 10.0 && plan.max(actual) * n.loops >= 1000.0).then_some(factor)
}

pub fn ms(v: f64) -> String {
    if v >= 1000.0 {
        format!("{:.2} s", v / 1000.0)
    } else {
        format!("{v:.2} ms")
    }
}

pub fn count(v: f64) -> String {
    let digits = format!("{v:.0}");
    let mut s = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            s.push(',');
        }
        s.push(c);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(s: &str) -> Plan {
        Plan::parse(&serde_json::from_str(s).unwrap()).unwrap()
    }

    #[test]
    fn selective_seq_scan() {
        let f = load(include_str!("../tests/fixtures/seq_scan.json")).findings();
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(
            f[0].contains("Parallel Seq Scan on orders read about 499,998 rows and kept 30"),
            "{f:?}"
        );
    }

    #[test]
    fn spills_to_disk() {
        let f = load(include_str!("../tests/fixtures/spill.json"))
            .findings()
            .join("\n");
        assert!(f.contains("Sort spilled"), "{f}");
        assert!(f.contains("Hash did not fit in memory"), "{f}");
    }

    #[test]
    fn names_the_table_behind_a_memoize() {
        let f = load(include_str!("../tests/fixtures/memoize.json"))
            .findings()
            .join("\n");
        assert!(
            f.contains("Index Scan using titles_pkey on titles was checked for 10,158,149 rows"),
            "{f}"
        );
    }

    #[test]
    fn self_times_add_up_to_the_total() {
        for s in [
            include_str!("../tests/fixtures/seq_scan.json"),
            include_str!("../tests/fixtures/spill.json"),
            include_str!("../tests/fixtures/cte.json"),
            include_str!("../tests/fixtures/parallel_append.json"),
            include_str!("../tests/fixtures/memoize.json"),
        ] {
            let p = load(s);
            let sum: f64 = p.nodes.iter().map(|n| n.self_ms).sum();
            let total = p.nodes[0].total_ms;
            assert!(
                (sum - total).abs() / total < 0.05,
                "self times {sum}, total {total}"
            );
        }
    }

    /// A plan of `kind` over a scan that returns `rows`, each taking all of the time.
    fn over_scan(kind: &str, plan_rows: u32, rows: u32) -> Vec<String> {
        let common = r#""Actual Loops":1,"Actual Total Time":10"#;
        load(&format!(
            r#"[{{"Execution Time":10,"Plan":{{"Node Type":"{kind}","Plan Rows":10,"Actual Rows":10,{common},"Plans":[
                {{"Node Type":"Seq Scan","Relation Name":"t","Plan Rows":{plan_rows},"Actual Rows":{rows},{common}}}]}}}}]"#
        ))
        .findings()
    }

    #[test]
    fn stopping_early_is_not_a_bad_estimate() {
        assert!(over_scan("Limit", 100_000, 10).is_empty());
        assert!(over_scan("Sort", 100_000, 10)[0].contains("10000x off"));
    }

    #[test]
    fn deep_offset() {
        assert!(
            over_scan("Limit", 50_000, 50_000)[0].contains("OFFSET read 50,000 rows to return 10")
        );
        assert!(over_scan("Limit", 10, 10).is_empty());
    }

    #[test]
    fn finds_who_uses_an_initplan() {
        let node = |filter: &str| {
            load(&format!(
                r#"[{{"Plan":{{"Node Type":"Seq Scan","Filter":"{filter}"}}}}]"#
            ))
            .nodes
            .remove(0)
        };
        let (old, new) = ("InitPlan 1 (returns $1)", "InitPlan 1");
        assert!(uses_subplan(&node("(a > $1)"), old));
        assert!(!uses_subplan(&node("(a > $10)"), old));
        assert!(uses_subplan(&node("(a > (InitPlan 1).col1)"), new));
        assert!(!uses_subplan(&node("(a > (InitPlan 10).col1)"), new));
    }

    #[test]
    fn reports_slow_triggers_and_jit() {
        let findings = |trigger_ms: u32, jit_ms: u32| {
            load(&format!(
                r#"[{{"Execution Time":100,"Plan":{{"Node Type":"Result"}},
                "Triggers":[{{"Trigger Name":"RI_trigger","Constraint Name":"items_order_fkey","Time":{trigger_ms},"Calls":5000}}],
                "JIT":{{"Timing":{{"Total":{jit_ms}}}}}}}]"#
            ))
            .findings()
        };
        let f = findings(60, 30);
        assert_eq!(f.len(), 2, "{f:?}");
        assert!(f[0].contains("Trigger items_order_fkey took 60.00 ms over 5,000 calls"));
        assert!(f[1].contains("JIT compilation took 30.00 ms"));
        assert!(findings(9, 24).is_empty());
    }

    #[test]
    fn formats_times() {
        assert_eq!(
            [0.0, 0.5, 999.0, 1000.0, 90_000.0].map(ms),
            ["0.00 ms", "0.50 ms", "999.00 ms", "1.00 s", "90.00 s"]
        );
    }

    #[test]
    fn formats_counts() {
        assert_eq!(
            [0.0, 999.0, 1000.0, 1234567.0].map(count),
            ["0", "999", "1,000", "1,234,567"]
        );
    }
}
