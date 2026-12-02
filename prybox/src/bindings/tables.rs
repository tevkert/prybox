//! The backend of the fluent table queries, such as `db.books.where("id", 3).first()`.
//!
//! The JavaScript `Query` collects its clauses into a plain spec. Each terminal method sends the
//! spec here, where it becomes a Laravel query [`Builder`]. The builder quotes identifiers and
//! binds every value as a parameter, so neither column names nor values can inject SQL. Column
//! names are also checked against the introspected schema first, for a helpful error.

use laravel::db::{self, Builder, Condition, Values, col};
use serde::Deserialize;
use serde_json::{Value as Json, json};

use super::{Args, laravel_error};
use crate::convert;
use crate::engine::HostError;
use crate::guard::{self, Effect};
use crate::schema::TableInfo;
use crate::session::State;

#[derive(Debug, Deserialize)]
pub(crate) struct Spec {
    pub table: String,
    #[serde(default)]
    wheres: Vec<Where>,
    #[serde(default)]
    select: Option<Vec<Selected>>,
    #[serde(default)]
    orders: Vec<OrderBy>,
    #[serde(default)]
    joins: Vec<JoinSpec>,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    havings: Vec<HavingSpec>,
    #[serde(default)]
    distinct: bool,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    offset: Option<u64>,
    /// A model's builder scopes, such as `Post.trending()`, applied to the whole query.
    #[serde(default)]
    scopes: Vec<String>,
    /// The connection, from `db.connection("..").table(..)`; `None` for the default one.
    #[serde(default)]
    pub connection: Option<String>,
}

/// How a clause joins the clauses before it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Boolean {
    #[default]
    And,
    Or,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Where {
    Basic {
        column: String,
        operator: String,
        value: Json,
        #[serde(default)]
        boolean: Boolean,
    },
    In {
        column: String,
        values: Vec<Json>,
        #[serde(default)]
        boolean: Boolean,
    },
    NotIn {
        column: String,
        values: Vec<Json>,
        #[serde(default)]
        boolean: Boolean,
    },
    Null {
        column: String,
        #[serde(default)]
        boolean: Boolean,
    },
    NotNull {
        column: String,
        #[serde(default)]
        boolean: Boolean,
    },
    Between {
        column: String,
        values: Vec<Json>,
        #[serde(default)]
        boolean: Boolean,
    },
    /// `where(q => q.where(..).orWhere(..))`: clauses in parentheses.
    Group {
        wheres: Vec<Where>,
        #[serde(default)]
        boolean: Boolean,
    },
    /// `whereHas("books", q => ..)` and `whereDoesntHave(..)`, on a model query.
    Has {
        relation: String,
        #[serde(default)]
        wheres: Vec<Where>,
        #[serde(default)]
        negate: bool,
        #[serde(default)]
        boolean: Boolean,
    },
    /// `whereRaw(..)`: SQL, as written.
    Raw {
        sql: String,
        #[serde(default)]
        boolean: Boolean,
    },
    /// A model's condition scope, such as `Post.popular()`.
    Scope {
        name: String,
        #[serde(default)]
        boolean: Boolean,
    },
}

impl Where {
    const fn boolean(&self) -> Boolean {
        match self {
            Self::Basic { boolean, .. }
            | Self::In { boolean, .. }
            | Self::NotIn { boolean, .. }
            | Self::Null { boolean, .. }
            | Self::NotNull { boolean, .. }
            | Self::Between { boolean, .. }
            | Self::Group { boolean, .. }
            | Self::Has { boolean, .. }
            | Self::Raw { boolean, .. }
            | Self::Scope { boolean, .. } => *boolean,
        }
    }
}

#[derive(Debug, Deserialize)]
struct OrderBy {
    #[serde(default)]
    column: Option<String>,
    #[serde(default)]
    direction: String,
    /// `orderByRaw(..)`: SQL, as written.
    #[serde(default)]
    raw: Option<String>,
}

/// One entry of `select(..)`: a column (`"title"`, `"users.name as author"`), an aggregate
/// (`db.count("id").as("books")`), or SQL from `selectRaw(..)`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Selected {
    Column(String),
    Aggregate {
        aggregate: String,
        column: String,
        alias: Option<String>,
    },
    Raw {
        raw: String,
    },
}

/// `join("users", "users.id", "=", "books.user_id")`, and its `left`, `right`, and `cross` kinds.
#[derive(Debug, Deserialize)]
struct JoinSpec {
    kind: String,
    table: String,
    #[serde(default)]
    first: Option<String>,
    #[serde(default)]
    operator: Option<String>,
    #[serde(default)]
    second: Option<String>,
}

/// `having("books", ">", 1)`, `having(db.count("id"), ">", 1)`, or `havingRaw(..)`.
#[derive(Debug, Deserialize)]
struct HavingSpec {
    #[serde(default)]
    column: Option<String>,
    #[serde(default)]
    aggregate: Option<AggregateSpec>,
    #[serde(default)]
    operator: String,
    #[serde(default)]
    value: Json,
    #[serde(default)]
    raw: Option<String>,
    #[serde(default)]
    boolean: Boolean,
}

#[derive(Debug, Deserialize)]
struct AggregateSpec {
    aggregate: String,
    column: String,
}

/// SQL a script wrote, as the query builder's raw fragment, through `db::raw!`'s documented form
/// for SQL built at run time. Scripts already run any SQL through `db.query`, and the session's
/// guards check every statement, raw or not.
fn raw(sql: &str) -> db::Raw {
    db::raw!(laravel::db::sqlx::AssertSqlSafe(sql.to_owned()))
}

/// `count(column)` and its siblings, on the query builder's own expressions.
fn aggregate(function: &str, column: &str) -> Result<db::Expr, HostError> {
    let expr = col(column);
    Ok(match function {
        "count" => expr.count(),
        "count_distinct" => expr.count_distinct(),
        "sum" => expr.sum(),
        "avg" => expr.avg(),
        "min" => expr.min(),
        "max" => expr.max(),
        other => return Err(HostError::new(format!("unknown aggregate `{other}`"))),
    })
}

