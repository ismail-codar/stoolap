// Copyright 2025 Stoolap Contributors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A filter over a view's rows carried into the view's own query.
//!
//! A view is read through its query, and the statement reading it filters
//! the rows the query gives. When the query only selects, projects and joins,
//! a conjunct of that filter comparing one of its columns with constants
//! holds of the same rows when the query's WHERE tests it on the expression
//! the column names. Adding it there lets the query's own planner narrow
//! its scans, where the view's rows would otherwise all be made first. The
//! reader still applies its whole filter, so the conjunct only prunes rows
//! the reader would drop.

use crate::parser::ast::{
    BetweenExpression, Expression, InExpression, InfixExpression, InfixOperator, LikeExpression,
    PrefixOperator, SelectStatement,
};

use crate::core::Value;

use super::utils::{
    combine_predicates_with_and, expression_contains_aggregate, flatten_and_predicates,
    value_to_expression,
};

/// `view`, the query of a view whose columns are `columns` (by the select
/// list's own names when the view has not fixed them yet), with the
/// conjuncts of `filter` it can test itself added to its WHERE; None when it
/// can test none. `scope` is the name the reader reads the view by; a bare
/// column name is the view's only when `bare` says the reader reads no
/// other source. `params` are the reader's parameter values
pub(crate) fn narrowed_view_query(
    view: &SelectStatement,
    columns: Option<&[String]>,
    filter: &Expression,
    scope: &str,
    bare: bool,
    params: &[Value],
) -> Option<SelectStatement> {
    if !plain_query(view) {
        return None;
    }
    let sources = view_column_sources(view, columns)?;
    let resolve = |expr: &Expression| -> Option<Expression> {
        let name = match expr {
            Expression::QualifiedIdentifier(q) if q.qualifier.value_lower == scope => {
                &q.name.value_lower
            }
            Expression::Identifier(id) if bare => &id.value_lower,
            _ => return None,
        };
        let mut found = sources
            .iter()
            .filter(|(n, _)| n.as_deref() == Some(name.as_str()));
        let (_, source) = found.next()?;
        // A name two columns share names neither
        if found.next().is_some() {
            return None;
        }
        source.clone()
    };
    let pushed: Vec<Expression> = flatten_and_predicates(filter)
        .iter()
        .filter_map(|conjunct| carried(conjunct, &resolve, params))
        .collect();
    let pushed = combine_predicates_with_and(pushed)?;
    let mut narrowed = view.clone();
    let where_clause = match narrowed.where_clause.take() {
        Some(own) => combine_predicates_with_and(vec![*own, pushed])?,
        None => pushed,
    };
    narrowed.where_clause = Some(Box::new(where_clause));
    Some(narrowed)
}

/// Whether `view` only selects, projects and joins: a filter on its rows
/// then holds of the rows its FROM gives before it projects them
fn plain_query(view: &SelectStatement) -> bool {
    !view.distinct
        && view.distinct_on.is_empty()
        && view.with.is_none()
        && view.group_by.columns.is_empty()
        && view.having.is_none()
        && view.window_defs.is_empty()
        && view.limit.is_none()
        && view.offset.is_none()
        && view.set_operations.is_empty()
        && view.table_expr.is_some()
        && !view
            .columns
            .iter()
            .any(|c| expression_contains_aggregate(c) || contains_window(c))
}

fn contains_window(expr: &Expression) -> bool {
    if matches!(expr, Expression::Window(_)) {
        return true;
    }
    let mut found = false;
    let _ = expr.try_for_each_child(&mut |child| {
        found |= contains_window(child);
        Ok::<(), ()>(())
    });
    found
}

/// Each output column of `view` by name, when it has one, with the column
/// of its FROM it reads when it reads one plainly; None when the names and
/// the select list do not pair up one to one
fn view_column_sources(
    view: &SelectStatement,
    columns: Option<&[String]>,
) -> Option<Vec<(Option<String>, Option<Expression>)>> {
    if columns.is_some_and(|c| c.len() != view.columns.len()) {
        return None;
    }
    view.columns
        .iter()
        .enumerate()
        .map(|(i, expr)| {
            let inner = match expr {
                Expression::Aliased(a) => a.expression.as_ref(),
                Expression::Star(_) | Expression::QualifiedStar(_) => return None,
                other => other,
            };
            let own = match expr {
                Expression::Aliased(a) => Some(a.alias.value_lower.to_string()),
                Expression::Identifier(id) => Some(id.value_lower.to_string()),
                Expression::QualifiedIdentifier(q) => Some(q.name.value_lower.to_string()),
                _ => None,
            };
            let name = match columns {
                Some(columns) => Some(columns[i].to_lowercase()),
                None => own,
            };
            let plain = matches!(
                inner,
                Expression::Identifier(_) | Expression::QualifiedIdentifier(_)
            );
            Some((name, plain.then(|| inner.clone())))
        })
        .collect()
}

