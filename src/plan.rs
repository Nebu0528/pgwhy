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
        walk(root, None, 1.0, false, &mut nodes);
        set_self_times(&mut nodes);
        Ok(Plan {
            nodes,
            exec_ms: num(&raw, "Execution Time"),
            planning_ms: num(&raw, "Planning Time"),
            raw,
        })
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
                let hint = if n.kind == "Seq Scan" {
                    "An index on the filtered columns may help."
                } else {
                    "The index finds too many rows; adding the filtered columns to it may help."
                };
                add(
                    n.self_ms,
                    format!(
                        "{label} read about {} rows and kept {}.\n    Filter: {}\n    {hint}",
                        count(scanned),
                        count(kept),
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

            // Only report where a bad estimate starts, not every node it spreads to.
            let child_is_off = self
                .nodes
                .iter()
                .any(|c| c.parent == Some(i) && misestimate(c).is_some());
            if let Some(factor) = misestimate(n).filter(|_| !child_is_off) {
                let hint = match n.text("Relation Name") {
                    "" => "The planner may be missing a relationship between columns; see CREATE STATISTICS.".into(),
                    rel => format!("Try ANALYZE {rel}; if that changes nothing, see CREATE STATISTICS."),
                };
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
                add(
                    n.total_ms,
                    format!(
                        "{label} ran {} times, {} in total.\n    It runs once per outer row; a join that reads the table once may be cheaper.",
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
            .map(|(ms, msg)| format!("[{:.0}% of time] {msg}", self.pct(ms)))
            .collect()
    }
}

fn walk(v: &Value, parent: Option<usize>, procs: f64, may_stop_early: bool, out: &mut Vec<Node>) {
    let loops = num(v, "Actual Loops");
    // Times are averages per loop, and loops are summed over parallel processes.
    // Dividing by the processes that took part turns the sum back into wall time.
    let total_ms = num(v, "Actual Total Time") * loops / procs.min(loops).max(1.0);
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
    let reads_all = matches!(kind.as_str(), "Sort" | "Hash")
        || (kind == "Aggregate" && text(v, "Strategy") != "Sorted");
    let stops = matches!(kind.as_str(), "Limit" | "Merge Join")
        || matches!(text(v, "Join Type"), "Semi" | "Anti")
        || (may_stop_early && !reads_all);
    for c in children.iter().filter_map(Value::as_array).flatten() {
        let sub = matches!(text(c, "Parent Relationship"), "SubPlan" | "InitPlan");
        walk(c, Some(me), procs, stops || sub, out);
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
    fn self_times_add_up_to_the_total() {
        for s in [
            include_str!("../tests/fixtures/seq_scan.json"),
            include_str!("../tests/fixtures/spill.json"),
            include_str!("../tests/fixtures/cte.json"),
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

    #[test]
    fn stopping_early_is_not_a_bad_estimate() {
        let scan = r#"{"Node Type":"Seq Scan","Relation Name":"t","Plan Rows":100000,"Actual Rows":10,"Actual Loops":1}"#;
        let under = |kind: &str| {
            load(&format!(
            r#"[{{"Plan":{{"Node Type":"{kind}","Plan Rows":10,"Actual Rows":10,"Actual Loops":1,"Plans":[{scan}]}}}}]"#
        )).findings()
        };
        assert!(under("Limit").is_empty());
        assert!(under("Sort")[0].contains("10000x off"));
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
    fn formats_counts() {
        assert_eq!(
            [0.0, 999.0, 1000.0, 1234567.0].map(count),
            ["0", "999", "1,000", "1,234,567"]
        );
    }
}