/// `expr operator rhs`, with the operators `where` takes.
fn compare(expr: db::Expr, operator: &str, rhs: impl db::IntoExpr) -> Result<Condition, HostError> {
    Ok(match operator {
        "=" | "==" => expr.eq(rhs),
        "!=" | "<>" => expr.ne(rhs),
        "<" => expr.lt(rhs),
        "<=" => expr.le(rhs),
        ">" => expr.gt(rhs),
        ">=" => expr.ge(rhs),
        "like" => expr.like(rhs),
        "not like" => !expr.like(rhs),
        other => return Err(HostError::new(format!("unsupported operator `{other}`"))),
    })
}

/// The names `as` gives in raw SQL, such as `n` in `"user_id, count(*) as n"`, so later clauses
/// may use them.
fn raw_aliases(sql: &str) -> Vec<String> {
    let lower = sql.to_ascii_lowercase();
    lower
        .match_indices(" as ")
        .filter_map(|(at, _)| {
            let rest = sql[at + 4..].trim_start();
            let name: String = rest
                .trim_start_matches(['"', '`', '['])
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            (!name.is_empty()).then_some(name)
        })
        .collect()
}

/// `orderByRaw("pages desc")`: the SQL without its trailing direction, and that direction, since
/// the query builder adds its own. It can't follow `nulls first` or `nulls last`.
fn raw_order(sql: &str) -> Result<(&str, bool), HostError> {
    let trimmed = sql.trim_end();
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("nulls first") || lower.ends_with("nulls last") {
        return Err(HostError::new(
            "orderByRaw(..) can't end with `nulls first` or `nulls last`, since the query builder adds a direction after it; order by the null test first, as in orderByRaw(\"isbn is null\").orderBy(\"isbn\", \"desc\")",
        ));
    }
    for (word, descending) in [("desc", true), ("asc", false)] {
        if trimmed.len() > word.len() && trimmed[trimmed.len() - word.len()..].eq_ignore_ascii_case(word) {
            let rest = &trimmed[..trimmed.len() - word.len()];
            if rest.ends_with(char::is_whitespace) {
                return Ok((rest.trim_end(), descending));
            }
        }
    }
    Ok((trimmed, false))
}

/// Whether a selection, as written (`"title"`, `"books.title"`, `"books.*"`, an alias), gives the
/// value `pluck(column)` asks for: a qualified column only by that table.
fn selects(picked: &str, column: &str) -> bool {
    if picked == "*" || picked == column {
        return true;
    }
    match column.rsplit_once('.') {
        Some((table, _)) => picked == format!("{table}.*"),
        None => picked.ends_with(".*") || picked.rsplit_once('.').is_some_and(|(_, bare)| bare == column),
    }
}

/// `"users.name as author"` as the column and its alias.
fn split_alias(column: &str) -> (&str, Option<&str>) {
    let lower = column.to_ascii_lowercase();
    match lower.find(" as ") {
        Some(at) => (column[..at].trim(), Some(column[at + 4..].trim())),
        None => (column.trim(), None),
    }
}

/// The columns a query may name: its table's, its joined tables' (by name or alias), and the
/// names its selections give values.
#[derive(Clone, Debug, Default)]
pub(crate) struct Columns {
    base: Option<TableInfo>,
    joined: Vec<(String, Option<TableInfo>)>,
    aliases: Vec<String>,
}

impl Columns {
    fn of(base: Option<TableInfo>) -> Self {
        Self {
            base,
            ..Self::default()
        }
    }

    /// The column's table, as far as the schema says.
    fn table_of(&self, column: &str) -> Option<&TableInfo> {
        match column.rsplit_once('.') {
            Some((qualifier, _)) => {
                let base = self.base.as_ref().filter(|table| table.name == qualifier);
                base.or_else(|| {
                    self.joined
                        .iter()
                        .find(|(name, _)| name == qualifier)
                        .and_then(|(_, table)| table.as_ref())
                })
                .or(if self.joined.is_empty() {
                    self.base.as_ref()
                } else {
                    None
                })
            }
            None => {
                let bare = column;
                if self.base.as_ref().is_some_and(|table| table.column(bare).is_some()) {
                    return self.base.as_ref();
                }
                self.joined
                    .iter()
                    .filter_map(|(_, table)| table.as_ref())
                    .find(|table| table.column(bare).is_some())
            }
        }
    }

    fn type_of(&self, column: &str) -> Option<&str> {
        let bare = column.rsplit('.').next().unwrap_or(column);
        self.table_of(column)?
            .column(bare)
            .map(crate::schema::ColumnInfo::bind_type)
    }

    fn check(&self, column: &str) -> Result<(), HostError> {
        let Some(base) = &self.base else { return Ok(()) };
        let bare = column.rsplit('.').next().unwrap_or(column);
        if let Some((qualifier, _)) = column.rsplit_once('.') {
            if !self.joined.is_empty()
                && qualifier != base.name
                && !self.joined.iter().any(|(name, _)| name == qualifier)
            {
                let mut names: Vec<&str> = vec![base.name.as_str()];
                names.extend(self.joined.iter().map(|(name, _)| name.as_str()));
                return Err(HostError::new(format!(
                    "no table `{qualifier}` in this query; it reads {}",
                    names.join(", ")
                )));
            }
            return match self.table_of(column) {
                Some(table) if table.column(bare).is_none() => Err(HostError::new(format!(
                    "`{}` has no column `{bare}`{}",
                    table.name,
                    suggest(bare, table.columns.iter().map(|c| c.name.as_str()))
                ))),
                _ => Ok(()),
            };
        }
        if self.aliases.iter().any(|alias| alias == column) || self.table_of(column).is_some() {
            return Ok(());
        }
        // A joined table the schema doesn't know may have it...
        if self.joined.iter().any(|(_, table)| table.is_none()) {
            return Ok(());
        }
        Err(HostError::new(format!(
            "`{}` has no column `{column}`{}",
            base.name,
            suggest(column, base.columns.iter().map(|c| c.name.as_str()))
        )))
    }
}

