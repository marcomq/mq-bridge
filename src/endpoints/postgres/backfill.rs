//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Builds the consumer of a `postgres_cdc` endpoint: the replication stream alone, or a
//! `sequence` that reads the published tables first.

use super::replication;
use crate::endpoints::structural::sequence::SequenceConsumer;
use crate::models::{Endpoint, EndpointType, SequenceConfig};
use crate::traits::MessageConsumer;
use anyhow::{Result, anyhow};

/// Builds the consumer for a `postgres_cdc` endpoint, desugaring `capture_all` / `snapshot`
/// onto a `sequence` of per-table backfill phases.
///
/// The backfill is the existing `sqlx` cursor reader, one phase per published table, so
/// nothing about paging or resuming is reimplemented here. `capture_all` appends the CDC
/// phase, which `sequence` pins — creating the replication slot — before any backfill runs.
pub(crate) async fn consumer(
    route_name: &str,
    cfg: &crate::models::PostgresCdcConfig,
    source_metadata: bool,
) -> Result<Box<dyn MessageConsumer>> {
    use crate::models::PostgresConsume;

    let mode = cfg.resolved_consume();
    if mode == PostgresConsume::CaptureNew {
        return Ok(Box::new(
            super::PostgresCdcConsumer::new_with_source_metadata(cfg, source_metadata).await?,
        ));
    }
    let plan = backfill_sequence(route_name, cfg, mode, source_metadata).await?;
    Ok(Box::new(
        SequenceConsumer::new(route_name, &plan)
            .await?
            .with_phase_opener(std::sync::Arc::new(super::open_backfill_phase)),
    ))
}

/// The `sequence` a `capture_all` / `snapshot` `postgres_cdc` endpoint expands to.
#[cfg(feature = "sqlx")]
async fn backfill_sequence(
    route_name: &str,
    cfg: &crate::models::PostgresCdcConfig,
    mode: crate::models::PostgresConsume,
    source_metadata: bool,
) -> Result<SequenceConfig> {
    use crate::models::PostgresConsume;

    // The publication has to exist before it can be asked which tables it covers, and in
    // `capture_all` the CDC phase that would create it runs last.
    if cfg.create_publication {
        replication::ensure_publication(
            &cfg.url,
            &cfg.publication,
            &cfg.publication_tables,
            &cfg.tls,
        )
        .await?;
    }

    let tables = replication::snapshot_tables(&cfg.url, &cfg.publication, &cfg.tls)
        .await
        .map_err(|e| anyhow!("[route:{route_name}] {e}"))?;

    let cursor_id = backfill_cursor_id(cfg);
    let mut endpoints = Vec::with_capacity(tables.len() + 1);
    let mut seen_cursor_ids = std::collections::HashSet::new();
    for table in &tables {
        let table_cursor_id = cursor_id
            .as_ref()
            .map(|id| backfill_table_cursor_id(id, table, &mut seen_cursor_ids))
            .transpose()
            .map_err(|e| anyhow!("[route:{route_name}] {e}"))?;
        if source_metadata && !table.key_is_integer {
            return Err(anyhow!(
                "[route:{route_name}] cannot back fill {} with source positions — its primary \
                 key `{}` is not an integer, and a source position needs a unique integer \
                 cursor. Drop source_metadata, or spell the backfill out as a `sequence` input.",
                table.qualified(),
                table.key
            ));
        }
        endpoints.push(Endpoint::new(EndpointType::Sqlx(
            crate::models::SqlxConfig {
                url: cfg.url.clone(),
                table: table.qualified(),
                cursor_column: Some(table.key.clone()),
                // Per table, so each backfill phase resumes on its own.
                cursor_id: table_cursor_id,
                checkpoint_store: cfg.checkpoint_store.clone(),
                source_metadata,
                tls: cfg.tls.clone(),
                ..Default::default()
            },
        )));
    }

    if mode == PostgresConsume::CaptureAll {
        let mut cdc = cfg.clone();
        // Pinned to `capture_new` so expanding this endpoint cannot recurse.
        cdc.consume = Some(PostgresConsume::CaptureNew);
        endpoints.push(Endpoint::new(EndpointType::PostgresCdc(cdc)));
    }

    // `sequence` wants both halves of the marker or neither; `postgres_cdc` allows a
    // cursor_id on its own, so only pass them through as a pair.
    let (cursor_id, checkpoint_store) = match (cursor_id, &cfg.checkpoint_store) {
        (Some(id), Some(store)) => (Some(id), Some(store.clone())),
        _ => (None, None),
    };
    Ok(SequenceConfig {
        endpoints,
        cursor_id,
        checkpoint_store,
    })
}

