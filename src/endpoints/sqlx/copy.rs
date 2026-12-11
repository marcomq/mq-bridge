//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The cursor reader's Postgres pages, read with binary `COPY` as DuckDB and ADBC read them.
//! The row projection stays the one the `Any` driver reads, so a row's JSON is the same.

use super::cursor::{ColumnRender, ReadColumn, SqlCursor, write_hex, write_opt};
use anyhow::{anyhow, bail};
use bytes::Bytes;
use futures::TryStreamExt;
use sqlx::postgres::PgPoolCopyExt;

/// Where a row's cursor is in a binary tuple, and how it is encoded.
#[derive(Clone, Copy)]
pub(super) struct CursorField {
    pub index: usize,
    /// Bytes of an integer cursor; `None` for text.
    pub width: Option<usize>,
}

impl CursorField {
    /// The cursor of a binary tuple, as the row path reads it: an integer, or text.
    pub(super) fn read(&self, tuple: &[u8]) -> anyhow::Result<SqlCursor> {
        let value = fields(tuple)
            .nth(self.index)
            .ok_or_else(|| anyhow!("binary row has no cursor field"))??
            .ok_or_else(|| anyhow!("the cursor column is NULL"))?;
        Ok(match self.width {
            Some(2) => SqlCursor::Int(i16::from_be_bytes(be(value)?).into()),
            Some(4) => SqlCursor::Int(i32::from_be_bytes(be(value)?).into()),
            Some(_) => SqlCursor::Int(i64::from_be_bytes(be(value)?)),
            None => SqlCursor::Text(std::str::from_utf8(value)?.to_owned()),
        })
    }
}

/// The column name Postgres reads `cursor_column` as: a quoted name as written, else lowercased.
pub(super) fn cursor_name(cursor_column: &str) -> String {
    match cursor_column
        .strip_prefix('"')
        .and_then(|c| c.strip_suffix('"'))
    {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => cursor_column.to_ascii_lowercase(),
    }
}

/// The fields of a binary `COPY` tuple after its field count: each a value, or `None` for NULL.
pub(super) fn fields(tuple: &[u8]) -> impl Iterator<Item = anyhow::Result<Option<&[u8]>>> {
    let mut rest = tuple;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let Some((len, tail)) = rest.split_first_chunk::<4>() else {
            rest = &[];
            return Some(Err(anyhow!("binary row ends inside a field length")));
        };
        let len = i32::from_be_bytes(*len);
        if len < 0 {
            rest = tail;
            return Some(Ok(None));
        }
        let Some((value, tail)) = tail.split_at_checked(len as usize) else {
            rest = &[];
            return Some(Err(anyhow!("binary row ends inside a field")));
        };
        rest = tail;
        Some(Ok(Some(value)))
    })
}

pub(super) fn be<const N: usize>(value: &[u8]) -> anyhow::Result<[u8; N]> {
    value
        .try_into()
        .map_err(|_| anyhow!("a binary value has {} bytes, not {N}", value.len()))
}

/// Splits the output of `COPY ... TO STDOUT (FORMAT binary)` into its tuples, each without
/// its field count, sharing `data`.
pub(super) fn copy_tuples(data: &Bytes) -> anyhow::Result<Vec<Bytes>> {
    const SIGNATURE: &[u8] = b"PGCOPY\n\xff\r\n\0";
    let header = data
        .get(..SIGNATURE.len() + 8)
        .filter(|header| header.starts_with(SIGNATURE))
        .ok_or_else(|| anyhow!("not a binary COPY stream"))?;
    let extension = u32::from_be_bytes(be(&header[SIGNATURE.len() + 4..])?) as usize;
    let mut pos = header.len() + extension;
    let mut tuples = Vec::new();
    loop {
        let count = data
            .get(pos..pos + 2)
            .ok_or_else(|| anyhow!("binary COPY stream ends without its trailer"))?;
        let count = i16::from_be_bytes(be(count)?);
        pos += 2;
        if count < 0 {
            return Ok(tuples);
        }
        let start = pos;
        for _ in 0..count {
            let len = data
                .get(pos..pos + 4)
                .ok_or_else(|| anyhow!("binary COPY stream ends inside a row"))?;
            let len = i32::from_be_bytes(be(len)?);
            pos += 4 + usize::try_from(len).unwrap_or(0);
        }
        if pos > data.len() {
            bail!("binary COPY stream ends inside a row");
        }
        tuples.push(data.slice(start..pos));
    }
}

