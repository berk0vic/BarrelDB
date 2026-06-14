//! The binder — turns a parsed SQL statement into a resolved [`Plan`] against a
//! [`Catalog`]. Column names become indices and literals become [`Value`]s, so
//! the executor does no further resolution.
//!
//! Supported subset (Phase 1a): `CREATE TABLE`, `INSERT ... VALUES`, and
//! `SELECT <cols|*> FROM <table> [WHERE <predicate>]` with comparison and
//! `AND`/`OR` operators over column references and literals.

use crate::catalog::{Catalog, Column, TableSchema};
use crate::plan::{AggFunc, AggSpec, BinOp, Expr, OutputItem, Plan};
use crate::value::{DataType, Value};
use sqlparser::ast::{
    Assignment, AssignmentTarget, BinaryOperator, DataType as SqlDataType, Expr as SqlExpr,
    FromTable, Function, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, ObjectName,
    Query, Select, SelectItem, SetExpr, Statement, TableFactor, TableWithJoins, UnaryOperator,
    Value as SqlValue,
};

/// Errors produced while binding (or parsing) SQL.
#[derive(Debug, thiserror::Error)]
pub enum SqlError {
    #[error("parse error: {0}")]
    Parse(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("unknown table: {0}")]
    UnknownTable(String),
    #[error("unknown column: {0}")]
    UnknownColumn(String),
    #[error("type error: {0}")]
    TypeError(String),
    #[error("wrong number of values: {0}")]
    Arity(String),
}

type BindResult<T> = Result<T, SqlError>;

/// Parse `sql` and bind every statement against `catalog`.
pub fn bind_sql(sql: &str, catalog: &Catalog) -> BindResult<Vec<Plan>> {
    let stmts = crate::parse(sql).map_err(|e| SqlError::Parse(e.to_string()))?;
    stmts.iter().map(|s| bind(s, catalog)).collect()
}

/// Bind a single statement.
pub fn bind(stmt: &Statement, catalog: &Catalog) -> BindResult<Plan> {
    match stmt {
        Statement::CreateTable(ct) => bind_create_table(&ct.name, &ct.columns),
        Statement::CreateIndex(ci) => bind_create_index(ci, catalog),
        Statement::Insert(ins) => bind_insert(ins, catalog),
        Statement::Delete(del) => bind_delete(del, catalog),
        Statement::Update {
            table,
            assignments,
            selection,
            from,
            ..
        } => bind_update(table, assignments, selection, from, catalog),
        Statement::Query(q) => bind_select(q, catalog),
        Statement::StartTransaction { .. } => Ok(Plan::Begin),
        Statement::Commit { .. } => Ok(Plan::Commit),
        Statement::Rollback { .. } => Ok(Plan::Rollback),
        other => Err(SqlError::Unsupported(format!(
            "statement not supported: {other}"
        ))),
    }
}

fn name_of(obj: &ObjectName) -> String {
    obj.0.last().map(|i| i.value.clone()).unwrap_or_default()
}

fn map_data_type(dt: &SqlDataType) -> BindResult<DataType> {
    match dt {
        SqlDataType::Int(_)
        | SqlDataType::Integer(_)
        | SqlDataType::BigInt(_)
        | SqlDataType::SmallInt(_)
        | SqlDataType::TinyInt(_) => Ok(DataType::Int),
        SqlDataType::Text
        | SqlDataType::String(_)
        | SqlDataType::Varchar(_)
        | SqlDataType::Char(_) => Ok(DataType::Text),
        SqlDataType::Boolean | SqlDataType::Bool => Ok(DataType::Bool),
        SqlDataType::Blob(_)
        | SqlDataType::Binary(_)
        | SqlDataType::Varbinary(_)
        | SqlDataType::Bytea => Ok(DataType::Blob),
        SqlDataType::Real
        | SqlDataType::Float(_)
        | SqlDataType::Double
        | SqlDataType::DoublePrecision => Ok(DataType::Real),
        other => Err(SqlError::Unsupported(format!("column type {other}"))),
    }
}

