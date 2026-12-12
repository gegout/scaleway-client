//! `catalog`: hardware profiles, applications, services, budgets and
//! artifacts (design v2, section 4).

use super::{Ctx, KINDS};
use crate::output;
use clap::Subcommand;
use scwc_application::app_services::ManifestSource;
use scwc_application::error::AppResult;
use scwc_mcp_server::shared::entity_kind;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum CatalogCommand {
    /// List catalog entities. Read only.
    List {
        /// hardware, application, service, artifact or budget.
        #[arg(long, value_parser = KINDS)]
        kind: Option<String>,
    },
    /// Search names, descriptions and tags. Read only.
    Search {
        query: String,
        #[arg(long, value_parser = KINDS)]
        kind: Option<String>,
        /// Only entities with this tag. Repeat to require several.
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    /// Show one entity in full. Read only.
    Show {
        /// name or name@version (an artifact: its ID).
        reference: String,
        #[arg(long, value_parser = KINDS, default_value = "service")]
        kind: String,
    },
    /// Register one manifest (TOML or JSON). Local write only. A stored
    /// name@version is immutable.
    Register { file: PathBuf },
    /// Register every manifest of a file or a directory. Local write only.
    Import { path: PathBuf },
    /// Write one TOML file per stored entity. Never overwrites.
    Export { dir: PathBuf },
    /// Check a manifest and say what registering it would do. Read only.
    Validate { file: PathBuf },
    /// Remove an entity. Local write only. Refused while something still
    /// refers to it.
    Remove {
        reference: String,
        #[arg(long, value_parser = KINDS)]
        kind: String,
    },
}

const SUMMARY: [(&str, &str); 5] = [
    ("KIND", "kind"),
    ("NAME", "name"),
    ("VERSION", "version"),
    ("TAGS", "tags"),
    ("DESCRIPTION", "description"),
];

pub async fn run(ctx: &Ctx<'_>, command: &CatalogCommand) -> AppResult<()> {
    let (app, json) = (ctx.app, ctx.json);
    match command {
        CatalogCommand::List { kind } => {
            let kind = kind.as_deref().map(entity_kind).transpose()?;
            output::print_table(&app.catalog_list(kind).await?, json, &SUMMARY);
        }
        CatalogCommand::Search { query, kind, tags } => {
            let kind = kind.as_deref().map(entity_kind).transpose()?;
            output::print_table(
                &app.catalog_search(query, kind, tags).await?,
                json,
                &SUMMARY,
            );
        }
        CatalogCommand::Show { reference, kind } => {
            output::print(&app.catalog_get(entity_kind(kind)?, reference).await?, json);
        }
        CatalogCommand::Register { file } => {
            let source = ManifestSource::File(file.clone());
            let result = app.catalog_register(&source, ctx.agent(), ctx.rid).await?;
            output::print(&result, json);
        }
        CatalogCommand::Import { path } => {
            let result = app.catalog_import(path, ctx.agent(), ctx.rid).await?;
            if json {
                output::print(&result, true);
            } else {
                output::print_table(
                    &result.result,
                    false,
                    &[
                        ("KIND", "kind"),
                        ("NAME", "name"),
                        ("VERSION", "version"),
                        ("OUTCOME", "outcome"),
                    ],
                );
            }
        }
        CatalogCommand::Export { dir } => output::print(&app.catalog_export(dir).await?, json),
        CatalogCommand::Validate { file } => {
            let source = ManifestSource::File(file.clone());
            output::print(&app.catalog_validate(&source).await?, json);
        }
        CatalogCommand::Remove { reference, kind } => {
            let result = app
                .catalog_remove(entity_kind(kind)?, reference, ctx.agent(), ctx.rid)
                .await?;
            output::print(&result, json);
        }
    }
    Ok(())
}