/// `conjunct` over the view's FROM when it compares one view column with
/// constants; None for any other conjunct
fn carried(
    conjunct: &Expression,
    resolve: &impl Fn(&Expression) -> Option<Expression>,
    params: &[Value],
) -> Option<Expression> {
    match conjunct {
        Expression::Infix(infix) if comparison(infix.op_type) => {
            let (left, right) = if let Some(right) = constant(&infix.right, params) {
                (resolve(&infix.left)?, right)
            } else {
                (constant(&infix.left, params)?, resolve(&infix.right)?)
            };
            Some(Expression::Infix(InfixExpression {
                token: infix.token.clone(),
                left: Box::new(left),
                operator: infix.operator.clone(),
                op_type: infix.op_type,
                right: Box::new(right),
            }))
        }
        Expression::Between(between) => Some(Expression::Between(BetweenExpression {
            token: between.token.clone(),
            lower: Box::new(constant(&between.lower, params)?),
            upper: Box::new(constant(&between.upper, params)?),
            expr: Box::new(resolve(&between.expr)?),
            not: between.not,
        })),
        Expression::In(in_expr) => Some(Expression::In(InExpression {
            token: in_expr.token.clone(),
            right: Box::new(constant_list(&in_expr.right, params)?),
            left: Box::new(resolve(&in_expr.left)?),
            not: in_expr.not,
        })),
        Expression::Like(like) => {
            let escape = match like.escape.as_deref() {
                Some(escape) => Some(Box::new(constant(escape, params)?)),
                None => None,
            };
            Some(Expression::Like(LikeExpression {
                token: like.token.clone(),
                pattern: Box::new(constant(&like.pattern, params)?),
                left: Box::new(resolve(&like.left)?),
                operator: like.operator.clone(),
                escape,
            }))
        }
        _ => None,
    }
}

fn comparison(op: InfixOperator) -> bool {
    matches!(
        op,
        InfixOperator::Equal
            | InfixOperator::NotEqual
            | InfixOperator::LessThan
            | InfixOperator::LessEqual
            | InfixOperator::GreaterThan
            | InfixOperator::GreaterEqual
    )
}

/// `expr` as the view's query can read it when it is a literal, a negated or
/// plus-signed one, or a parameter `params` binds to a number, text or
/// boolean, which goes as its value's literal: the view's query runs without
/// the reader's parameters
fn constant(expr: &Expression, params: &[Value]) -> Option<Expression> {
    match expr {
        Expression::IntegerLiteral(_)
        | Expression::FloatLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_) => Some(expr.clone()),
        // Slots are 1-indexed
        Expression::Parameter(p) => match params.get(p.index.checked_sub(1)?)? {
            value @ (Value::Integer(_) | Value::Float(_) | Value::Text(_) | Value::Boolean(_)) => {
                Some(value_to_expression(value))
            }
            _ => None,
        },
        Expression::Prefix(p)
            if matches!(p.op_type, PrefixOperator::Negate | PrefixOperator::Plus) =>
        {
            let mut prefix = p.clone();
            prefix.right = Box::new(constant(&p.right, params)?);
            Some(Expression::Prefix(prefix))
        }
        _ => None,
    }
}