fn bind_create_table(name: &ObjectName, columns: &[sqlparser::ast::ColumnDef]) -> BindResult<Plan> {
    if columns.is_empty() {
        return Err(SqlError::Unsupported(
            "table needs at least one column".into(),
        ));
    }
    let cols = columns
        .iter()
        .map(|c| {
            Ok(Column {
                name: c.name.value.clone(),
                ty: map_data_type(&c.data_type)?,
            })
        })
        .collect::<BindResult<Vec<_>>>()?;
    Ok(Plan::CreateTable {
        name: name_of(name),
        columns: cols,
    })
}

fn bind_create_index(ci: &sqlparser::ast::CreateIndex, catalog: &Catalog) -> BindResult<Plan> {
    let table = name_of(&ci.table_name);
    let schema = catalog
        .get(&table)
        .ok_or_else(|| SqlError::UnknownTable(table.clone()))?;
    if ci.columns.len() != 1 {
        return Err(SqlError::Unsupported(
            "index must be on exactly one column".into(),
        ));
    }
    let col_name = match &ci.columns[0].expr {
        SqlExpr::Identifier(id) => id.value.clone(),
        other => {
            return Err(SqlError::Unsupported(format!(
                "index column must be a simple column: {other}"
            )))
        }
    };
    let column = resolve_column(schema, &col_name)?;
    if schema.columns[column].ty != DataType::Int {
        return Err(SqlError::Unsupported(
            "indexes are currently supported only on INT columns".into(),
        ));
    }
    let name = ci
        .name
        .as_ref()
        .map(name_of)
        .unwrap_or_else(|| format!("idx_{table}_{col_name}"));
    Ok(Plan::CreateIndex {
        name,
        table,
        column,
    })
}

fn bind_insert(ins: &sqlparser::ast::Insert, catalog: &Catalog) -> BindResult<Plan> {
    let table = name_of(&ins.table_name);
    let schema = catalog
        .get(&table)
        .ok_or_else(|| SqlError::UnknownTable(table.clone()))?;

    // Target column positions (explicit column list, or all columns in order).
    let targets: Vec<usize> = if ins.columns.is_empty() {
        (0..schema.columns.len()).collect()
    } else {
        ins.columns
            .iter()
            .map(|c| {
                schema
                    .column_index(&c.value)
                    .ok_or_else(|| SqlError::UnknownColumn(c.value.clone()))
            })
            .collect::<BindResult<Vec<_>>>()?
    };

    let source = ins
        .source
        .as_ref()
        .ok_or_else(|| SqlError::Unsupported("INSERT requires VALUES".into()))?;
    let value_rows = match source.body.as_ref() {
        SetExpr::Values(v) => &v.rows,
        _ => {
            return Err(SqlError::Unsupported(
                "only INSERT ... VALUES is supported".into(),
            ))
        }
    };

    let mut rows = Vec::with_capacity(value_rows.len());
    for exprs in value_rows {
        if exprs.len() != targets.len() {
            return Err(SqlError::Arity(format!(
                "{} values for {} columns",
                exprs.len(),
                targets.len()
            )));
        }
        let mut row = vec![Value::Null; schema.columns.len()];
        for (slot, expr) in exprs.iter().enumerate() {
            let col = targets[slot];
            let v = eval_literal(expr)?;
            row[col] = coerce(v, schema.columns[col].ty)?;
        }
        rows.push(row);
    }
    Ok(Plan::Insert { table, rows })
}

fn table_of(twj: &TableWithJoins) -> BindResult<String> {
    if !twj.joins.is_empty() {
        return Err(SqlError::Unsupported("joins are not supported".into()));
    }
    match &twj.relation {
        TableFactor::Table { name, .. } => Ok(name_of(name)),
        other => Err(SqlError::Unsupported(format!("unsupported table: {other}"))),
    }
}

fn bind_delete(del: &sqlparser::ast::Delete, catalog: &Catalog) -> BindResult<Plan> {
    let tables = match &del.from {
        FromTable::WithFromKeyword(t) | FromTable::WithoutKeyword(t) => t,
    };
    if tables.len() != 1 {
        return Err(SqlError::Unsupported(
            "DELETE must target exactly one table".into(),
        ));
    }
    let table = table_of(&tables[0])?;
    let schema = catalog
        .get(&table)
        .ok_or_else(|| SqlError::UnknownTable(table.clone()))?;
    let filter = match &del.selection {
        Some(e) => Some(bind_expr(e, schema)?),
        None => None,
    };
    Ok(Plan::Delete { table, filter })
}