/// Whether the server writes binary `COPY`; a Postgres-compatible one may not.
pub(super) async fn copy_works(pool: &super::CopyPool) -> anyhow::Result<()> {
    let stream = pool
        .copy_out_raw("COPY (SELECT 1) TO STDOUT (FORMAT binary)")
        .await?;
    let chunks: Vec<Bytes> = stream.try_collect().await?;
    copy_tuples(&chunks.concat().into())?;
    Ok(())
}

/// How a projected column comes in binary: its own type when read as it is, else text.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Binary {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Bytea,
    Text,
}

impl Binary {
    fn of(column: &ReadColumn) -> Self {
        if column.part != column.ident {
            return Self::Text;
        }
        match column.typname.as_str() {
            "bool" => Self::Bool,
            "int2" => Self::Int2,
            "int4" => Self::Int4,
            "int8" => Self::Int8,
            "float4" => Self::Float4,
            "float8" => Self::Float8,
            "bytea" => Self::Bytea,
            _ => Self::Text,
        }
    }
}

struct JsonColumn {
    /// `"name":`, ready to copy into a payload.
    key: Vec<u8>,
    binary: Binary,
    render: ColumnRender,
}

/// Writes binary tuples of the row projection as the JSON objects the `Any` path writes.
pub(super) struct JsonRows {
    columns: Vec<JsonColumn>,
}

/// The JSON rows of a Postgres projection and where their cursor is, or `None` when the
/// cursor column isn't projected or isn't an integer or text: the `Any` path says why.
pub(super) fn json_rows(
    columns: &[ReadColumn],
    cursor_column: &str,
) -> Option<(CursorField, JsonRows)> {
    let cursor = cursor_name(cursor_column);
    let index = columns.iter().position(|c| c.name == cursor)?;
    let width = match Binary::of(&columns[index]) {
        Binary::Int2 => Some(2),
        Binary::Int4 => Some(4),
        Binary::Int8 => Some(8),
        Binary::Text => None,
        _ => return None,
    };
    let columns = columns
        .iter()
        .map(|column| {
            let mut key = serde_json::to_vec(&column.name).expect("a string serializes");
            key.push(b':');
            JsonColumn {
                key,
                binary: Binary::of(column),
                render: column.render,
            }
        })
        .collect();
    Some((CursorField { index, width }, JsonRows { columns }))
}

impl JsonRows {
    pub(super) fn encode(&self, tuple: &[u8], buf: &mut Vec<u8>) -> anyhow::Result<()> {
        let mut values = fields(tuple);
        buf.push(b'{');
        for (i, column) in self.columns.iter().enumerate() {
            if i > 0 {
                buf.push(b',');
            }
            buf.extend_from_slice(&column.key);
            let value = values
                .next()
                .ok_or_else(|| anyhow!("binary row has fewer fields than columns"))??;
            let Some(v) = value else {
                buf.extend_from_slice(b"null");
                continue;
            };
            match (column.render, column.binary) {
                (ColumnRender::RawJson, _) if v.is_empty() => buf.extend_from_slice(b"null"),
                (ColumnRender::RawJson, _) => buf.extend_from_slice(v),
                #[cfg(feature = "postgres-cdc")]
                (ColumnRender::PgText(oid), _) => {
                    let text = std::str::from_utf8(v)?;
                    let value = crate::endpoints::postgres::text_to_json(oid, text)
                        .unwrap_or_else(|_| text.into());
                    write_opt(buf, Ok(Some(value)));
                }
                (ColumnRender::Native, Binary::Bool) => {
                    buf.extend_from_slice(if be::<1>(v)?[0] != 0 {
                        b"true"
                    } else {
                        b"false"
                    })
                }
                (ColumnRender::Native, Binary::Int2) => {
                    write_opt(buf, Ok(Some(i16::from_be_bytes(be(v)?))))
                }
                (ColumnRender::Native, Binary::Int4) => {
                    write_opt(buf, Ok(Some(i32::from_be_bytes(be(v)?))))
                }
                (ColumnRender::Native, Binary::Int8) => {
                    write_opt(buf, Ok(Some(i64::from_be_bytes(be(v)?))))
                }
                // Widened to f64 as the `Any` path writes it.
                (ColumnRender::Native, Binary::Float4) => {
                    write_opt(buf, Ok(Some(f64::from(f32::from_be_bytes(be(v)?)))))
                }
                (ColumnRender::Native, Binary::Float8) => {
                    write_opt(buf, Ok(Some(f64::from_be_bytes(be(v)?))))
                }
                (ColumnRender::Native, Binary::Bytea) => write_hex(buf, v),
                (ColumnRender::Native, Binary::Text) => {
                    write_opt(buf, Ok(Some(std::str::from_utf8(v)?)))
                }
            }
        }
        buf.push(b'}');
        Ok(())
    }
}