/// The cursor id of one table's backfill. `a_b.c` and `a.b_c` spell the same id, and two
/// tables under one cursor would skip each other's rows, so the second one is refused.
#[cfg(feature = "sqlx")]
fn backfill_table_cursor_id(
    id: &str,
    table: &replication::SnapshotTable,
    seen: &mut std::collections::HashSet<String>,
) -> Result<String> {
    let cursor_id = format!("{id}_{}_{}", table.schema, table.table);
    if !seen.insert(cursor_id.clone()) {
        return Err(anyhow!(
            "cannot back fill {}: its cursor id `{cursor_id}` is also that of another table \
             in the publication. Spell the backfill out as a `sequence` input with a \
             `cursor_id` per table.",
            table.qualified()
        ));
    }
    Ok(cursor_id)
}

/// The backfill's cursor id: with a `checkpoint_store` but no `cursor_id`, the slot name,
/// as the CDC stream itself uses. Otherwise that store alone would persist nothing.
#[cfg(feature = "sqlx")]
fn backfill_cursor_id(cfg: &crate::models::PostgresCdcConfig) -> Option<String> {
    cfg.cursor_id
        .clone()
        .or_else(|| cfg.checkpoint_store.as_ref().map(|_| cfg.slot_name.clone()))
}

#[cfg(not(feature = "sqlx"))]
async fn backfill_sequence(
    route_name: &str,
    _cfg: &crate::models::PostgresCdcConfig,
    _mode: crate::models::PostgresConsume,
    _source_metadata: bool,
) -> Result<SequenceConfig> {
    Err(anyhow!(
        "[route:{route_name}] postgres_cdc `consume: capture_all`/`snapshot` backfills through the \
         `sqlx` cursor reader, so it needs the 'sqlx' feature enabled"
    ))
}

/// Map a `sqlx` consumer config that requested CDC (via `publication`) onto a
/// `PostgresCdcConfig`, so a Postgres `sqlx` endpoint can transparently fall back
/// to logical-replication CDC. Postgres-only; other drivers error.
#[cfg(feature = "sqlx")]
pub(crate) fn sqlx_cfg_to_cdc(
    cfg: &crate::models::SqlxConfig,
) -> anyhow::Result<crate::models::PostgresCdcConfig> {
    let url = cfg.url.trim();
    if !(url.starts_with("postgres://") || url.starts_with("postgresql://")) {
        return Err(anyhow!(
            "sqlx `publication` (CDC) is only supported for PostgreSQL URLs; got '{}'. \
             Use a postgres:// URL or the dedicated `postgres_cdc` endpoint.",
            cfg.url
        ));
    }
    if cfg.cursor_column.is_some() {
        return Err(anyhow!(
            "sqlx endpoint sets both `publication` (CDC) and `cursor_column` (polling); pick one."
        ));
    }
    Ok(crate::models::PostgresCdcConfig {
        url: cfg.url.clone(),
        publication: cfg.publication.clone().unwrap_or_default(),
        consume: None,
        source_metadata: false,
        slot_name: cfg
            .slot_name
            .clone()
            .unwrap_or_else(|| "mq_bridge_slot".to_string()),
        create_slot: true,
        create_publication: cfg.create_publication,
        publication_tables: if cfg.create_publication {
            vec![cfg.table.clone()]
        } else {
            Vec::new()
        },
        temporary_slot: false,
        cursor_id: cfg.cursor_id.clone(),
        checkpoint_store: cfg.checkpoint_store.clone(),
        status_interval_ms: 10_000,
        tls: cfg.tls.clone(),
        id_hash: Default::default(),
        split_key_change: false,
    })
}

#[cfg(all(test, feature = "sqlx"))]
mod tests {
    use super::*;

    #[test]
    fn a_backfill_checkpoint_store_alone_is_keyed_by_the_slot() {
        let mut cfg = crate::models::PostgresCdcConfig {
            slot_name: "mqb_meili".to_string(),
            ..Default::default()
        };
        assert_eq!(backfill_cursor_id(&cfg), None);

        cfg.checkpoint_store = Some("file:///tmp/phase.json".to_string());
        assert_eq!(backfill_cursor_id(&cfg).as_deref(), Some("mqb_meili"));

        cfg.cursor_id = Some("movies".to_string());
        assert_eq!(backfill_cursor_id(&cfg).as_deref(), Some("movies"));
    }

    #[test]
    fn backfill_tables_that_spell_the_same_cursor_id_are_refused() {
        let table = |schema: &str, table: &str| replication::SnapshotTable {
            schema: schema.to_string(),
            table: table.to_string(),
            key: "id".to_string(),
            key_is_integer: true,
        };
        let mut seen = std::collections::HashSet::new();
        assert_eq!(
            backfill_table_cursor_id("slot", &table("a_b", "c"), &mut seen).unwrap(),
            "slot_a_b_c"
        );
        assert!(backfill_table_cursor_id("slot", &table("a", "d"), &mut seen).is_ok());
        let err = backfill_table_cursor_id("slot", &table("a", "b_c"), &mut seen).unwrap_err();
        assert!(err.to_string().contains("a.b_c"), "{err}");
    }
}
