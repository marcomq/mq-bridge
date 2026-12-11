//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Records as Arrow blocks, for a sink that takes those instead of rows.

use std::sync::Arc;

use arrow_array::{ArrayRef, RecordBatch, StringArray};
use arrow_schema::{Field, Schema};

use super::csv::CsvHeader;
use super::format::RecordSpan;
use crate::CanonicalMessage;

/// The CSV records of `spans` as an Arrow block with a text column per header column. Each
/// holds what the row path writes as a JSON string: an absent value is empty, and extra
/// values are dropped. `None` when no record holds anything.
pub(crate) fn csv_arrow_block(
    header: &CsvHeader,
    buf: &[u8],
    spans: &[RecordSpan],
) -> Option<CanonicalMessage> {
    let names = header.column_names();
    let bytes = spans
        .iter()
        .map(|&(start, end, _)| end - start)
        .sum::<usize>();
    let mut values: Vec<Vec<u8>> = (names.iter())
        .map(|_| Vec::with_capacity(bytes / names.len().max(1)))
        .collect();
    let mut offsets: Vec<Vec<i32>> = (names.iter())
        .map(|_| {
            let mut offsets = Vec::with_capacity(spans.len() + 1);
            offsets.push(0);
            offsets
        })
        .collect();
    for &(start, end, _) in spans {
        if start == end {
            continue;
        }
        let record = String::from_utf8_lossy(&buf[start..end]);
        header.append_text_values(record.as_bytes(), &mut values);
        for (offsets, values) in offsets.iter_mut().zip(&values) {
            offsets.push(i32::try_from(values.len()).ok()?);
        }
    }
    if offsets.first().is_none_or(|offsets| offsets.len() == 1) {
        return None;
    }
    let fields: Vec<Field> = (names.iter())
        .map(|name| Field::new(name, arrow_schema::DataType::Utf8, true))
        .collect();
    let columns = (values.into_iter().zip(offsets))
        .map(|(values, offsets)| {
            let offsets = arrow_buffer::OffsetBuffer::new(offsets.into());
            Ok(Arc::new(StringArray::try_new(offsets, values.into(), None)?) as ArrayRef)
        })
        .collect::<Result<Vec<_>, arrow_schema::ArrowError>>()
        .ok()?;
    let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).ok()?;
    crate::support::pack::arrow_block(&batch).ok()
}