fn constant_list(expr: &Expression, params: &[Value]) -> Option<Expression> {
    match expr {
        Expression::List(list) if !list.elements.is_empty() => {
            let mut bound = list.clone();
            bound.elements = list
                .elements
                .iter()
                .map(|e| constant(e, params))
                .collect::<Option<_>>()?;
            Some(Expression::List(bound))
        }
        Expression::ExpressionList(list) if !list.expressions.is_empty() => {
            let mut bound = list.clone();
            bound.expressions = list
                .expressions
                .iter()
                .map(|e| constant(e, params))
                .collect::<Option<_>>()?;
            Some(Expression::ExpressionList(bound))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ast::Statement;

    fn select(sql: &str) -> SelectStatement {
        match crate::parser::parse_sql(sql).unwrap().remove(0) {
            Statement::Select(s) => s,
            other => panic!("not a select: {other:?}"),
        }
    }

    fn filter(sql: &str) -> Expression {
        *select(&format!("SELECT 1 FROM t p, t v, t f WHERE {sql}"))
            .where_clause
            .unwrap()
    }

    /// The narrowed query of a reader that binds no parameters
    fn narrowed_view_query(
        view: &SelectStatement,
        columns: Option<&[String]>,
        filter: &Expression,
        scope: &str,
        bare: bool,
    ) -> Option<SelectStatement> {
        super::narrowed_view_query(view, columns, filter, scope, bare, &[])
    }

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    const VIEW: &str = "SELECT ep.element_id, pv.value, ep.field_id \
        FROM element_properties ep LEFT JOIN property_values pv ON pv.id = ep.value_id";

    #[test]
    fn a_comparison_with_a_constant_goes_to_the_column_it_names() {
        let view = select(VIEW);
        let columns = cols(&["element_id", "value", "field_id"]);
        let f = filter("p.element_id = 1500 AND p.field_id BETWEEN 1 AND 9");
        let narrowed = narrowed_view_query(&view, Some(&columns), &f, "p", false).unwrap();
        let w = narrowed.where_clause.unwrap().to_string();
        assert!(w.contains("ep.element_id = 1500"), "{w}");
        assert!(w.contains("ep.field_id BETWEEN 1 AND 9"), "{w}");

        // A parameter goes as its value, which the view's query reads without parameters
        let f = filter("p.element_id = $1 AND p.field_id IN ($2, 3)");
        let params = [Value::Integer(1500), Value::Integer(7)];
        let narrowed =
            super::narrowed_view_query(&view, Some(&columns), &f, "p", false, &params).unwrap();
        let w = narrowed.where_clause.unwrap().to_string();
        assert!(w.contains("ep.element_id = 1500"), "{w}");
        assert!(w.contains("ep.field_id IN (7, 3)"), "{w}");
        assert!(!w.contains('$'), "{w}");

        // One left unbound, or bound to NULL, stays with the reader
        for params in [&[][..], &[Value::null_unknown()][..]] {
            assert!(
                super::narrowed_view_query(&view, Some(&columns), &f, "p", false, params).is_none()
            );
        }
    }

    #[test]
    fn a_bare_name_goes_only_when_the_reader_reads_the_view_alone() {
        let view = select(VIEW);
        let columns = cols(&["element_id", "value", "field_id"]);
        let f = filter("element_id IN (1, 2)");
        assert!(narrowed_view_query(&view, Some(&columns), &f, "properties", false).is_none());
        let narrowed = narrowed_view_query(&view, Some(&columns), &f, "properties", true).unwrap();
        assert!(narrowed
            .where_clause
            .unwrap()
            .to_string()
            .contains("ep.element_id IN"));
    }

    #[test]
    fn conjuncts_the_query_cannot_test_stay_with_the_reader() {
        let view = select(VIEW);
        let columns = cols(&["element_id", "value", "field_id"]);
        // Another source's column, two view columns, an OR, a function
        for sql in [
            "p.element_id = f.id",
            "p.element_id = p.field_id",
            "p.element_id = 1 OR p.field_id = 2",
            "lower(p.value) LIKE '%a%'",
        ] {
            assert!(
                narrowed_view_query(&view, Some(&columns), &filter(sql), "p", false).is_none(),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_query_that_groups_limits_or_is_distinct_keeps_its_rows() {
        let columns = cols(&["a"]);
        let f = filter("v.a = 1");
        for sql in [
            "SELECT a FROM t GROUP BY a",
            "SELECT DISTINCT a FROM t",
            "SELECT a FROM t LIMIT 5",
            "SELECT a FROM t UNION SELECT a FROM u",
            "SELECT count(*) AS a FROM t",
            "SELECT row_number() OVER () AS a FROM t",
        ] {
            assert!(
                narrowed_view_query(&select(sql), Some(&columns), &f, "v", false).is_none(),
                "{sql}"
            );
        }
    }

    #[test]
    fn names_the_view_has_not_fixed_come_from_its_select_list() {
        let view = select(VIEW);
        let narrowed =
            narrowed_view_query(&view, None, &filter("p.value = 'x'"), "p", false).unwrap();
        let w = narrowed.where_clause.unwrap().to_string();
        assert!(w.contains("pv.value = 'x'"), "{w}");
        // A select list with a star names no column
        let star = select("SELECT * FROM t");
        assert!(narrowed_view_query(&star, None, &filter("v.a = 1"), "v", false).is_none());
    }

    #[test]
    fn the_names_a_view_fixed_win_over_its_select_list() {
        // CREATE VIEW v (x, y) AS SELECT a, b FROM t
        let view = select("SELECT a, b FROM t");
        let columns = cols(&["x", "y"]);
        assert!(
            narrowed_view_query(&view, Some(&columns), &filter("v.a = 1"), "v", false).is_none()
        );
        let narrowed =
            narrowed_view_query(&view, Some(&columns), &filter("v.y = 1"), "v", false).unwrap();
        let w = narrowed.where_clause.unwrap().to_string();
        assert!(w.contains("b = 1") && !w.contains("y"), "{w}");
    }

    #[test]
    fn a_computed_column_keeps_its_conjuncts_and_its_own_where_stays() {
        let view = select("SELECT a + 1 AS b, c FROM t WHERE c > 0");
        let columns = cols(&["b", "c"]);
        let narrowed = narrowed_view_query(
            &view,
            Some(&columns),
            &filter("v.b = 2 AND v.c < 9"),
            "v",
            false,
        )
        .unwrap();
        let w = narrowed.where_clause.unwrap().to_string();
        assert!(
            w.contains("c > 0") && w.contains("c < 9") && !w.contains("+ 1"),
            "{w}"
        );
    }
}