/// The clauses of a spec, which apply to a table's builder or a model's.
#[derive(Clone, Debug, Default)]
pub(crate) struct Plan {
    condition: Option<Condition>,
    orders: Vec<db::Order>,
    limit: Option<u64>,
    offset: Option<u64>,
    /// Builder scopes to apply, by name, on a model query.
    pub scopes: Vec<String>,
}

impl Plan {
    /// Apply the clauses to `builder`. Builder scopes are the model's to apply.
    pub(crate) fn apply<M>(self, mut builder: Builder<M>) -> Builder<M> {
        if let Some(condition) = self.condition {
            builder = builder.filter(condition);
        }
        for order in self.orders {
            builder = builder.order_by(order);
        }
        if let Some(limit) = self.limit {
            builder = builder.limit(limit);
        }
        if let Some(offset) = self.offset {
            builder = builder.offset(offset);
        }
        builder
    }
}

/// A spec turned into a builder, with what the terminal methods need to know about it.
pub(crate) struct Compiled {
    builder: Builder,
    pub plan: Plan,
    table: Option<TableInfo>,
    /// The connection the query runs on, or `None` for the default one.
    connection: Option<String>,
    driver: db::Driver,
    pub constrained: bool,
    /// Whether the spec picks columns, which a model query can't do: a model needs every column.
    pub selected: bool,
    /// Whether the spec joins or groups, which only a table's rows can show.
    pub reshaped: bool,
    /// Whether this is a model's query, such as `User.where(..)`, rather than a raw table's.
    model: bool,
    /// The names a `select(..)` gives its values, with `*` for every column or raw SQL.
    selection: Vec<String>,
    columns: Columns,
}

impl Compiled {
    pub(crate) fn column_type(&self, column: &str) -> Option<&str> {
        self.columns.type_of(column)
    }

    pub(crate) fn bind(&self, column: &str, value: &Json) -> db::Value<'static> {
        convert::bind_for_column(value, self.column_type(column), self.driver)
    }

    /// The table's name, bare.
    fn table_ident(&self) -> String {
        self.table.as_ref().map_or_else(String::new, |table| table.name.clone())
    }

    fn table_name(&self) -> String {
        self.table
            .as_ref()
            .map_or_else(|| "the table".into(), |table| format!("`{}`", table.name))
    }

    /// The primary key, qualified by the table's name when the query joins others that may have a
    /// column of the same name.
    fn key(&self) -> String {
        let key = self.table.as_ref().map_or("id", TableInfo::key);
        match &self.table {
            Some(table) if !self.columns.joined.is_empty() => format!("{}.{key}", table.name),
            _ => key.to_owned(),
        }
    }

    /// The query's own connection, for work outside its builder.
    fn connection(&self) -> laravel::Result<db::AnyConnection> {
        match &self.connection {
            Some(name) => db::connection(name),
            None => db::default_connection(),
        }
    }

    /// A query on the same table and connection, without the clauses.
    fn table_query(&self) -> Builder {
        let mut builder = db::table(self.table_ident().as_str());
        if let Some(name) = &self.connection {
            builder = builder.connection(name.as_str());
        }
        builder
    }

    /// Refuse to read a model's secret column, such as a password hash, as `pluck` refuses.
    ///
    /// Only a model's query: a raw table returns its rows as stored, secrets too, so refusing one
    /// column there would protect nothing.
    fn check_not_secret(&self, state: &State, column: &str) -> Result<(), HostError> {
        if !self.model {
            return Ok(());
        }
        match super::models::secret_owner(state, self.connection.as_deref(), &self.table_ident(), column) {
            Some(model) => Err(HostError::new(format!(
                "`{}.{column}` is secret, so the `{}` model won't show it",
                self.table_ident(),
                model.name
            ))),
            None => Ok(()),
        }
    }
}

/// A column's value as prybox shows any other, so laravel-rust's own aggregates can return a value
/// of any type.
struct Shown(Json);

impl db::Decode for Shown {
    fn decode(row: &db::AnyRow, index: usize) -> laravel::Result<Self> {
        convert::column_to_json(row, index).map(Shown)
    }
}

