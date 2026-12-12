//! Output rendering. `--json` prints one stable JSON document on stdout;
//! otherwise a plain indented text view of the same data (CLI-03).

use scwc_application::error::AppError;
use serde::Serialize;
use serde_json::Value;

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::Null => Some("-".to_owned()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Array(a) if a.is_empty() => Some("(none)".to_owned()),
        Value::Object(o) if o.is_empty() => Some("(none)".to_owned()),
        _ => None,
    }
}

/// `{"amount": "1.40", "currency": "EUR", "tax": "excluded"}` on one line.
fn money(v: &Value) -> Option<String> {
    let o = v.as_object()?;
    if o.len() != 3 {
        return None;
    }
    let tax = match o.get("tax")?.as_str()? {
        "excluded" => "excl. tax",
        "included" => "incl. tax",
        _ => "tax unknown",
    };
    Some(format!(
        "{} {} ({tax})",
        o.get("amount")?.as_str()?,
        o.get("currency")?.as_str()?
    ))
}

pub fn text(v: &Value, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if let Some(s) = scalar(val).or_else(|| money(val)) {
                    out.push_str(&format!("{pad}{k}: {s}\n"));
                } else {
                    out.push_str(&format!("{pad}{k}:\n"));
                    text(val, indent + 1, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(s) = scalar(item).or_else(|| money(item)) {
                    out.push_str(&format!("{pad}- {s}\n"));
                } else {
                    out.push_str(&format!("{pad}-\n"));
                    text(item, indent + 1, out);
                }
            }
        }
        other => out.push_str(&format!("{pad}{}\n", scalar(other).unwrap_or_default())),
    }
}

pub fn print<T: Serialize>(value: &T, json: bool) {
    let v = serde_json::to_value(value).unwrap_or(Value::Null);
    if json {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        let mut out = String::new();
        text(&v, 0, &mut out);
        print!("{out}");
    }
}

fn cell(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "-".to_owned(),
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|i| scalar(i).unwrap_or_else(|| i.to_string()))
            .collect::<Vec<_>>()
            .join(","),
        Some(other) => scalar(other)
            .or_else(|| money(other))
            .unwrap_or_else(|| other.to_string()),
    }
}

fn lookup<'a>(row: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(row, |v, key| v.get(key))
}

/// A plain table of an array of objects. `columns` are `(header, path)`;
/// a path may be dotted. Cells are cut to keep one row on one line.
pub fn table(rows: &[Value], columns: &[(&str, &str)]) -> String {
    const MAX_CELL: usize = 60;
    if rows.is_empty() {
        return "(none)\n".to_owned();
    }
    let mut grid: Vec<Vec<String>> = vec![columns.iter().map(|c| c.0.to_owned()).collect()];
    for row in rows {
        grid.push(
            columns
                .iter()
                .map(|(_, path)| {
                    let text = cell(lookup(row, path)).replace(['\n', '\r', '\t'], " ");
                    if text.chars().count() > MAX_CELL {
                        let cut: String = text.chars().take(MAX_CELL - 1).collect();
                        format!("{cut}…")
                    } else {
                        text
                    }
                })
                .collect(),
        );
    }
    let widths: Vec<usize> = (0..columns.len())
        .map(|i| grid.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for row in &grid {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(text, width)| format!("{text:<width$}"))
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out
}

/// A list: one JSON document under `--json`, a table otherwise.
pub fn print_table<T: Serialize>(value: &T, json: bool, columns: &[(&str, &str)]) {
    if json {
        return print(value, true);
    }
    let v = serde_json::to_value(value).unwrap_or(Value::Null);
    match v.as_array() {
        Some(rows) => print!("{}", table(rows, columns)),
        None => print(value, false),
    }
}

/// Guest output, printed as it came, each stream ending its line.
pub fn guest_streams(stdout: &str, stderr: &str) {
    for (text, to_stderr) in [(stdout, false), (stderr, true)] {
        if text.is_empty() {
            continue;
        }
        let end = if text.ends_with('\n') { "" } else { "\n" };
        if to_stderr {
            eprint!("{text}{end}");
        } else {
            print!("{text}{end}");
        }
    }
}

/// Errors are stable and machine-readable under `--json` (CLI-03).
pub fn print_error(error: &AppError, json: bool) {
    if json {
        let v = serde_json::json!({"error": error, "exit_code": error.kind.exit_code()});
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return;
    }
    eprintln!("error [{}]: {}", error.kind.code(), error.message);
    if !error.remaining.is_empty() {
        eprintln!("remaining resources (may still bill):");
        for r in &error.remaining {
            eprintln!("  {r}");
        }
    }
    if let Some(c) = &error.cost_exposure {
        eprintln!("cost exposure: {c}");
    }
    if let Some(r) = error.recovery.as_deref().filter(|r| !r.is_empty()) {
        eprintln!("recovery: {r}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_view_is_indented_and_money_is_one_line() {
        let mut out = String::new();
        text(
            &json!({"a": 1, "rate": {"amount": "1.40", "currency": "EUR", "tax": "excluded"}, "list": [{"x": "y"}], "empty": []}),
            0,
            &mut out,
        );
        assert!(out.contains("a: 1\n"));
        assert!(out.contains("rate: 1.40 EUR (excl. tax)\n"));
        assert!(out.contains("list:\n  -\n    x: y\n"));
        assert!(out.contains("empty: (none)\n"));
    }

    #[test]
    fn tables_align_columns_and_follow_dotted_paths() {
        let rows = [
            json!({"name": "web-demo", "tags": ["web", "demo"], "rate": {"amount": "0.10", "currency": "EUR", "tax": "excluded"}, "a": {"b": 7}}),
            json!({"name": "x", "tags": [], "a": {}}),
        ];
        let text = table(
            &rows,
            &[
                ("NAME", "name"),
                ("TAGS", "tags"),
                ("RATE", "rate"),
                ("B", "a.b"),
            ],
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "NAME      TAGS      RATE                  B");
        assert_eq!(lines[1], "web-demo  web,demo  0.10 EUR (excl. tax)  7");
        assert_eq!(lines[2], "x         (none)    -                     -");
        assert_eq!(table(&[], &[("NAME", "name")]), "(none)\n");
    }
}