fn bind_update(
    table: &TableWithJoins,
    assignments: &[Assignment],
    selection: &Option<SqlExpr>,
    from: &Option<TableWithJoins>,
    catalog: &Catalog,
) -> BindResult<Plan> {
    if from.is_some() {
        return Err(SqlError::Unsupported(
            "UPDATE ... FROM is not supported".into(),
        ));
    }
    let table = table_of(table)?;
    let schema = catalog
        .get(&table)
        .ok_or_else(|| SqlError::UnknownTable(table.clone()))?;
    let mut binds = Vec::with_capacity(assignments.len());
    for a in assignments {
        let col_name = match &a.target {
            AssignmentTarget::ColumnName(obj) => name_of(obj),
            other => {
                return Err(SqlError::Unsupported(format!(
                    "unsupported assignment target: {other}"
                )))
            }
        };
        let col = resolve_column(schema, &col_name)?;
        let value = bind_expr(&a.value, schema)?;
        binds.push((col, value));
    }
    let filter = match selection {
        Some(e) => Some(bind_expr(e, schema)?),
        None => None,
    };
    Ok(Plan::Update {
        table,
        assignments: binds,
        filter,
    })
}

fn bind_select(q: &Query, catalog: &Catalog) -> BindResult<Plan> {
    if q.offset.is_some() || q.with.is_some() || q.fetch.is_some() {
        return Err(SqlError::Unsupported(
            "OFFSET / WITH / FETCH not supported yet".into(),
        ));
    }
    let select = match q.body.as_ref() {
        SetExpr::Select(s) => s,
        _ => {
            return Err(SqlError::Unsupported(
                "only simple SELECT is supported".into(),
            ))
        }
    };
    if select.distinct.is_some() {
        return Err(SqlError::Unsupported("DISTINCT not supported yet".into()));
    }
    if select.from.len() != 1 || !select.from[0].joins.is_empty() {
        return Err(SqlError::Unsupported(
            "SELECT must read exactly one table (no joins yet)".into(),
        ));
    }
    let table = match &select.from[0].relation {
        TableFactor::Table { name, .. } => name_of(name),
        other => return Err(SqlError::Unsupported(format!("unsupported FROM: {other}"))),
    };
    let schema = catalog
        .get(&table)
        .ok_or_else(|| SqlError::UnknownTable(table.clone()))?;

    if is_aggregate_query(select) {
        return bind_aggregate(select, table, schema);
    }

    let mut projection = Vec::new();
    let mut output_names = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::Wildcard(_) => {
                for (i, c) in schema.columns.iter().enumerate() {
                    projection.push(i);
                    output_names.push(c.name.clone());
                }
            }
            SelectItem::UnnamedExpr(SqlExpr::Identifier(id)) => {
                let idx = resolve_column(schema, &id.value)?;
                projection.push(idx);
                output_names.push(schema.columns[idx].name.clone());
            }
            SelectItem::ExprWithAlias {
                expr: SqlExpr::Identifier(id),
                alias,
            } => {
                let idx = resolve_column(schema, &id.value)?;
                projection.push(idx);
                output_names.push(alias.value.clone());
            }
            other => {
                return Err(SqlError::Unsupported(format!(
                    "only column references or * are supported in SELECT list: {other}"
                )))
            }
        }
    }

    let filter = match &select.selection {
        Some(e) => Some(bind_expr(e, schema)?),
        None => None,
    };

    let mut order_by = Vec::new();
    if let Some(ob) = &q.order_by {
        for oe in &ob.exprs {
            let col = match &oe.expr {
                SqlExpr::Identifier(id) => resolve_column(schema, &id.value)?,
                other => {
                    return Err(SqlError::Unsupported(format!(
                        "ORDER BY must reference a column: {other}"
                    )))
                }
            };
            order_by.push((col, oe.asc.unwrap_or(true)));
        }
    }

    let limit = match &q.limit {
        Some(SqlExpr::Value(SqlValue::Number(n, _))) => Some(
            n.parse::<usize>()
                .map_err(|_| SqlError::TypeError(format!("invalid LIMIT '{n}'")))?,
        ),
        Some(other) => {
            return Err(SqlError::Unsupported(format!(
                "LIMIT must be a non-negative integer: {other}"
            )))
        }
        None => None,
    };

    Ok(Plan::Select {
        table,
        projection,
        output_names,
        filter,
        order_by,
        limit,
    })
}

