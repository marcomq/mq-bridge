use super::*;
use crate::codec::csv::CsvHeader;

/// The reader decodes a batch across cores; that must be invisible. At every size around
/// the split threshold the parallel decode has to match a plain sequential one, record
/// for record, including the header row it swallows and the offsets it stamps.
#[test]
fn parallel_record_decode_matches_a_sequential_one() {
    let header = b"id,name,amount,note".to_vec();
    let row = |i: usize| format!(r#"{i},"a,b {i}",{i}.5,"say ""hi"" {i}""#).into_bytes();

    for count in [0, 1, 2, 63, 64, 65, 127, 1024] {
        for with_header in [true, false] {
            let mut buf: Vec<u8> = Vec::new();
            let mut spans: Vec<RecordSpan> = Vec::new();
            let mut records: Vec<Vec<u8>> = Vec::new();
            if with_header {
                records.push(header.clone());
            }
            records.extend((0..count).map(row));
            for (i, record) in records.iter().enumerate() {
                let start = buf.len();
                buf.extend_from_slice(record);
                spans.push((start, buf.len(), i as u64 + 1));
            }

            let mut state = (!with_header).then(|| Arc::new(CsvHeader::parse(&header)));
            let actual = decode_records(&mut buf, &spans, &FileFormat::Csv, &mut state, true);
            // The batch buffer is lent to the workers and must come back intact, or the
            // reader silently reallocates it every batch.
            assert_eq!(
                buf.len(),
                records.iter().map(Vec::len).sum::<usize>(),
                "{count} records, header={with_header}: buffer not handed back"
            );

            let mut expected_state = (!with_header).then(|| CsvHeader::parse(&header));
            let expected: Vec<_> = spans
                .iter()
                .filter_map(|&(start, end, position)| {
                    let mut msg =
                        parse_message(&buf[start..end], &FileFormat::Csv, &mut expected_state)?;
                    msg.set_metadata("file_offset", position.to_string());
                    Some(msg)
                })
                .collect();

            assert_eq!(
                actual.len(),
                expected.len(),
                "{count} records, header={with_header}: wrong count"
            );
            for (got, want) in actual.iter().zip(&expected) {
                assert_eq!(got.payload, want.payload, "payload differs");
                assert_eq!(
                    got.get_metadata("file_offset"),
                    want.get_metadata("file_offset"),
                    "offset differs"
                );
            }
        }
    }
}

/// The sink encodes a batch across cores; at every size around the split threshold the
/// result has to match a plain loop, byte for byte, and report the same failed records.
#[test]
fn parallel_record_encode_matches_a_sequential_one() {
    let message = |i: usize| {
        let payload = match i {
            0 | 300 => "not json".to_string(),
            _ => format!(r#"{{"id":{i},"name":"a,b {i}","note":"say \"hi\""}}"#),
        };
        CanonicalMessage::new(payload.into_bytes(), None)
    };
    for format in [FileFormat::Csv, FileFormat::Json, FileFormat::Raw] {
        for count in [0, 1, 2, 255, 256, 257, 1024] {
            let messages: Vec<_> = (0..count).map(message).collect();
            let mut expected = Vec::new();
            let mut columns = None;
            let mut failed = 0;
            let mut wrote_header = false;
            let csv = crate::codec::CsvDialect::default();
            for msg in &messages {
                let encoded = match format {
                    FileFormat::Csv => super::super::csv::csv_append_record(
                        &mut expected,
                        msg,
                        &mut columns,
                        &mut Vec::new(),
                        b"\n",
                        &csv,
                        true,
                    )
                    .map(|wrote| wrote_header |= wrote),
                    ref format => append_record(&mut expected, msg, format, b"\n"),
                };
                failed += usize::from(encoded.is_err());
            }

            let encoding = RecordEncoding {
                format: format.clone(),
                delimiter: b"\n".to_vec(),
                csv,
                columns: None,
            };
            let (encoded, settled) = encode_records(encoding, messages, true);
            assert_eq!(encoded.parts.concat(), expected, "{format:?} x {count}");
            assert_eq!(encoded.failed.len(), failed, "{format:?} x {count}");
            assert_eq!(encoded.wrote_header, wrote_header, "{format:?} x {count}");
            assert_eq!(settled, columns, "{format:?} x {count}");
        }
    }
}
