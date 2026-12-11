//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Typed Arrow blocks from CSV blocks, for a sink that takes Arrow IPC streams.
//!
//! The schema sets each column's Arrow type, as DuckDB's `read_csv` with `columns` does, so
//! every block of a route has the same types. Cells follow `transform_csv`'s rules and
//! `parse_text`, so a value converts here exactly when the row path converts it. A record
//! that doesn't convert goes through the row path by itself and fails there.

use super::compiled::Compiled;
use super::{Transformed, apply_one};
use crate::CanonicalMessage;
use crate::codec::csv::CsvHeader;
use crate::codec::format::RecordSpan;
use crate::models::TransformErrorPolicy;
use crate::support::json_schema::coerce::{Ty, parse_text};
use crate::support::json_schema::error::{ErrorKind, TransformError};
use crate::support::json_schema::schema::CompiledSchema;
use arrow_array::ArrayRef;
use arrow_array::builder::{BooleanBuilder, Float64Builder, Int64Builder, StringBuilder};
use arrow_schema::{DataType, Field, Schema};
use serde_json::Value;
use serde_json::value::RawValue;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Kind {
    Text,
    /// `contentMediaType` JSON: the checked document, as text.
    Json,
    Int,
    Float,
    Bool,
}

impl Kind {
    /// `None` when `apply` could do more with the value than this module does.
    fn of(schema: &CompiledSchema) -> Option<Kind> {
        Some(match (schema.ty, &schema.content) {
            _ if !schema.is_plain() => return None,
            (None | Some(Ty::String), Some(None)) => Kind::Json,
            (_, Some(_)) => return None,
            (None | Some(Ty::String), None) => Kind::Text,
            (Some(Ty::Integer), None) => Kind::Int,
            (Some(Ty::Number), None) => Kind::Float,
            (Some(Ty::Boolean), None) => Kind::Bool,
            _ => return None,
        })
    }

    fn data_type(self) -> DataType {
        match self {
            Kind::Text | Kind::Json => DataType::Utf8,
            Kind::Int => DataType::Int64,
            Kind::Float => DataType::Float64,
            Kind::Bool => DataType::Boolean,
        }
    }
}

/// Whether every block can be written as Arrow: a schema-only transform that rejects bad
/// rows, over top-level fields of the kinds above.
pub(super) fn writes_arrow(compiled: &Compiled) -> bool {
    let Some(schema) = compiled.schema.as_ref() else {
        return false;
    };
    compiled.is_schema_only()
        && !compiled.sort_keys
        && matches!(compiled.on_error, TransformErrorPolicy::Reject)
        && schema.is_walkable()
        && matches!(schema.ty, None | Some(Ty::Object))
        && (schema.properties.iter()).all(|(_, sub)| Kind::of(sub).is_some())
}

/// One record's value of a column, kept until the whole record has converted.
enum Cell {
    Null,
    Int(i64),
    Float(f64),
    Bool(bool),
    /// A range of the record's text buffer.
    Text(usize, usize),
}

/// Why a record isn't in the block.
#[derive(Clone, Copy)]
enum Skip {
    Value,
    Cells,
    Utf8,
}

struct Column {
    kind: Kind,
    /// Empty text is null (`coerce_empty_as_null`), and allowed only if nullable.
    nullable: Option<bool>,
    builder: Builder,
}

enum Builder {
    Text(StringBuilder),
    Int(Int64Builder),
    Float(Float64Builder),
    Bool(BooleanBuilder),
}

impl Column {
    fn convert(&self, value: &[u8], compiled: &Compiled, text: &mut Vec<u8>) -> Option<Cell> {
        if value.is_empty() {
            if let Some(nullable) = self.nullable {
                return nullable.then_some(Cell::Null);
            }
        }
        let value = std::str::from_utf8(value).ok()?;
        let typed = |ty| parse_text(value, ty).filter(|_| compiled.opts.coerce);
        Some(match self.kind {
            Kind::Text => push_text(text, value),
            Kind::Json => push_text(text, serde_json::from_str::<&RawValue>(value).ok()?.get()),
            Kind::Int => Cell::Int(typed(Ty::Integer)?.as_i64()?),
            Kind::Float => Cell::Float(typed(Ty::Number)?.as_f64()?),
            Kind::Bool => match typed(Ty::Boolean)? {
                Value::Bool(b) => Cell::Bool(b),
                _ => return None,
            },
        })
    }

    fn append(&mut self, cell: &Cell, text: &[u8]) {
        match (&mut self.builder, cell) {
            (Builder::Text(b), Cell::Null) => b.append_null(),
            (Builder::Int(b), Cell::Null) => b.append_null(),
            (Builder::Float(b), Cell::Null) => b.append_null(),
            (Builder::Bool(b), Cell::Null) => b.append_null(),
            (Builder::Text(b), &Cell::Text(start, end)) => {
                b.append_value(std::str::from_utf8(&text[start..end]).expect("UTF-8 cells"))
            }
            (Builder::Int(b), &Cell::Int(v)) => b.append_value(v),
            (Builder::Float(b), &Cell::Float(v)) => b.append_value(v),
            (Builder::Bool(b), &Cell::Bool(v)) => b.append_value(v),
            _ => unreachable!("a cell is converted for its column's kind"),
        }
    }