pub(crate) async fn call(state: &State, name: &str, args: Args) -> Result<Json, HostError> {
    // A model query reaches here for what returns plain values (pluck, sum, ...), and keeps its
    // model for relations and condition scopes.
    let model_name = args.raw(0)["model"].as_str().map(str::to_owned);
    let model = model_name.and_then(|name| state.models.iter().find(|model| model.name == name).copied());
    let spec: Spec = args.get(0)?;
    let connection = model
        .as_ref()
        .map_or(spec.connection.clone(), |model| model.connection.map(str::to_owned));
    state
        .prepare_connection(connection.as_deref())
        .await
        .map_err(laravel_error)?;
    prepare(state, &spec, model.as_ref()).await;
    if let Some(scope) = spec.scopes.first() {
        return Err(HostError::new(format!(
            "`{scope}` reshapes the query, so it works with get, first, count, exists, and pluck; filter with a where or a condition scope here"
        )));
    }
    let compiled = compile(state, spec, model.as_ref())?;
    let mode = state.mode();
    let writes = matches!(
        name,
        "table.insert" | "table.create" | "table.update" | "table.delete" | "table.increment"
    );
    if writes && compiled.reshaped {
        return Err(HostError::new(
            "joins, groups, and distinct are for reading; write through the table's own query",
        ));
    }

    match name {
        "table.get" => {
            let rows = state
                .in_transaction(compiled.builder.into_query().select())
                .await
                .map_err(laravel_error)?;
            convert::rows_to_json(&rows).map_err(laravel_error)
        }
        "table.first" => first(state, compiled.builder).await,
        "table.find" => {
            let id = args.raw(1);
            let key = compiled.key();
            let value = compiled.bind(&key, &id);
            first(state, compiled.builder.filter(col(&key).eq(value))).await
        }
        "table.count" => Ok(json!(
            state
                .in_transaction(compiled.builder.count())
                .await
                .map_err(laravel_error)?
        )),
        "table.exists" => Ok(json!(
            state
                .in_transaction(compiled.builder.exists())
                .await
                .map_err(laravel_error)?
        )),
        "table.pluck" => {
            let column: String = args.get(1)?;
            compiled.columns.check(&column)?;
            compiled.check_not_secret(state, &column)?;
            let name = column.rsplit('.').next().unwrap_or(&column).to_owned();
            // A query whose selection has the column keeps it, as Laravel's `pluck` does, so its
            // aliases still work in `having`; the value comes from the row by name...
            let selected = compiled.selected && compiled.selection.iter().any(|picked| selects(picked, &column));
            let query = if selected {
                compiled.builder.into_query()
            } else {
                compiled.builder.select([col(&column)]).into_query()
            };
            let rows = state.in_transaction(query.select()).await.map_err(laravel_error)?;
            let rows = convert::rows_to_json(&rows).map_err(laravel_error)?;
            Ok(Json::Array(
                rows.as_array()
                    .into_iter()
                    .flatten()
                    .map(|row| {
                        let fields = row.as_object();
                        let value = if selected {
                            fields.and_then(|o| o.get(&name).cloned())
                        } else {
                            fields.and_then(|o| o.values().next().cloned())
                        };
                        value.unwrap_or(Json::Null)
                    })
                    .collect(),
            ))
        }
        "table.aggregate" => {
            let function: String = args.get(1)?;
            let column: String = args.get(2)?;
            compiled.columns.check(&column)?;
            compiled.check_not_secret(state, &column)?;
            // Through laravel-rust's own aggregates, which read a limited, distinct, or grouped
            // query as a derived table, and refuse a grouped one...
            let temporal = compiled.column_type(&column).is_some_and(|kind| {
                let kind = kind.to_ascii_uppercase();
                kind.contains("TIME") || kind.contains("DATE")
            });
            let builder = compiled.builder;
            let column = column.as_str();
            let value = match function.as_str() {
                // A sum of no rows is 0, as in Laravel.
                "sum" => state
                    .in_transaction(builder.sum::<Shown>(column))
                    .await
                    .map(|sum| sum.map_or(json!(0), |sum| sum.0)),
                "avg" => state
                    .in_transaction(builder.avg(column))
                    .await
                    .map(|avg| avg.map_or(Json::Null, convert::float)),
                "min" => state
                    .in_transaction(builder.min::<Shown>(column))
                    .await
                    .map(|min| min.map_or(Json::Null, |min| min.0)),
                "max" => state
                    .in_transaction(builder.max::<Shown>(column))
                    .await
                    .map(|max| max.map_or(Json::Null, |max| max.0)),
                other => return Err(HostError::new(format!("unknown aggregate `{other}`"))),
            };
            let value = value.map_err(laravel_error)?;
            // An expression has no declared type, so a SQLite date reads as stored; show it as
            // the column's rows show it...
            Ok(if temporal { convert::instant(value) } else { value })
        }
        "table.toSql" => {
            let sql = compiled.builder.to_sql().map_err(laravel_error)?;
            let bindings: Vec<Json> = sql.bindings().iter().map(convert::value_json).collect();
            Ok(json!({ "sql": sql.text(), "bindings": bindings }))
        }

        "table.insert" => {
            let rows: Vec<serde_json::Map<String, Json>> = args.get(1)?;
            guard::check(
                mode,
                Effect::DatabaseWrite,
                &format!("inserting into {}", compiled.table_name()),
            )?;
            for row in &rows {
                super::models::check_secret_columns(
                    state,
                    compiled.connection.as_deref(),
                    &compiled.table_ident(),
                    row.keys(),
                )?;
            }
            if rows.is_empty() {
                return Ok(json!(0));
            }
            // One INSERT needs the same columns in every row. Rows that leave out different
            // columns go in separate statements, so the database still fills in its defaults,
            // inside one transaction so the insert is all or nothing...
            let mut groups: Vec<(Vec<&String>, Vec<Values>)> = Vec::new();
            for row in &rows {
                let columns: Vec<&String> = row.keys().collect();
                let row = values(&compiled, row, true)?;
                match groups.last_mut() {
                    Some((last, group)) if *last == columns => group.push(row),
                    _ => groups.push((columns, vec![row])),
                }
            }
            let connection = compiled.connection().map_err(laravel_error)?;
            let builder = compiled.builder;
            let inserted = state
                .in_transaction(async move {
                    if groups.len() == 1 {
                        let (_, rows) = groups.pop().expect("one group");
                        return builder.insert(rows).await;
                    }
                    connection
                        .transaction(async |_| {
                            let mut inserted = 0;
                            for (_, rows) in groups {
                                inserted += builder.insert(rows).await?;
                            }
                            Ok(inserted)
                        })
                        .await
                })
                .await
                .map_err(laravel_error)?;
            Ok(json!(inserted))
        }
        "table.create" => {
            let attributes: serde_json::Map<String, Json> = args.get(1)?;
            guard::check(
                mode,
                Effect::DatabaseWrite,
                &format!("creating a row in {}", compiled.table_name()),
            )?;
            super::models::check_secret_columns(
                state,
                compiled.connection.as_deref(),
                &compiled.table_ident(),
                attributes.keys(),
            )?;
            create(state, &compiled, &attributes).await
        }
        "table.update" => {
            let changes: serde_json::Map<String, Json> = args.get(1)?;
            let everything: bool = args.get_or(2, false)?;
            guard::check(
                mode,
                Effect::DatabaseWrite,
                &format!("updating {}", compiled.table_name()),
            )?;
            super::models::check_secret_columns(
                state,
                compiled.connection.as_deref(),
                &compiled.table_ident(),
                changes.keys(),
            )?;
            require_constraint(&compiled, everything, "update", "updateAll")?;
            let mut values = values(&compiled, &changes, false)?;
            if compiled
                .table
                .as_ref()
                .is_some_and(|table| table.column("updated_at").is_some_and(is_timestamp))
                && !changes.contains_key("updated_at")
            {
                values = values.set("updated_at", db::Value::Timestamp(Some(laravel::now().timestamp())));
            }
            Ok(json!(
                state
                    .in_transaction(compiled.builder.update(values))
                    .await
                    .map_err(laravel_error)?
            ))
        }
        "table.delete" => {
            let everything: bool = args.get_or(1, false)?;
            guard::check(
                mode,
                Effect::DatabaseWrite,
                &format!("deleting from {}", compiled.table_name()),
            )?;
            require_constraint(&compiled, everything, "delete", "deleteAll")?;
            Ok(json!(
                state
                    .in_transaction(compiled.builder.delete())
                    .await
                    .map_err(laravel_error)?
            ))
        }
        "table.increment" => {
            let column: String = args.get(1)?;
            let amount: f64 = args.get(2)?;
            check_column(compiled.table.as_ref(), &column)?;
            guard::check(
                mode,
                Effect::DatabaseWrite,
                &format!("incrementing {}.{column}", compiled.table_name()),
            )?;
            require_constraint(&compiled, false, "increment", "where(...)")?;
            let changed = if amount.fract() == 0.0 {
                #[allow(clippy::cast_possible_truncation)]
                let amount = amount as i64;
                state.in_transaction(compiled.builder.increment(&column, amount)).await
            } else {
                state.in_transaction(compiled.builder.increment(&column, amount)).await
            };
            Ok(json!(changed.map_err(laravel_error)?))
        }

        other => Err(HostError::new(format!("unknown prybox function `{other}`"))),
    }
}

