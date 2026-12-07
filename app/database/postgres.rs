use super::{Table, Total, first_count};
use std::collections::HashMap;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use postgres::types::Type;

type Rows = Vec<Vec<Option<String>>>;
use postgres::{Client, SimpleQueryMessage};
use tokio_postgres_rustls::MakeRustlsConnect;

use super::schema::{fill, keys_by_schema};
use super::tls::Tls;
use super::{
    Allowed, Column, Database, Filters, ForeignKey, Generation, Index, Kind, Outcome, Page, Sort,
    Values, delete_statement, insert_statement, keyed, outcome_or_affected, quote_double, refused,
    select_page, shown_delete, shown_insert, shown_update, single_column_keys, split_list,
    update_statement,
};
use crate::store::Connection;
use crate::tunnel::{Route, Tunnel};

pub struct Postgres {
    client: Client,
    config: postgres::Config,
    settings: Connection,
    password: Option<String>,
    tls: MakeRustlsConnect,
    default: Option<String>,
    route: Route,
    used: Instant,
    _tunnel: Option<Arc<Tunnel>>,
}

const IDLE: Duration = Duration::from_secs(30);
const PING_WAIT: Duration = Duration::from_secs(5);

const USER_SCHEMAS: &str = "n.nspname not in ('pg_catalog', 'information_schema') \
     and n.nspname not like 'pg\\_toast%' and n.nspname not like 'pg\\_temp\\_%'";

const SCHEMA_OR_DEFAULT: &str =
    "case when n.nspname = current_schema() then null else n.nspname end";

impl Postgres {
    pub fn open(
        connection: &Connection,
        password: Option<String>,
        route: Route,
    ) -> anyhow::Result<Self> {
        let tunnel = route.tunnel()?;
        let settings = Tls::of(connection)?;
        let config = configured(connection, password.as_deref(), tunnel.as_ref(), &settings);
        let tls = MakeRustlsConnect::new(settings.client_config()?);
        let client = config
            .connect(tls.clone())
            .with_context(|| format!("cannot connect to {}", connection.describe()))?;
        Ok(Postgres {
            client,
            config,
            settings: connection.clone(),
            password,
            tls,
            default: None,
            route,
            used: Instant::now(),
            _tunnel: tunnel,
        })
    }

    fn live(&mut self) -> anyhow::Result<&mut Client> {
        if self.used.elapsed() >= IDLE && self.client.is_valid(PING_WAIT).is_err() {
            let tunnel = self.route.tunnel()?;
            let settings = Connection {
                database: self.config.get_dbname().map(String::from),
                ..self.settings.clone()
            };
            let config = configured(
                &settings,
                self.password.as_deref(),
                tunnel.as_ref(),
                &Tls::of(&self.settings)?,
            );
            self.client = config
                .connect(self.tls.clone())
                .context("cannot connect again")?;
            self.config = config;
            self._tunnel = tunnel;
        }
        self.used = Instant::now();
        Ok(&mut self.client)
    }

    fn simple(&mut self, statement: &str) -> anyhow::Result<(Vec<String>, Rows, usize)> {
        let mut headers = Vec::new();
        let mut rows = Vec::new();
        let mut affected = 0;
        let mut results = 0;
        for message in self.live()?.simple_query(statement).map_err(own_words)? {
            match message {
                SimpleQueryMessage::RowDescription(columns) => {
                    results += 1;
                    if results == 1 {
                        headers = columns
                            .iter()
                            .map(|column| column.name().to_string())
                            .collect();
                    }
                }
                SimpleQueryMessage::Row(row) if results <= 1 => {
                    rows.push(
                        (0..row.len())
                            .map(|index| row.get(index).map(String::from))
                            .collect(),
                    );
                }
                SimpleQueryMessage::CommandComplete(count) => affected = count as usize,
                _ => {}
            }
        }
        Ok((headers, rows, affected))
    }

    fn query(&mut self, sql: &str) -> anyhow::Result<Page> {
        let (headers, rows, _) = self.simple(sql)?;
        Ok(Page {
            headers,
            rows,
            ..Page::default()
        })
    }

    fn shown(&mut self, sql: &str) -> anyhow::Result<Page> {
        let outcome = self.run(sql)?;
        Ok(Page {
            headers: outcome.headers,
            rows: outcome.rows,
            kinds: outcome.kinds,
            ..Page::default()
        })
    }