/// A query is an aggregate query if it has a `GROUP BY` or any aggregate function
/// in its select list.
fn is_aggregate_query(select: &Select) -> bool {
    let has_group = matches!(&select.group_by, GroupByExpr::Expressions(e, _) if !e.is_empty());
    let has_func = select.projection.iter().any(|it| {
        matches!(
            it,
            SelectItem::UnnamedExpr(SqlExpr::Function(_))
                | SelectItem::ExprWithAlias {
                    expr: SqlExpr::Function(_),
                    ..
                }
        )
    });
    has_group || has_func
}

fn bind_aggregate(select: &Select, table: String, schema: &TableSchema) -> BindResult<Plan> {
    let group_by: Vec<usize> = match &select.group_by {
        GroupByExpr::Expressions(exprs, _) => exprs
            .iter()
            .map(|e| match e {
                SqlExpr::Identifier(id) => resolve_column(schema, &id.value),
                other => Err(SqlError::Unsupported(format!(
                    "GROUP BY must be a column: {other}"
                ))),
            })
            .collect::<BindResult<_>>()?,
        other => {
            return Err(SqlError::Unsupported(format!(
                "unsupported GROUP BY: {other}"
            )))
        }
    };

    let filter = match &select.selection {
        Some(e) => Some(bind_expr(e, schema)?),
        None => None,
    };

    let mut items = Vec::new();
    let mut output_names = Vec::new();
    for it in &select.projection {
        let (expr, alias) = match it {
            SelectItem::UnnamedExpr(e) => (e, None),
            SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.value.clone())),
            other => {
                return Err(SqlError::Unsupported(format!(
                    "unsupported aggregate select item: {other}"
                )))
            }
        };
        match expr {
            SqlExpr::Function(f) => {
                let (spec, default_name) = parse_aggregate(f, schema)?;
                items.push(OutputItem::Agg(spec));
                output_names.push(alias.unwrap_or(default_name));
            }
            SqlExpr::Identifier(id) => {
                let idx = resolve_column(schema, &id.value)?;
                if !group_by.contains(&idx) {
                    return Err(SqlError::Unsupported(format!(
                        "column '{}' must appear in GROUP BY or an aggregate",
                        id.value
                    )));
                }
                items.push(OutputItem::Column(idx));
                output_names.push(alias.unwrap_or_else(|| id.value.clone()));
            }
            other => {
                return Err(SqlError::Unsupported(format!(
                    "unsupported aggregate select item: {other}"
                )))
            }
        }
    }

    Ok(Plan::Aggregate {
        table,
        group_by,
        items,
        output_names,
        filter,
    })
}

/// Parse an aggregate function call into an [`AggSpec`] and a default output name.
fn parse_aggregate(f: &Function, schema: &TableSchema) -> BindResult<(AggSpec, String)> {
    let fname = name_of(&f.name).to_uppercase();
    let func = match fname.as_str() {
        "COUNT" => AggFunc::Count,
        "SUM" => AggFunc::Sum,
        "MIN" => AggFunc::Min,
        "MAX" => AggFunc::Max,
        "AVG" => AggFunc::Avg,
        other => return Err(SqlError::Unsupported(format!("aggregate function {other}"))),
    };
    let args = match &f.args {
        FunctionArguments::List(l) => &l.args,
        _ => {
            return Err(SqlError::Unsupported(
                "aggregate requires an argument".into(),
            ))
        }
    };
    if args.len() != 1 {
        return Err(SqlError::Unsupported(
            "aggregate takes exactly one argument".into(),
        ));
    }
    let column = match &args[0] {
        FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => None,
        FunctionArg::Unnamed(FunctionArgExpr::Expr(SqlExpr::Identifier(id))) => {
            Some(resolve_column(schema, &id.value)?)
        }
        other => {
            return Err(SqlError::Unsupported(format!(
                "aggregate argument must be a column or *: {other}"
            )))
        }
    };
    if column.is_none() && func != AggFunc::Count {
        return Err(SqlError::Unsupported(
            "only COUNT(*) may use a wildcard argument".into(),
        ));
    }
    let arg_name = match column {
        Some(i) => schema.columns[i].name.clone(),
        None => "*".to_string(),
    };
    Ok((AggSpec { func, column }, format!("{fname}({arg_name})")))
}