/// A binary `COPY` stream as Postgres writes it: signature, flags, extension, tuples, trailer.
#[cfg(test)]
pub(super) fn copy_stream(rows: &[Vec<Option<Vec<u8>>>]) -> Bytes {
    let mut out = b"PGCOPY\n\xff\r\n\0".to_vec();
    out.extend_from_slice(&0i32.to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes());
    for row in rows {
        out.extend_from_slice(&(row.len() as i16).to_be_bytes());
        for field in row {
            match field {
                Some(value) => {
                    out.extend_from_slice(&(value.len() as i32).to_be_bytes());
                    out.extend_from_slice(value);
                }
                None => out.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
    }
    out.extend_from_slice(&(-1i16).to_be_bytes());
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, typname: &str, part: &str, render: ColumnRender) -> ReadColumn {
        ReadColumn {
            name: name.into(),
            typname: typname.into(),
            ident: format!("\"{name}\""),
            part: part.into(),
            render,
        }
    }

    #[test]
    fn binary_rows_are_written_as_the_any_path_writes_them() {
        let native = ColumnRender::Native;
        let columns = [
            column("id", "int4", "\"id\"", native),
            column("ok", "bool", "\"ok\"", native),
            column("f", "float4", "\"f\"", native),
            column("b", "bytea", "\"b\"", native),
            column("a\"b", "text", "\"a\"\"b\"", native),
            column(
                "doc",
                "jsonb",
                "\"doc\"::text AS \"doc\"",
                ColumnRender::RawJson,
            ),
            column("n", "numeric", "\"n\"::text AS \"n\"", native),
            column(
                "empty",
                "jsonb",
                "\"empty\"::text AS \"empty\"",
                ColumnRender::RawJson,
            ),
        ];
        let (cursor, rows) = json_rows(&columns, "id").unwrap();
        let data = copy_stream(&[vec![
            Some(7i32.to_be_bytes().to_vec()),
            Some(vec![1]),
            Some(1.1f32.to_be_bytes().to_vec()),
            Some(vec![0xab, 0x01]),
            None,
            Some(br#"{"k": [1, 2]}"#.to_vec()),
            Some(b"1.50".to_vec()),
            Some(Vec::new()),
        ]]);
        let tuple = &copy_tuples(&data).unwrap()[0];
        assert_eq!(cursor.read(tuple).unwrap(), SqlCursor::Int(7));
        let mut buf = Vec::new();
        rows.encode(tuple, &mut buf).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            r#"{"id":7,"ok":true,"f":1.100000023841858,"b":"ab01","a\"b":null,"doc":{"k": [1, 2]},"n":"1.50","empty":null}"#
        );
    }

    #[test]
    fn a_cursor_that_is_neither_integer_nor_text_stays_on_the_any_path() {
        let native = ColumnRender::Native;
        let ts = column("ts", "timestamptz", "\"ts\"::text AS \"ts\"", native);
        let (cursor, _) = json_rows(std::slice::from_ref(&ts), "ts").unwrap();
        assert_eq!(cursor.width, None);
        assert!(json_rows(&[column("f", "float8", "\"f\"", native)], "f").is_none());
        assert!(json_rows(&[ts], "other").is_none());
    }

    #[test]
    fn a_cursor_column_is_named_as_postgres_reads_it() {
        let native = ColumnRender::Native;
        let columns = [
            column("id", "int4", "\"id\"", native),
            column("ID", "int8", "\"ID\"", native),
        ];
        assert_eq!(json_rows(&columns, "ID").unwrap().0.index, 0);
        assert_eq!(json_rows(&columns, "\"ID\"").unwrap().0.index, 1);
    }
}