    fn finish(self) -> ArrayRef {
        match self.builder {
            Builder::Text(mut b) => Arc::new(b.finish()),
            Builder::Int(mut b) => Arc::new(b.finish()),
            Builder::Float(mut b) => Arc::new(b.finish()),
            Builder::Bool(mut b) => Arc::new(b.finish()),
        }
    }
}

fn push_text(text: &mut Vec<u8>, value: &str) -> Cell {
    let start = text.len();
    text.extend_from_slice(value.as_bytes());
    Cell::Text(start, text.len())
}

/// The records of a CSV block as one Arrow block, and each record that doesn't convert as
/// the row path's outcome for it.
pub(super) fn transform_block(
    compiled: &Compiled,
    header: &CsvHeader,
    block: &CanonicalMessage,
    spans: &[RecordSpan],
) -> Vec<Transformed> {
    let schema = compiled
        .schema
        .as_ref()
        .expect("writes_arrow checked the schema");
    let names = header.column_names();
    let mut columns: Vec<Column> = (names.iter())
        .map(|name| {
            let declared = (schema.properties)
                .binary_search_by(|(declared, _)| declared.as_str().cmp(name))
                .ok()
                .map(|at| &schema.properties[at].1);
            let kind = declared.and_then(Kind::of).unwrap_or(Kind::Text);
            let rows = spans.len();
            Column {
                kind,
                nullable: declared
                    .filter(|_| compiled.opts.coerce_empty_as_null)
                    .map(|sub| sub.nullable || sub.ty.is_none()),
                builder: match kind {
                    Kind::Text | Kind::Json => Builder::Text(StringBuilder::with_capacity(rows, 0)),
                    Kind::Int => Builder::Int(Int64Builder::with_capacity(rows)),
                    Kind::Float => Builder::Float(Float64Builder::with_capacity(rows)),
                    Kind::Bool => Builder::Bool(BooleanBuilder::with_capacity(rows)),
                },
            }
        })
        .collect();
    let complete = schema.required.iter().all(|name| names.contains(name));

    let (mut cells, mut text, mut scratch) = (Vec::new(), Vec::new(), Vec::new());
    let mut skipped = Vec::new();
    let mut rows = 0;
    for &(start, end, position) in spans {
        if start == end {
            continue;
        }
        let record = &block.payload[start..end];
        if std::str::from_utf8(record).is_err() {
            skipped.push(((start, end, position), Skip::Utf8));
            continue;
        }
        cells.clear();
        text.clear();
        let mut skip = Skip::Cells;
        let converted = complete
            && header.for_each_text_cell(record, &mut scratch, |i, value| {
                let Some(cell) = columns[i].convert(value, compiled, &mut text) else {
                    skip = Skip::Value;
                    return false;
                };
                cells.push(cell);
                true
            });
        if !converted {
            skipped.push((
                (start, end, position),
                if complete { skip } else { Skip::Value },
            ));
            continue;
        }
        for (column, cell) in columns.iter_mut().zip(&cells) {
            column.append(cell, &text);
        }
        rows += 1;
    }

    let mut out = Vec::with_capacity(1 + skipped.len());
    if rows > 0 {
        let fields: Vec<Field> = (names.iter().zip(&columns))
            .map(|(name, column)| Field::new(name, column.kind.data_type(), true))
            .collect();
        let arrays = columns.into_iter().map(Column::finish).collect();
        let block_out = arrow_array::RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
            .map_err(anyhow::Error::from)
            .and_then(|batch| crate::support::pack::arrow_block(&batch));
        match block_out {
            Ok(mut message) => {
                crate::support::probe::probe!("transform.csv_block.arrow");
                message.message_id = block.message_id;
                out.push(Ok(message));
            }
            Err(error) => {
                let error = TransformError::new("$".into(), ErrorKind::Parse, error.to_string());
                out.push(Err(Box::new((block.clone(), error))));
            }
        }
    }
    for ((start, end, _), skip) in skipped {
        let Some(mut row) = crate::codec::csv::decode_csv_row(header, &block.payload[start..end])
        else {
            continue;
        };
        row.message_id = block.message_id;
        out.push(match apply_one(compiled, row) {
            Ok(row) => Err(Box::new((row, rejected(skip)))),
            rejected => rejected,
        });
    }
    out
}

/// For a record the row path would take but a typed block can't (spec: D19, integers).
fn rejected(skip: Skip) -> TransformError {
    let detail = match skip {
        Skip::Value => "a value doesn't fit its column's type (integers are 64-bit signed)",
        Skip::Cells => "the record's cells don't match the header's columns",
        Skip::Utf8 => "the record is not valid UTF-8",
    };
    TransformError::new("$".into(), ErrorKind::Coercion, detail)
}