fn resolve_column(schema: &TableSchema, name: &str) -> BindResult<usize> {
    schema
        .column_index(name)
        .ok_or_else(|| SqlError::UnknownColumn(name.to_string()))
}

fn bind_expr(e: &SqlExpr, schema: &TableSchema) -> BindResult<Expr> {
    match e {
        SqlExpr::Identifier(id) => Ok(Expr::Column(resolve_column(schema, &id.value)?)),
        SqlExpr::Value(v) => Ok(Expr::Literal(value_from_sql(v)?)),
        SqlExpr::Nested(inner) => bind_expr(inner, schema),
        SqlExpr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match bind_expr(expr, schema)? {
            Expr::Literal(Value::Int(i)) => Ok(Expr::Literal(Value::Int(-i))),
            _ => Err(SqlError::Unsupported("unary minus on non-integer".into())),
        },
        SqlExpr::BinaryOp { left, op, right } => Ok(Expr::Binary {
            op: map_binop(op)?,
            left: Box::new(bind_expr(left, schema)?),
            right: Box::new(bind_expr(right, schema)?),
        }),
        other => Err(SqlError::Unsupported(format!("expression: {other}"))),
    }
}

fn map_binop(op: &BinaryOperator) -> BindResult<BinOp> {
    Ok(match op {
        BinaryOperator::Eq => BinOp::Eq,
        BinaryOperator::NotEq => BinOp::NotEq,
        BinaryOperator::Lt => BinOp::Lt,
        BinaryOperator::LtEq => BinOp::LtEq,
        BinaryOperator::Gt => BinOp::Gt,
        BinaryOperator::GtEq => BinOp::GtEq,
        BinaryOperator::And => BinOp::And,
        BinaryOperator::Or => BinOp::Or,
        other => return Err(SqlError::Unsupported(format!("operator {other}"))),
    })
}

fn eval_literal(expr: &SqlExpr) -> BindResult<Value> {
    match expr {
        SqlExpr::Value(v) => value_from_sql(v),
        SqlExpr::Nested(inner) => eval_literal(inner),
        SqlExpr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match eval_literal(expr)? {
            Value::Int(i) => Ok(Value::Int(-i)),
            _ => Err(SqlError::Unsupported("unary minus on non-integer".into())),
        },
        _ => Err(SqlError::Unsupported(
            "only literal values are allowed in INSERT ... VALUES".into(),
        )),
    }
}

fn value_from_sql(v: &SqlValue) -> BindResult<Value> {
    match v {
        // A decimal point or exponent makes it a float; otherwise an integer.
        SqlValue::Number(s, _) if s.contains('.') || s.contains(['e', 'E']) => s
            .parse::<f64>()
            .map(Value::Float)
            .map_err(|_| SqlError::TypeError(format!("invalid number literal '{s}'"))),
        SqlValue::Number(s, _) => s
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|_| SqlError::TypeError(format!("invalid integer literal '{s}'"))),
        SqlValue::SingleQuotedString(s) | SqlValue::DoubleQuotedString(s) => {
            Ok(Value::Text(s.clone()))
        }
        SqlValue::Boolean(b) => Ok(Value::Bool(*b)),
        SqlValue::Null => Ok(Value::Null),
        SqlValue::HexStringLiteral(h) => crate::value::hex_decode(h)
            .map(Value::Blob)
            .ok_or_else(|| SqlError::TypeError(format!("invalid hex literal X'{h}'"))),
        other => Err(SqlError::Unsupported(format!("literal: {other}"))),
    }
}