async fn first(state: &State, builder: Builder) -> Result<Json, HostError> {
    let row = state
        .in_transaction(builder.limit(1).into_query().select_one())
        .await
        .map_err(laravel_error)?;
    row.map_or(Ok(Json::Null), |row| convert::row_to_json(&row).map_err(laravel_error))
}

/// Insert one row and return it as the database stored it, with its key and defaults.
async fn create(
    state: &State,
    compiled: &Compiled,
    attributes: &serde_json::Map<String, Json>,
) -> Result<Json, HostError> {
    let row = values(compiled, attributes, true)?;
    // The primary key's columns, `id` when the schema doesn't say...
    let keys: Vec<String> = match &compiled.table {
        Some(table) => table.primary_key.clone(),
        None => vec!["id".to_owned()],
    };
    let generated = match (keys.as_slice(), &compiled.table) {
        ([key], _) if attributes.contains_key(key) => None,
        ([key], None) => Some(key.clone()),
        ([key], Some(table)) => table
            .column(key)
            .filter(|column| column.auto_increment || is_integer(&column.type_name))
            .map(|_| key.clone()),
        _ => None,
    };

    let found: Vec<(String, Json)> = if let Some(key) = generated {
        let id = state
            .in_transaction(compiled.builder.insert_get_id(row, &key))
            .await
            .map_err(laravel_error)?;
        vec![(key, json!(id))]
    } else {
        state
            .in_transaction(compiled.builder.insert(row))
            .await
            .map_err(laravel_error)?;
        keys.iter()
            .map_while(|key| {
                attributes
                    .get(key)
                    .filter(|value| !value.is_null())
                    .map(|value| (key.clone(), value.clone()))
            })
            .collect()
    };

    // Without the whole key, such as when the database generates a UUID, the row can't be found
    // again: return what was written...
    if found.is_empty() || found.len() != keys.len() {
        return Ok(Json::Object(attributes.clone()));
    }
    let mut lookup = if compiled.table.is_some() {
        compiled.table_query()
    } else {
        compiled.builder.clone()
    };
    for (key, value) in &found {
        lookup = lookup.filter(col(key).eq(compiled.bind(key, value)));
    }
    first(state, lookup).await
}

/// Whether a column can hold the time `created_at` and `updated_at` are filled with: a date
/// column, or text, but not a number such as a Unix time.
fn is_timestamp(column: &crate::schema::ColumnInfo) -> bool {
    let kind = column.type_name.to_ascii_uppercase();
    !["INT", "NUMERIC", "DECIMAL", "REAL", "FLOAT", "DOUBLE", "BOOL"]
        .iter()
        .any(|number| kind.contains(number))
}

fn is_integer(type_name: &str) -> bool {
    convert::is_integer(&type_name.to_ascii_uppercase())
}

/// The values for an insert or update, with timestamps filled in on insert.
fn values(compiled: &Compiled, row: &serde_json::Map<String, Json>, inserting: bool) -> Result<Values, HostError> {
    let mut values = Values::new();
    for (column, value) in row {
        check_column(compiled.table.as_ref(), column)?;
        values = values.set(column, compiled.bind(column, value));
    }
    if inserting {
        if let Some(table) = &compiled.table {
            for stamp in ["created_at", "updated_at"] {
                if table.column(stamp).is_some_and(is_timestamp) && !row.contains_key(stamp) {
                    values = values.set(stamp, db::Value::Timestamp(Some(laravel::now().timestamp())));
                }
            }
        }
    }
    Ok(values)
}

fn require_constraint(compiled: &Compiled, everything: bool, method: &str, alternative: &str) -> Result<(), HostError> {
    if everything || compiled.constrained {
        return Ok(());
    }
    Err(HostError::new(format!(
        "refusing to {method} every row of {} without a where clause. Add .where(...), or call .{alternative}(...) to confirm",
        compiled.table_name()
    )))
}

/// Read the details of the tables a query uses, before it compiles: its own, the ones it joins,
/// and those its `whereHas` clauses follow.
pub(crate) async fn prepare(state: &State, spec: &Spec, model: Option<&crate::models::ModelOps>) {
    fn related(
        state: &State,
        wheres: &[Where],
        model: Option<&crate::models::ModelOps>,
        found: &mut Vec<(Option<String>, String)>,
    ) {
        for clause in wheres {
            match clause {
                Where::Group { wheres, .. } => related(state, wheres, model, found),
                Where::Has { relation, wheres, .. } => {
                    let Some(handle) = model.and_then(|model| (model.relation)(relation)) else {
                        continue;
                    };
                    let related_model = state.models.iter().find(|ops| ops.table == handle.table);
                    found.push((
                        related_model.and_then(|ops| ops.connection).map(str::to_owned),
                        handle.table.to_owned(),
                    ));
                    related(state, wheres, related_model, found);
                }
                _ => {}
            }
        }
    }

    let connection = match model {
        Some(model) => model.connection.map(str::to_owned),
        None => spec.connection.clone(),
    };
    let mut tables = vec![(connection.clone(), spec.table.clone())];
    tables.extend(
        spec.joins
            .iter()
            .map(|join| (connection.clone(), split_alias(&join.table).0.to_owned())),
    );
    related(state, &spec.wheres, model, &mut tables);
    for (connection, table) in tables {
        state.ensure_tables(connection.as_deref(), &[table]).await;
    }
}

