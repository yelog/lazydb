//! Exact identifiers for the backup form and CLI. MCP uses structured values directly.
use sqlparser::{
    dialect::PostgreSqlDialect,
    tokenizer::{Token, Tokenizer, Whitespace},
};

use super::{BackupScope, DataJobPlan, DataOperation, TableRef};

fn tokens(input: &str) -> Result<Vec<Token>, String> {
    if input.chars().any(char::is_control) {
        return Err("Backup names cannot contain control characters".into());
    }
    // Tokenize before splitting so commas, dots and doubled quotes in quoted
    // names always survive a round trip through a saved task.
    let mut tokens = Tokenizer::new(&PostgreSqlDialect {}, input)
        .tokenize()
        .map_err(|error| format!("Invalid backup name: {error}"))?;
    tokens.retain(|token| !matches!(token, Token::Whitespace(Whitespace::Space)));
    Ok(tokens)
}

fn parse_schema(tokens: &[Token]) -> Result<String, String> {
    match tokens {
        [Token::Word(name)] if !name.value.trim().is_empty() => Ok(name.value.clone()),
        _ => Err("Expected a schema name. Double-quote names with punctuation".into()),
    }
}

fn parse_table(tokens: &[Token]) -> Result<TableRef, String> {
    let (schema, name) = match tokens {
        [Token::Word(name)] => (None, name),
        [Token::Word(schema), Token::Period, Token::Word(name)]
            if !schema.value.trim().is_empty() =>
        {
            (Some(schema.value.clone()), name)
        }
        _ => {
            return Err(
                "Expected table or schema.table. Double-quote names with punctuation".into(),
            );
        }
    };
    if name.value.trim().is_empty() {
        return Err("Enter a table name".into());
    }
    Ok(TableRef {
        schema,
        name: name.value.clone(),
    })
}

pub(super) fn table(input: &str) -> Result<TableRef, String> {
    parse_table(&tokens(input)?)
}

pub(super) fn schema(input: &str) -> Result<String, String> {
    parse_schema(&tokens(input)?)
}

pub(crate) fn parse_scope(input: &str) -> Result<BackupScope, String> {
    if input.trim().eq_ignore_ascii_case("database") {
        return Ok(BackupScope::Database {});
    }
    let hint = "Use database, tables: public.users, public.orders or schemas: public, sales";
    let (kind, names) = input.split_once(':').ok_or(hint)?;
    let tokens = tokens(names)?;
    let names = tokens.split(|token| *token == Token::Comma);
    match kind.trim().to_ascii_lowercase().as_str() {
        "tables" => Ok(BackupScope::Tables {
            tables: names.map(parse_table).collect::<Result<_, _>>()?,
        }),
        "schemas" => Ok(BackupScope::Schemas {
            schemas: names.map(parse_schema).collect::<Result<_, _>>()?,
        }),
        _ => Err(hint.into()),
    }
}

/// Restores inherit their scope from the archive, never from a request default.
pub(crate) fn review(plan: &DataJobPlan) -> Vec<String> {
    let scope = if plan.spec.operation == DataOperation::Restore {
        plan.native.archive_scope.as_ref()
    } else {
        Some(&plan.spec.scope)
    };
    let Some(scope) = scope else {
        return vec!["Scope: Unknown (no recorded archive scope)".into()];
    };
    let mut lines = vec![match scope {
        BackupScope::Database {} => "Full database scope".to_owned(),
        BackupScope::Schemas { schemas } => format!("Selected schemas: {}", schemas.len()),
        BackupScope::Tables { tables } => format!("Selected tables: {}", tables.len()),
    }];
    if let Some(selection) = &plan.native.selection {
        if !selection.external_dependencies.is_empty() {
            lines.push("Automatic restore blocked by external dependencies".into());
        }
        for dependency in &selection.external_dependencies {
            lines.push(format!("External dependency: {dependency}"));
        }
    }
    let tables =
        match scope {
            BackupScope::Database {} => return lines,
            BackupScope::Tables { tables } => tables,
            BackupScope::Schemas { schemas } => {
                lines.extend(schemas.iter().map(|name| {
                    format!("Schema: {}", crate::db::postgres::quote_identifier(name))
                }));
                let Some(selection) = &plan.native.selection else {
                    return lines;
                };
                lines.extend(
                    selection
                        .objects
                        .iter()
                        .map(|object| format!("Object: {object}")),
                );
                &selection.tables
            }
        };
    lines.extend(tables.iter().map(|table| format!("Table: {table}")));
    lines
}