    fn filled(statement: &str, values: &[String]) -> anyhow::Result<String> {
        if values.iter().any(|value| value.contains('\0')) {
            bail!("a value cannot contain a NUL character in PostgreSQL");
        }
        Ok(fill(statement, values, escaped_literal))
    }

    fn query_with(&mut self, statement: &str, values: &[String]) -> anyhow::Result<Page> {
        self.query(&Self::filled(statement, values)?)
    }

    fn column(&mut self, sql: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .query(sql)?
            .rows
            .into_iter()
            .filter_map(|mut row| row.swap_remove(0))
            .collect())
    }
}

impl Postgres {
    fn kinds(&mut self, statement: &str, width: usize) -> Option<Vec<Kind>> {
        let prepared = self.live().ok()?.prepare(statement).ok()?;
        let kinds: Vec<Kind> = prepared
            .columns()
            .iter()
            .map(|column| match *column.type_() {
                Type::INT2 | Type::INT4 | Type::INT8 => Kind::Integer,
                Type::FLOAT4 | Type::FLOAT8 => Kind::Float,
                Type::BOOL => Kind::Boolean,
                _ => Kind::Text,
            })
            .collect();
        (kinds.len() == width).then_some(kinds)
    }
}

fn own_words(error: postgres::Error) -> anyhow::Error {
    let Some(database) = error.as_db_error() else {
        return error.into();
    };
    let said = [Some(database.message()), database.detail(), database.hint()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    anyhow::anyhow!(said)
}

fn spell_booleans(row: &mut [Option<String>], kinds: &[Kind]) {
    for (value, kind) in row.iter_mut().zip(kinds) {
        if *kind != Kind::Boolean {
            continue;
        }
        *value = match value.as_deref() {
            Some("t") => Some("true".to_string()),
            Some("f") => Some("false".to_string()),
            _ => value.take(),
        };
    }
}

// Without a username, libpq connects as the user you are logged in as.
fn user_or_yours(username: Option<&str>) -> String {
    username
        .map(str::trim)
        .filter(|username| !username.is_empty())
        .map(String::from)
        .or_else(|| std::env::var("USER").ok().filter(|user| !user.is_empty()))
        .unwrap_or_else(|| "postgres".to_string())
}

fn enumerated(labels: Option<String>) -> Option<Allowed> {
    Allowed::one_of(serde_json::from_str(&labels?).ok()?)
}

fn literal(value: Option<&str>) -> String {
    value
        .map(escaped_literal)
        .unwrap_or_else(|| "null".to_string())
}

impl Postgres {
    fn schema_of(&mut self, table: &Table) -> String {
        table
            .schema
            .clone()
            .or_else(|| self.default_schema())
            .unwrap_or_else(|| "public".to_string())
    }

    fn write(&mut self, sql: String, shown: String) -> anyhow::Result<u64> {
        self.live()?
            .execute(&sql, &[])
            .map_err(|error| refused(error, &shown))
    }
}

fn configured(
    connection: &Connection,
    password: Option<&str>,
    tunnel: Option<&Arc<Tunnel>>,
    settings: &Tls,
) -> postgres::Config {
    let mut config = postgres::Config::new();
    config
        .host(connection.host.as_deref().unwrap_or("127.0.0.1"))
        .port(
            tunnel
                .map(|tunnel| tunnel.port)
                .or(connection.port)
                .unwrap_or(5432),
        )
        .ssl_mode(settings.postgres_mode())
        .user(&user_or_yours(connection.username.as_deref()))
        .dbname(
            connection
                .database
                .as_deref()
                .filter(|database| !database.trim().is_empty())
                .unwrap_or("postgres"),
        );
    if let Some(password) = password {
        config.password(password);
    }
    if tunnel.is_some() {
        config.hostaddr(Ipv4Addr::LOCALHOST.into());
    }
    config
}

fn escaped_literal(value: &str) -> String {
    format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

impl Database for Postgres {
    fn tables(&mut self) -> anyhow::Result<Vec<Table>> {
        Ok(self
            .query(&format!(
                "select {SCHEMA_OR_DEFAULT}, c.relname \
                 from pg_class c join pg_namespace n on n.oid = c.relnamespace \
                 where c.relkind in ('r', 'p') and {USER_SCHEMAS} \
                 order by n.nspname <> current_schema(), n.nspname, c.relname"
            ))?
            .rows
            .into_iter()
            .filter_map(|mut row| {
                let name = row[1].take()?;
                Some(Table {
                    schema: row[0].take(),
                    name,
                })
            })
            .collect())
    }

    fn filtered_rows(
        &mut self,
        table: &Table,
        limit: usize,
        offset: usize,
        sort: Option<&Sort>,
        filters: Option<&Filters>,
    ) -> anyhow::Result<Page> {
        let condition = filters.and_then(|filters| filters.condition(&quote_double));
        let page = |shown: Option<String>| {
            select_page(
                &table.quoted(quote_double),
                quote_double,
                limit,
                offset,
                sort,
                shown.as_deref(),
            )
        };
        if let Some(condition) = &condition
            && condition
                .bindings()
                .iter()
                .any(|value| value.contains('\0'))
        {
            bail!("a filter value cannot contain a NUL character in PostgreSQL");
        }
        let mut rows = self.shown(&page(
            condition
                .as_ref()
                .map(|condition| condition.render(escaped_literal)),
        ))?;
        rows.statement = page(condition.as_ref().map(|condition| condition.readable()));
        Ok(rows)
    }

    fn estimated_rows(&mut self, table: &Table) -> Option<Total> {
        let schema = self.schema_of(table);
        let page = self
            .query_with(
                "select c.reltuples::bigint from pg_class c \
                 join pg_namespace n on n.oid = c.relnamespace \
                 where c.relname = ? and n.nspname = ? and c.relkind in ('r', 'm')",
                &[table.name.clone(), schema],
            )
            .ok()?;
        first_count(page).map(Total::About)
    }

    fn primary_keys(&mut self) -> anyhow::Result<HashMap<Table, String>> {
        Ok(single_column_keys(self.key_columns()?))
    }

    fn key_columns(&mut self) -> anyhow::Result<HashMap<Table, Vec<String>>> {
        let pairs = self
            .query(&format!(
                "select {SCHEMA_OR_DEFAULT}, c.relname, a.attname from pg_index i \
                 join pg_class c on c.oid = i.indrelid \
                 join pg_namespace n on n.oid = c.relnamespace \
                 join pg_attribute a on a.attrelid = i.indrelid and a.attnum = any(i.indkey) \
                 where i.indisprimary and {USER_SCHEMAS} \
                 order by n.nspname, c.relname, array_position(i.indkey, a.attnum)"
            ))?
            .rows
            .into_iter()
            .filter_map(|mut row| {
                let name = row[1].take()?;
                let column = row[2].take()?;
                Some((
                    Table {
                        schema: row[0].take(),
                        name,
                    },
                    column,
                ))
            })
            .collect();
        Ok(keyed(pairs))
    }

    fn databases(&mut self) -> anyhow::Result<Vec<String>> {
        self.column("select datname from pg_database where datistemplate = false order by datname")
    }

    fn use_database(&mut self, name: &str) -> anyhow::Result<()> {
        let mut config = self.config.clone();
        config.dbname(name);
        self.client = config
            .connect(self.tls.clone())
            .with_context(|| format!("cannot switch to {name}"))?;
        self.config = config;
        self.default = None;
        Ok(())
    }

    fn default_schema(&mut self) -> Option<String> {
        if self.default.is_none() {
            self.default = self
                .column("select current_schema()")
                .ok()
                .and_then(|mut found| found.pop());
        }
        self.default.clone()
    }

    fn highest(&mut self, table: &Table, column: &str) -> anyhow::Result<Option<String>> {
        let page = self.query(&format!(
            "select max({}) from {}",
            quote_double(column),
            table.quoted(quote_double)
        ))?;
        Ok(page
            .rows
            .into_iter()
            .next()
            .and_then(|mut row| row.swap_remove(0)))
    }

    fn update(
        &mut self,
        table: &Table,
        column: &str,
        key: &str,
        key_value: &str,
        value: Option<&str>,
    ) -> anyhow::Result<u64> {
        let values = [value, Some(key_value)];
        let sql = update_statement(
            quote_double,
            |position| literal(values[position - 1]),
            table,
            column,
            key,
        );
        self.write(
            sql,
            shown_update(quote_double, table, column, key, value, key_value),
        )
    }

    fn insert(&mut self, table: &Table, values: &Values) -> anyhow::Result<()> {
        let sql = insert_statement(
            quote_double,
            |position| literal(values[position - 1].1.as_deref()),
            table,
            values,
            "default values",
        );
        self.write(
            sql,
            shown_insert(quote_double, table, values, "default values"),
        )
        .map(|_| ())
    }

    fn delete(&mut self, table: &Table, key: &str, key_values: &[String]) -> anyhow::Result<u64> {
        let sql = delete_statement(
            quote_double,
            |position| literal(Some(&key_values[position - 1])),
            table,
            key,
            key_values.len(),
        );
        self.write(sql, shown_delete(quote_double, table, key, key_values))
    }

    fn run(&mut self, statement: &str) -> anyhow::Result<Outcome> {
        let lowered = statement.to_lowercase();
        if ["search_path", "set schema", "discard"]
            .iter()
            .any(|word| lowered.contains(word))
        {
            self.default = None;
        }
        let (headers, mut rows, affected) = self.simple(statement)?;
        if headers.is_empty() {
            return Ok(outcome_or_affected(headers, rows, affected));
        }
        let kinds = self.kinds(statement, headers.len());
        if let Some(kinds) = &kinds {
            for row in &mut rows {
                spell_booleans(row, kinds);
            }
        }
        Ok(Outcome {
            kinds: kinds
                .map(|kinds| vec![kinds; rows.len()])
                .unwrap_or_default(),
            ..outcome_or_affected(headers, rows, affected)
        })
    }

    fn run_reading(&mut self, statement: &str) -> anyhow::Result<Outcome> {
        self.simple("start transaction read only")?;
        let ran = self.run(statement);
        let _ = self.simple("rollback");
        ran
    }

    fn select(&mut self, statement: &str, values: &[String]) -> anyhow::Result<Page> {
        let filled = Self::filled(statement, values)?;
        let mut page = self.shown(&filled)?;
        page.statement = filled;
        Ok(page)
    }

    fn columns(&mut self, table: &Table) -> anyhow::Result<Vec<Column>> {
        let schema = self.schema_of(table);
        Ok(self
            .query_with(
                "select a.attname as name, t.typname as type_name, format_type(a.atttypid, a.atttypmod) as type, \
                 (select tc.collcollate from pg_catalog.pg_collation tc where tc.oid = a.attcollation) as collation, \
                 not a.attnotnull as nullable, \
                 (select pg_get_expr(adbin, adrelid) from pg_attrdef where c.oid = pg_attrdef.adrelid and pg_attrdef.adnum = a.attnum) as default, \
                 a.attgenerated as generated, col_description(c.oid, a.attnum) as comment, \
                 case when t.typtype = 'e' then array_to_json(array(select e.enumlabel from pg_enum e \
                 where e.enumtypid = t.oid order by e.enumsortorder))::text end as allowed \
                 from pg_attribute a, pg_class c, pg_type t, pg_namespace n \
                 where c.relname = ? and n.nspname = ? and a.attnum > 0 and a.attrelid = c.oid \
                 and a.atttypid = t.oid and n.oid = c.relnamespace order by a.attnum",
                &[table.name.clone(), schema],
            )?
            .rows
            .into_iter()
            .map(|mut row| {
                let generated = row[6].take().filter(|kind| !kind.is_empty());
                let default = row[5].take();
                Column {
                    name: row[0].take().unwrap_or_default(),
                    type_name: row[1].take().unwrap_or_default(),
                    full_type: row[2].take().unwrap_or_default(),
                    collation: row[3].take(),
                    nullable: truthy(&row[4]),
                    auto_increment: default
                        .as_deref()
                        .is_some_and(|default| default.starts_with("nextval(")),
                    comment: row[7].take(),
                    allowed: enumerated(row[8].take()),
                    default: default.clone().filter(|_| generated.is_none()),
                    generation: generated.map(|kind| Generation {
                        kind: match kind.as_str() {
                            "s" => Some("stored".to_string()),
                            "v" => Some("virtual".to_string()),
                            _ => None,
                        },
                        expression: default,
                    }),
                }
            })
            .collect())
    }

    fn indexes(&mut self, table: &Table) -> anyhow::Result<Vec<Index>> {
        let schema = self.schema_of(table);
        Ok(self
            .select(
                "select ic.relname as name, string_agg(a.attname, ',' order by indseq.ord) as columns, \
                 i.indisunique as \"unique\", i.indisprimary as \"primary\" \
                 from pg_index i \
                 join pg_class tc on tc.oid = i.indrelid \
                 join pg_namespace tn on tn.oid = tc.relnamespace \
                 join pg_class ic on ic.oid = i.indexrelid \
                 join pg_am am on am.oid = ic.relam \
                 join lateral unnest(i.indkey) with ordinality as indseq(num, ord) on true \
                 left join pg_attribute a on a.attrelid = i.indrelid and a.attnum = indseq.num \
                 where tc.relname = ? and tn.nspname = ? \
                 group by ic.relname, am.amname, i.indisunique, i.indisprimary",
                &[table.name.clone(), schema],
            )?
            .rows
            .into_iter()
            .map(|mut row| Index {
                name: row[0].take().unwrap_or_default().to_lowercase(),
                columns: split_list(row[1].take()),
                unique: truthy(&row[2]),
                primary: truthy(&row[3]),
            })
            .collect())
    }

    fn foreign_keys(&mut self) -> anyhow::Result<HashMap<Table, Vec<ForeignKey>>> {
        let user_schemas = USER_SCHEMAS.replace("n.nspname", "tn.nspname");
        Ok(keys_by_schema(
            self.query(&format!(
                "select case when tn.nspname = current_schema() then null else tn.nspname end as schema, \
                 tc.relname as table, string_agg(la.attname, ',' order by conseq.ord) as columns, \
                 case when fn.nspname = current_schema() then null else fn.nspname end as foreign_schema, \
                 fc.relname as foreign_table, string_agg(fa.attname, ',' order by conseq.ord) as foreign_columns \
                 from pg_constraint c \
                 join pg_class tc on c.conrelid = tc.oid \
                 join pg_namespace tn on tn.oid = tc.relnamespace \
                 join pg_class fc on c.confrelid = fc.oid \
                 join pg_namespace fn on fn.oid = fc.relnamespace \
                 join lateral unnest(c.conkey) with ordinality as conseq(num, ord) on true \
                 join pg_attribute la on la.attrelid = c.conrelid and la.attnum = conseq.num \
                 join pg_attribute fa on fa.attrelid = c.confrelid and fa.attnum = c.confkey[conseq.ord] \
                 where c.contype = 'f' and {user_schemas} \
                 group by tn.nspname, tc.relname, c.conname, fn.nspname, fc.relname, c.confupdtype, c.confdeltype"
            ))?
            .rows,
        ))
    }
}

fn truthy(value: &Option<String>) -> bool {
    matches!(value.as_deref(), Some("t" | "true"))
}

#[cfg(test)]
mod tests {
    use super::{enumerated, escaped_literal, user_or_yours};

    #[test]
    fn reads_enum_labels_in_their_sort_order_and_nothing_for_other_types() {
        let allowed = enumerated(Some(r#"["sad","it's \"fine\"","happy"]"#.to_string())).unwrap();
        assert_eq!(allowed.values, ["sad", "it's \"fine\"", "happy"]);
        assert!(!allowed.many);
        assert_eq!(enumerated(None), None);
        assert_eq!(enumerated(Some("[]".to_string())), None);
    }

    #[test]
    fn connects_as_you_when_no_username_is_set() {
        let yours = std::env::var("USER").unwrap_or_else(|_| "postgres".to_string());

        assert_eq!(user_or_yours(None), yours);
        assert_eq!(user_or_yours(Some(" ")), yours);
        assert_eq!(user_or_yours(Some("app")), "app");
    }

    #[test]
    fn escapes_quotes_and_backslashes_whatever_the_server_thinks_of_backslashes() {
        assert_eq!(escaped_literal("plain"), "E'plain'");
        assert_eq!(escaped_literal("O'Brien"), "E'O''Brien'");
        assert_eq!(
            escaped_literal("\\'; drop table x; --"),
            "E'\\\\''; drop table x; --'"
        );
    }
}