fn coerce(v: Value, ty: DataType) -> BindResult<Value> {
    match (&v, ty) {
        (Value::Null, _) => Ok(Value::Null),
        (Value::Int(_), DataType::Int)
        | (Value::Text(_), DataType::Text)
        | (Value::Bool(_), DataType::Bool)
        | (Value::Blob(_), DataType::Blob)
        | (Value::Float(_), DataType::Real) => Ok(v),
        // An integer literal is accepted into a REAL column.
        (Value::Int(i), DataType::Real) => Ok(Value::Float(*i as f64)),
        _ => Err(SqlError::TypeError(format!(
            "cannot store {v} in a {ty} column"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_with_users() -> Catalog {
        let mut c = Catalog::new();
        c.add(TableSchema {
            name: "users".into(),
            columns: vec![
                Column {
                    name: "id".into(),
                    ty: DataType::Int,
                },
                Column {
                    name: "name".into(),
                    ty: DataType::Text,
                },
                Column {
                    name: "active".into(),
                    ty: DataType::Bool,
                },
            ],
            first_page: 2,
            last_page: 2,
            indexes: vec![],
        });
        c
    }

    #[test]
    fn binds_create_index() {
        let c = catalog_with_users();
        let plan = bind_sql("CREATE INDEX ON users (id)", &c).unwrap();
        match &plan[0] {
            Plan::CreateIndex { table, column, .. } => {
                assert_eq!(table, "users");
                assert_eq!(*column, 0);
            }
            _ => panic!("expected CreateIndex"),
        }
        // Non-INT index column is rejected for now.
        assert!(matches!(
            bind_sql("CREATE INDEX ON users (name)", &c),
            Err(SqlError::Unsupported(_))
        ));
    }

    #[test]
    fn binds_create_table() {
        let c = Catalog::new();
        let plan = bind_sql("CREATE TABLE t (id INT, name TEXT, ok BOOLEAN)", &c).unwrap();
        match &plan[0] {
            Plan::CreateTable { name, columns } => {
                assert_eq!(name, "t");
                assert_eq!(columns.len(), 3);
                assert_eq!(columns[1].ty, DataType::Text);
            }
            _ => panic!("expected CreateTable"),
        }
    }

    #[test]
    fn binds_insert_with_coercion_and_arity_check() {
        let c = catalog_with_users();
        let plan = bind_sql("INSERT INTO users VALUES (1, 'ada', true)", &c).unwrap();
        match &plan[0] {
            Plan::Insert { table, rows } => {
                assert_eq!(table, "users");
                assert_eq!(
                    rows[0],
                    vec![Value::Int(1), Value::Text("ada".into()), Value::Bool(true)]
                );
            }
            _ => panic!("expected Insert"),
        }
        assert!(matches!(
            bind_sql("INSERT INTO users VALUES (1, 'ada')", &c),
            Err(SqlError::Arity(_))
        ));
        assert!(matches!(
            bind_sql("INSERT INTO users VALUES ('x', 'ada', true)", &c),
            Err(SqlError::TypeError(_))
        ));
    }

    #[test]
    fn binds_select_projection_and_where() {
        let c = catalog_with_users();
        let plan = bind_sql(
            "SELECT name, id FROM users WHERE id > 3 AND active = true",
            &c,
        )
        .unwrap();
        match &plan[0] {
            Plan::Select {
                table,
                projection,
                output_names,
                filter,
                ..
            } => {
                assert_eq!(table, "users");
                assert_eq!(projection, &[1, 0]);
                assert_eq!(output_names, &["name", "id"]);
                assert!(filter.is_some());
            }
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn select_star_expands_all_columns() {
        let c = catalog_with_users();
        let plan = bind_sql("SELECT * FROM users", &c).unwrap();
        match &plan[0] {
            Plan::Select { projection, .. } => assert_eq!(projection, &[0, 1, 2]),
            _ => panic!("expected Select"),
        }
    }

    #[test]
    fn rejects_unknown_table_and_column() {
        let c = catalog_with_users();
        assert!(matches!(
            bind_sql("SELECT * FROM nope", &c),
            Err(SqlError::UnknownTable(_))
        ));
        assert!(matches!(
            bind_sql("SELECT zzz FROM users", &c),
            Err(SqlError::UnknownColumn(_))
        ));
    }
}
