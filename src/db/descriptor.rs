use crate::profile::DatabaseKind;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DatabaseCategory {
    Relational,
    NonRelational,
}

impl DatabaseCategory {
    pub const ALL: [Self; 2] = [Self::Relational, Self::NonRelational];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Relational => "Relational",
            Self::NonRelational => "Non-relational",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DatabaseDescriptor {
    pub kind: DatabaseKind,
    pub name: &'static str,
    pub display_name: &'static str,
    pub category: DatabaseCategory,
}

// Keep configuration names, CLI help and picker order in the same declaration.
macro_rules! register_drivers {
    ($first:literal => $kind:ident, $label:literal, $category:ident;
        $($name:literal => $other:ident, $display:literal, $group:ident;)*) => {
        pub const DRIVER_NAMES: [&str; [$first, $($name),*].len()] = [$first, $($name),*];
        pub const DRIVER_LIST: &str = concat!($first, $(",", $name),*);
        pub const DRIVERS: [DatabaseDescriptor; DRIVER_NAMES.len()] = [
            DatabaseDescriptor {
                kind: DatabaseKind::$kind,
                name: $first,
                display_name: $label,
                category: DatabaseCategory::$category,
            },
            $(DatabaseDescriptor {
                kind: DatabaseKind::$other,
                name: $name,
                display_name: $display,
                category: DatabaseCategory::$group,
            },)*
        ];
    }
}

register_drivers! {
    "postgres" => Postgres, "PostgreSQL", Relational;
    "mysql" => MySql, "MySQL", Relational;
    "mariadb" => MariaDb, "MariaDB", Relational;
    "oracle" => Oracle, "Oracle", Relational;
    "sqlserver" => SqlServer, "SQL Server", Relational;
    "sqlite" => Sqlite, "SQLite", Relational;
    "duckdb" => DuckDb, "DuckDB", Relational;
    "redis" => Redis, "Redis", NonRelational;
    "valkey" => Valkey, "Valkey", NonRelational;
    "mongodb" => MongoDb, "MongoDB", NonRelational;
    "clickhouse" => ClickHouse, "ClickHouse", Relational;
    "tidb" => TiDb, "TiDB", Relational;
    "cockroachdb" => CockroachDb, "CockroachDB", Relational;
    "snowflake" => Snowflake, "Snowflake", Relational;
    "bigquery" => BigQuery, "BigQuery", Relational;
    "elasticsearch" => Elasticsearch, "Elasticsearch", NonRelational;
    "opensearch" => OpenSearch, "OpenSearch", NonRelational;
}

pub fn kinds() -> impl Iterator<Item = DatabaseKind> {
    DRIVERS.iter().map(|descriptor| descriptor.kind)
}

pub fn descriptor(kind: DatabaseKind) -> &'static DatabaseDescriptor {
    DRIVERS
        .iter()
        .find(|driver| driver.kind == kind)
        .expect("registered database kind")
}

pub fn drivers_in(category: DatabaseCategory) -> impl Iterator<Item = &'static DatabaseDescriptor> {
    DRIVERS
        .iter()
        .filter(move |driver| driver.category == category)
}