pub(crate) fn compile(
    state: &State,
    spec: Spec,
    model: Option<&crate::models::ModelOps>,
) -> Result<Compiled, HostError> {
    // A model's queries run on the model's connection, as its own `query()` would...
    let connection_name: Option<String> = match model {
        Some(model) => model.connection.map(str::to_owned),
        None => spec.connection.clone(),
    };
    let connection_name = state.connection_key(connection_name.as_deref());
    let table = state.with_schema(connection_name.as_deref(), |schema| {
        // A table whose details couldn't be read skips the checks that need them...
        if let Some(table) = schema.table(&spec.table) {
            return Ok(table.loaded.then(|| table.clone()));
        }
        if schema.error.is_none() && !schema.tables.is_empty() {
            return Err(HostError::new(format!(
                "no table named `{}`{}{}. Run /reload if you created it after the session started",
                spec.table,
                connection_name
                    .as_deref()
                    .map(|name| format!(" on the `{name}` connection"))
                    .unwrap_or_default(),
                suggest(&spec.table, schema.tables.iter().map(|t| t.name.as_str()))
            )));
        }
        Ok(None)
    })?;

    let connection = match &connection_name {
        Some(name) => db::connection(name),
        None => db::default_connection(),
    };
    let driver = connection.map_err(laravel_error)?.driver();
    let mut columns = Columns::of(table.clone());
    for join in &spec.joins {
        let (name, alias) = split_alias(&join.table);
        let info = state.with_schema(connection_name.as_deref(), |schema| {
            schema.table(name).filter(|table| table.loaded).cloned()
        });
        columns.joined.push((alias.unwrap_or(name).to_owned(), info));
    }
    if let Some(selections) = &spec.select {
        for selection in selections {
            match selection {
                Selected::Column(column) => columns.aliases.extend(split_alias(column).1.map(str::to_owned)),
                Selected::Aggregate { alias, .. } => columns.aliases.extend(alias.clone()),
                Selected::Raw { raw: sql } => columns.aliases.extend(raw_aliases(sql)),
            }
        }
    }
    let context = Context {
        state,
        columns: columns.clone(),
        driver,
        model,
    };
    let condition = context.conditions(spec.wheres.into_iter().collect(), &mut Vec::new())?;
    if !spec.scopes.is_empty() && model.is_none() {
        return Err(HostError::new(
            "scopes belong to models; use a model, such as `Post`, rather than the table",
        ));
    }

    let mut builder = db::table(spec.table.as_str());
    if let Some(name) = &connection_name {
        builder = builder.connection(name.as_str());
    }
    // Joins, as the query builder's own `join`, `left_join`, `right_join`, and `cross_join`...
    for join in &spec.joins {
        let on = match (&join.first, &join.second) {
            (Some(first), Some(second)) => {
                columns.check(first)?;
                columns.check(second)?;
                Some(compare(
                    col(first),
                    join.operator.as_deref().unwrap_or("="),
                    col(second),
                )?)
            }
            _ => None,
        };
        let source = join.table.as_str();
        builder = match (join.kind.as_str(), on) {
            ("cross", _) => builder.cross_join(source),
            ("inner", Some(on)) => builder.join(source, on),
            ("left", Some(on)) => builder.left_join(source, on),
            ("right", Some(on)) => builder.right_join(source, on),
            (kind, _) => {
                return Err(HostError::new(format!(
                    "a {kind} join needs two columns to match, as in join(\"users\", \"users.id\", \"books.user_id\")"
                )));
            }
        };
    }
    if let Some(condition) = &condition {
        builder = builder.filter(condition.clone());
    }
    let reshaped = !spec.joins.is_empty() || !spec.groups.is_empty() || !spec.havings.is_empty() || spec.distinct;
    // Constrained by a condition that compiled, not by clauses: `where({})` adds none...
    let constrained = condition.is_some() || !spec.scopes.is_empty();
    let mut compiled = Compiled {
        builder,
        plan: Plan {
            condition,
            scopes: spec.scopes.clone(),
            ..Plan::default()
        },
        table,
        connection: connection_name.clone(),
        driver,
        constrained,
        selected: false,
        reshaped,
        selection: Vec::new(),
        model: model.is_some(),
        columns: columns.clone(),
    };

    if let Some(selections) = &spec.select {
        compiled.selected = true;
        let mut picked: Vec<db::Selection> = Vec::with_capacity(selections.len());
        for selection in selections {
            picked.push(match selection {
                Selected::Column(column) => {
                    let (column, alias) = split_alias(column);
                    compiled.selection.push(alias.unwrap_or(column).to_owned());
                    if column != "*" && !column.ends_with(".*") {
                        columns.check(column)?;
                    }
                    match alias {
                        Some(alias) => col(column).alias(alias),
                        None => col(column).into(),
                    }
                }
                Selected::Aggregate {
                    aggregate: function,
                    column,
                    alias,
                } => {
                    compiled.selection.extend(alias.clone());
                    if column != "*" {
                        columns.check(column)?;
                    }
                    let expr = aggregate(function, column)?;
                    match alias {
                        Some(alias) => expr.alias(alias.as_str()),
                        None => expr.into(),
                    }
                }
                Selected::Raw { raw: sql } => {
                    compiled.selection.extend(raw_aliases(sql));
                    if sql
                        .split(',')
                        .map(str::trim)
                        .any(|piece| piece == "*" || piece.ends_with(".*"))
                    {
                        compiled.selection.push("*".to_owned());
                    }
                    raw(sql).into()
                }
            });
        }
        compiled.builder = compiled.builder.select(picked);
    }
    if spec.distinct {
        compiled.builder = compiled.builder.distinct();
    }
    if !spec.groups.is_empty() {
        for column in &spec.groups {
            columns.check(column)?;
        }
        compiled.builder = compiled.builder.group_by(spec.groups.iter().map(|column| col(column)));
    }
    if !spec.havings.is_empty() {
        // `having("books", ..)` on a selected name means the selection itself: PostgreSQL, unlike
        // SQLite and MySQL, doesn't let `having` use a select's aliases...
        let selected_as = |name: &str| -> Result<Option<db::Expr>, HostError> {
            for selection in spec.select.iter().flatten() {
                match selection {
                    Selected::Aggregate {
                        aggregate: function,
                        column,
                        alias: Some(alias),
                    } if alias == name => {
                        return aggregate(function, column).map(Some);
                    }
                    Selected::Column(column) => {
                        if let (column, Some(alias)) = split_alias(column) {
                            if alias == name {
                                return Ok(Some(col(column)));
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(None)
        };
        // A value binds with the type of the column it compares to, as a `where` value does; a
        // count compares to a number...
        let bind = |column: &str, function: Option<&str>, value: &Json| match function {
            Some("count" | "count_distinct") => convert::bind(value),
            _ => convert::bind_for_column(value, columns.type_of(column), driver),
        };
        let selected_column = |name: &str| -> Option<(String, Option<String>)> {
            spec.select.iter().flatten().find_map(|selection| match selection {
                Selected::Aggregate {
                    aggregate: function,
                    column,
                    alias: Some(alias),
                } if alias == name => Some((column.clone(), Some(function.clone()))),
                Selected::Column(column) => match split_alias(column) {
                    (column, Some(alias)) if alias == name => Some((column.to_owned(), None)),
                    _ => None,
                },
                _ => None,
            })
        };
        let mut groups: Vec<Vec<Condition>> = Vec::new();
        for having in spec.havings {
            let condition = match (&having.raw, &having.aggregate, &having.column) {
                (Some(sql), _, _) => Condition::from(raw(sql)),
                (None, Some(spec), _) => {
                    if spec.column != "*" {
                        columns.check(&spec.column)?;
                    }
                    let value = bind(&spec.column, Some(&spec.aggregate), &having.value);
                    compare(aggregate(&spec.aggregate, &spec.column)?, &having.operator, value)?
                }
                (None, None, Some(column)) => match selected_as(column)? {
                    Some(expr) => {
                        let (source, function) = selected_column(column).unwrap_or_else(|| (column.clone(), None));
                        compare(
                            expr,
                            &having.operator,
                            bind(&source, function.as_deref(), &having.value),
                        )?
                    }
                    None => {
                        columns.check(column)?;
                        compare(col(column), &having.operator, bind(column, None, &having.value))?
                    }
                },
                (None, None, None) => return Err(HostError::new("having(..) needs a column, an aggregate, or SQL")),
            };
            match (having.boolean, groups.last_mut()) {
                (Boolean::And, Some(group)) => group.push(condition),
                _ => groups.push(vec![condition]),
            }
        }
        if let Some(condition) = groups
            .into_iter()
            .filter_map(|group| group.into_iter().reduce(|a, b| a & b))
            .reduce(|a, b| a | b)
        {
            compiled.builder = compiled.builder.having(condition);
        }
    }

    for order in spec.orders {
        let order = match (&order.raw, &order.column) {
            (Some(sql), _) => {
                let (sql, descending) = match order.direction.as_str() {
                    "" => raw_order(sql)?,
                    direction => (sql.as_str(), direction == "desc"),
                };
                if descending { raw(sql).desc() } else { raw(sql).asc() }
            }
            (None, Some(column)) => {
                columns.check(column)?;
                if order.direction == "desc" {
                    col(column).desc()
                } else {
                    col(column).asc()
                }
            }
            (None, None) => return Err(HostError::new("orderBy(..) needs a column")),
        };
        compiled.plan.orders.push(order.clone());
        compiled.builder = compiled.builder.order_by(order);
    }
    if let Some(limit) = spec.limit {
        compiled.plan.limit = Some(limit);
        compiled.builder = compiled.builder.limit(limit);
    }
    if let Some(offset) = spec.offset {
        compiled.plan.offset = Some(offset);
        compiled.builder = compiled.builder.offset(offset);
    }
    Ok(compiled)
}

/// What compiling a clause needs: the table it filters, and the model, for relations and scopes.
struct Context<'a> {
    state: &'a State,
    columns: Columns,
    driver: db::Driver,
    model: Option<&'a crate::models::ModelOps>,
}

impl Context<'_> {
    fn bind(&self, column: &str, value: &Json) -> db::Value<'static> {
        convert::bind_for_column(value, self.columns.type_of(column), self.driver)
    }

    /// The clauses as one condition, with `and` binding tighter than `or`, as in SQL:
    /// `a and b or c` is `(a and b) or c`.
    fn conditions(&self, clauses: Vec<Where>, depth: &mut Vec<String>) -> Result<Option<Condition>, HostError> {
        let mut groups: Vec<Vec<Condition>> = Vec::new();
        for clause in clauses {
            let boolean = clause.boolean();
            // An empty group adds nothing, as in Laravel.
            let Some(condition) = self.condition(clause, depth)? else {
                continue;
            };
            match (boolean, groups.last_mut()) {
                (Boolean::And, Some(group)) => group.push(condition),
                _ => groups.push(vec![condition]),
            }
        }
        Ok(groups
            .into_iter()
            .filter_map(|group| group.into_iter().reduce(|a, b| a & b))
            .reduce(|a, b| a | b))
    }

    fn condition(&self, clause: Where, depth: &mut Vec<String>) -> Result<Option<Condition>, HostError> {
        let columns = &self.columns;
        Ok(Some(match clause {
            Where::Raw { sql, .. } => Condition::from(raw(&sql)),
            Where::Basic {
                column,
                operator,
                value,
                ..
            } => {
                columns.check(&column)?;
                let value = self.bind(&column, &value);
                let expr = col(&column);
                match operator.as_str() {
                    "=" | "==" => expr.eq(value),
                    "!=" | "<>" => expr.ne(value),
                    "<" => expr.lt(value),
                    "<=" => expr.le(value),
                    ">" => expr.gt(value),
                    ">=" => expr.ge(value),
                    "like" => expr.like(value),
                    "not like" => !expr.like(value),
                    other => return Err(HostError::new(format!("unsupported operator `{other}`"))),
                }
            }
            Where::In { column, values, .. } => {
                columns.check(&column)?;
                col(&column).is_in(values.iter().map(|value| self.bind(&column, value)).collect::<Vec<_>>())
            }
            Where::NotIn { column, values, .. } => {
                columns.check(&column)?;
                col(&column).is_not_in(values.iter().map(|value| self.bind(&column, value)).collect::<Vec<_>>())
            }
            Where::Null { column, .. } => {
                columns.check(&column)?;
                col(&column).is_null()
            }
            Where::NotNull { column, .. } => {
                columns.check(&column)?;
                col(&column).is_not_null()
            }
            Where::Between { column, values, .. } => {
                columns.check(&column)?;
                let [low, high] = values.as_slice() else {
                    return Err(HostError::kind("TypeError", "whereBetween takes [low, high]"));
                };
                col(&column).between(self.bind(&column, low), self.bind(&column, high))
            }
            Where::Group { wheres, .. } => return self.conditions(wheres, depth),
            Where::Scope { name, .. } => {
                let model = self
                    .model
                    .ok_or_else(|| HostError::new(format!("`{name}` is a scope, and scopes belong to models")))?;
                (model.condition_scope)(&name).ok_or_else(|| {
                    let mut message = format!("`{}` has no condition scope `{name}`", model.name);
                    if model.builder_scopes.contains(&name.as_str()) {
                        message.push_str(
                            " (it's a builder scope, so it applies to the whole query and can't be inside a group)",
                        );
                    } else {
                        message.push_str(&format!(". Its scopes: {}", scope_list(model)));
                    }
                    HostError::new(message)
                })?
            }
            Where::Has {
                relation,
                wheres,
                negate,
                ..
            } => {
                let model = self.model.ok_or_else(|| {
                    HostError::new(format!(
                        "whereHas(\"{relation}\") needs a model, such as `User`, rather than a table"
                    ))
                })?;
                if depth.len() > 8 {
                    return Err(HostError::new("whereHas is nested too deeply"));
                }
                let handle = (model.relation)(&relation).ok_or_else(|| {
                    HostError::new(format!(
                        "`{}` has no relation `{relation}` that whereHas can follow. Its relations: {}",
                        model.name,
                        if model.relations.is_empty() {
                            "none".to_owned()
                        } else {
                            model.relations.join(", ")
                        }
                    ))
                })?;
                // The conditions inside filter the related model's table...
                let related_model = self.state.models.iter().find(|ops| ops.table == handle.table);
                let related = Context {
                    state: self.state,
                    columns: Columns::of(
                        self.state
                            .with_schema(related_model.and_then(|model| model.connection), |schema| {
                                schema.table(handle.table).filter(|table| table.loaded).cloned()
                            }),
                    ),
                    driver: self.driver,
                    model: related_model,
                };
                depth.push(relation);
                let inner = related.conditions(wheres, depth)?;
                depth.pop();
                let exists = (handle.exists)(inner);
                if negate { !exists } else { exists }
            }
        }))
    }
}

fn scope_list(model: &crate::models::ModelOps) -> String {
    let scopes: Vec<&str> = model
        .condition_scopes
        .iter()
        .chain(model.builder_scopes)
        .copied()
        .collect();
    if scopes.is_empty() {
        "none".to_owned()
    } else {
        scopes.join(", ")
    }
}

fn check_column(table: Option<&TableInfo>, column: &str) -> Result<(), HostError> {
    let Some(table) = table else { return Ok(()) };
    let bare = column.rsplit('.').next().unwrap_or(column);
    if table.column(bare).is_some() {
        return Ok(());
    }
    Err(HostError::new(format!(
        "`{}` has no column `{column}`{}",
        table.name,
        suggest(column, table.columns.iter().map(|c| c.name.as_str()))
    )))
}

/// ", did you mean `x`?" for the closest name, if one is close.
fn suggest<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> String {
    candidates
        .map(|candidate| (distance(&name.to_lowercase(), &candidate.to_lowercase()), candidate))
        .filter(|(distance, candidate)| *distance <= 2.max(candidate.len() / 3))
        .min_by_key(|(distance, _)| *distance)
        .map_or_else(String::new, |(_, candidate)| format!(", did you mean `{candidate}`?"))
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut current = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            current.push((previous[j] + cost).min(previous[j + 1] + 1).min(current[j] + 1));
        }
        previous = current;
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_close_names() {
        assert_eq!(
            suggest("titel", ["id", "title", "author_id"].into_iter()),
            ", did you mean `title`?"
        );
        assert_eq!(suggest("zzz", ["id", "title"].into_iter()), "");
    }
}

/// A raw row as JSON, so the query builder's own `chunk` and `chunk_by_id` can page a table.
struct JsonRow(Json);

impl laravel::db::FromRow for JsonRow {
    fn from_row(row: &laravel::db::AnyRow) -> laravel::Result<Self> {
        convert::row_to_json(row).map(Self)
    }
}

/// A table query's rows in pages, through the query builder's `chunk` or `chunk_by_id`.
pub(crate) fn pages(compiled: Compiled, paging: crate::models::Paging, size: u64) -> crate::models::Pages {
    use crate::models::Paging;
    use futures_util::TryStreamExt as _;
    let key = compiled.key();
    let rows = match paging {
        Paging::Offset => compiled.builder.chunk::<JsonRow>(size),
        Paging::Id => compiled.builder.chunk_by_id::<JsonRow>(size, key.as_str()),
        Paging::IdDesc => compiled.builder.chunk_by_id::<JsonRow>(size, col(&key).desc()),
    };
    Box::pin(rows.map_ok(|rows| rows.into_iter().map(|JsonRow(row)| row).collect()))
}
