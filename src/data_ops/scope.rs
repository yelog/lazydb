use std::{collections::BTreeSet, fmt};

use anyhow::{Result, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::profile::{ConnectionProfile, DatabaseKind};

use super::DataOperation;

/// An exact catalog name. PostgreSQL requires a schema. MySQL and MariaDB
/// use the source database when the schema is omitted.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TableRef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BackupScope {
    // Serde ignores stray fields on internally tagged unit variants. Keep
    // this a struct so mixed requests cannot silently become full backups.
    Database {},
    Schemas { schemas: Vec<String> },
    Tables { tables: Vec<TableRef> },
}

/// A non-table object included by a schema selection.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BackupObject {
    pub schema: String,
    pub kind: String,
    pub name: String,
}

/// The inventory resolved during native preflight, repeated before execution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BackupSelection {
    pub tables: Vec<TableRef>,
    pub objects: Vec<BackupObject>,
    pub external_dependencies: Vec<String>,
}

impl Default for BackupScope {
    fn default() -> Self {
        Self::Database {}
    }
}

impl BackupScope {
    pub fn is_database(&self) -> bool {
        matches!(self, Self::Database {})
    }

    pub fn supported(engine: DatabaseKind) -> &'static [&'static str] {
        match engine {
            DatabaseKind::Postgres => &["database", "schemas", "tables"],
            DatabaseKind::MySql | DatabaseKind::MariaDb => &["database", "tables"],
            DatabaseKind::Sqlite => &["database"],
            _ => &[],
        }
    }

    pub(crate) fn validate_source(
        &self,
        operation: DataOperation,
        profile: &ConnectionProfile,
        database: &str,
    ) -> Result<()> {
        if self.is_database() {
            return Ok(());
        }
        ensure!(
            operation == DataOperation::Backup,
            "Only backup accepts a partial scope."
        );
        self.validate_names(profile.kind, database)?;
        let visible = |schema: &str| profile.catalog_scope.allows_schema(database, schema);
        let allowed = match self {
            Self::Database {} => unreachable!(),
            Self::Schemas { schemas } => schemas.iter().all(|s| visible(s)),
            Self::Tables { tables } => tables
                .iter()
                .all(|t| visible(t.schema.as_deref().unwrap_or(database))),
        };
        ensure!(
            allowed,
            "The requested backup scope is outside this profile's visible database or schemas."
        );
        Ok(())
    }

    fn validate_names(&self, engine: DatabaseKind, database: &str) -> Result<()> {
        let valid = |name: &str| !name.trim().is_empty() && !name.chars().any(char::is_control);
        match self {
            Self::Database {} => (),
            Self::Schemas { schemas } => {
                ensure!(
                    engine == DatabaseKind::Postgres,
                    "Only PostgreSQL supports schema selection. Use a database or table scope for this engine."
                );
                ensure!(
                    !schemas.is_empty(),
                    "Select at least one schema for backup."
                );
                let mut seen = BTreeSet::new();
                for schema in schemas {
                    ensure!(
                        valid(schema) && seen.insert(schema),
                        "Schema names must be nonempty, distinct and free of control characters."
                    );
                }
            }
            Self::Tables { tables } => {
                ensure!(
                    matches!(
                        engine,
                        DatabaseKind::Postgres | DatabaseKind::MySql | DatabaseKind::MariaDb
                    ),
                    "This engine does not support table backups."
                );
                ensure!(!tables.is_empty(), "Select at least one table for backup.");
                let mut seen = BTreeSet::new();
                for table in tables {
                    let schema = table.schema.as_deref();
                    if engine == DatabaseKind::Postgres {
                        ensure!(
                            schema.is_some_and(valid),
                            "Each PostgreSQL table requires an explicit schema."
                        );
                    } else {
                        ensure!(
                            schema.is_none_or(|name| name == database),
                            "MySQL and MariaDB tables must belong to the source database."
                        );
                    }
                    ensure!(
                        valid(&table.name)
                            && seen.insert((schema.unwrap_or(database), &table.name)),
                        "Table names must be nonempty, distinct and free of control characters."
                    );
                }
            }
        }
        Ok(())
    }

    pub(super) fn validate_selection(
        &self,
        engine: DatabaseKind,
        database: &str,
        selection: &BackupSelection,
    ) -> Result<()> {
        self.validate_names(engine, database)?;
        let matches = match self {
            Self::Database {} => false,
            Self::Tables { tables } => {
                fn names<'a>(
                    items: &'a [TableRef],
                    database: &'a str,
                ) -> BTreeSet<(&'a str, &'a str)> {
                    items
                        .iter()
                        .map(|t| (t.schema.as_deref().unwrap_or(database), t.name.as_str()))
                        .collect()
                }
                selection.objects.is_empty()
                    && tables.len() == selection.tables.len()
                    && names(tables, database) == names(&selection.tables, database)
            }
            Self::Schemas { schemas } => {
                let found = selection
                    .tables
                    .iter()
                    .filter_map(|t| t.schema.as_ref())
                    .chain(selection.objects.iter().map(|o| &o.schema))
                    .collect::<BTreeSet<_>>();
                selection.tables.iter().all(|t| t.schema.is_some())
                    && found == schemas.iter().collect()
            }
        };
        ensure!(
            matches,
            "The resolved objects do not match the requested backup scope."
        );
        Ok(())
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl fmt::Display for BackupObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}.{}",
            self.kind,
            quoted(&self.schema),
            quoted(&self.name)
        )
    }
}

impl fmt::Display for TableRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(schema) = &self.schema {
            write!(f, "{}.", quoted(schema))?;
        }
        f.write_str(&quoted(&self.name))
    }
}

impl fmt::Display for BackupScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database {} => f.write_str("Full database"),
            Self::Schemas { schemas } => write!(
                f,
                "Schemas: {}",
                schemas
                    .iter()
                    .map(|s| quoted(s))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Tables { tables } => write!(
                f,
                "Tables: {}",
                tables
                    .iter()
                    .map(TableRef::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}
