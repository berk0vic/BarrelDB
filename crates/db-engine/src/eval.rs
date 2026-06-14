//! Evaluation of bound [`Expr`] predicates against a decoded row.
//!
//! Comparison semantics follow SQL's three-valued logic closely enough for
//! `WHERE`: a comparison involving `NULL` (or mismatched types) yields a
//! non-true result, so the row is filtered out.

use db_sql::{BinOp, Expr, Value};
use std::cmp::Ordering;

/// Evaluate `expr` against `row`, returning the resulting value.
pub fn eval(expr: &Expr, row: &[Value]) -> Value {
    match expr {
        Expr::Column(i) => row[*i].clone(),
        Expr::Literal(v) => v.clone(),
        Expr::Binary { op, left, right } => {
            let l = eval(left, row);
            let r = eval(right, row);
            eval_binop(*op, &l, &r)
        }
    }
}

fn eval_binop(op: BinOp, l: &Value, r: &Value) -> Value {
    match op {
        BinOp::And => Value::Bool(l.is_truthy() && r.is_truthy()),
        BinOp::Or => Value::Bool(l.is_truthy() || r.is_truthy()),
        BinOp::Eq => cmp_bool(l, r, |o| o == Ordering::Equal),
        BinOp::NotEq => cmp_bool(l, r, |o| o != Ordering::Equal),
        BinOp::Lt => cmp_bool(l, r, |o| o == Ordering::Less),
        BinOp::LtEq => cmp_bool(l, r, |o| o != Ordering::Greater),
        BinOp::Gt => cmp_bool(l, r, |o| o == Ordering::Greater),
        BinOp::GtEq => cmp_bool(l, r, |o| o != Ordering::Less),
    }
}

/// Compare two values, applying `pred` to the ordering. Yields `Bool(false)`
/// when either side is `NULL` or the types are not comparable (so the row is
/// excluded, matching SQL's "unknown is not true" for `WHERE`).
fn cmp_bool(l: &Value, r: &Value, pred: impl Fn(Ordering) -> bool) -> Value {
    match compare(l, r) {
        Some(o) => Value::Bool(pred(o)),
        None => Value::Bool(false),
    }
}

/// Total ordering over values for `ORDER BY`. `NULL` sorts first; otherwise by
/// a per-type rank, then by value within a type. Matches SQLite's NULLs-first
/// default for ascending order.
pub fn order_cmp(a: &Value, b: &Value) -> Ordering {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Int(_) | Value::Float(_) => 2, // numbers sort together
            Value::Text(_) => 3,
            Value::Blob(_) => 4,
        }
    }
    compare(a, b).unwrap_or_else(|| rank(a).cmp(&rank(b)))
}

fn compare(l: &Value, r: &Value) -> Option<Ordering> {
    match (l, r) {
        (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
        (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
        (Value::Blob(a), Value::Blob(b)) => Some(a.cmp(b)),
        // Numeric comparisons, including mixed Int/Float.
        (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
        (Value::Int(a), Value::Float(b)) => (*a as f64).partial_cmp(b),
        (Value::Float(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
        _ => None, // NULL or incomparable types
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(i: usize) -> Expr {
        Expr::Column(i)
    }
    fn lit(v: Value) -> Expr {
        Expr::Literal(v)
    }
    fn bin(op: BinOp, l: Expr, r: Expr) -> Expr {
        Expr::Binary {
            op,
            left: Box::new(l),
            right: Box::new(r),
        }
    }

    #[test]
    fn comparisons_and_logic() {
        let row = vec![Value::Int(5), Value::Text("ada".into()), Value::Bool(true)];
        assert!(eval(&bin(BinOp::Gt, col(0), lit(Value::Int(3))), &row).is_truthy());
        assert!(!eval(&bin(BinOp::Gt, col(0), lit(Value::Int(9))), &row).is_truthy());
        assert!(eval(
            &bin(BinOp::Eq, col(1), lit(Value::Text("ada".into()))),
            &row
        )
        .is_truthy());
        let both = bin(
            BinOp::And,
            bin(BinOp::GtEq, col(0), lit(Value::Int(5))),
            col(2),
        );
        assert!(eval(&both, &row).is_truthy());
    }

    #[test]
    fn null_comparisons_are_not_true() {
        let row = vec![Value::Null];
        assert!(!eval(&bin(BinOp::Eq, col(0), lit(Value::Int(1))), &row).is_truthy());
        assert!(!eval(&bin(BinOp::NotEq, col(0), lit(Value::Int(1))), &row).is_truthy());
    }
}
