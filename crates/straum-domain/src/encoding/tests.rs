//! The parts of the encoding under the store: the check, datums and
//! types, text longer than a record, and the tags a reader refuses.

use std::collections::BTreeSet;

use super::*;
use crate::test_rng::Rng;

/// The pieces that `write` gives, each at most `piece_max` bytes.
fn written(piece_max: usize, write: impl FnOnce(&mut Writer<'_>)) -> Vec<Vec<u8>> {
    let mut pieces = Vec::new();
    let mut put = |piece: &[u8]| {
        pieces.push(piece.to_vec());
        true
    };
    let mut writer = Writer::new(piece_max, &mut put);
    write(&mut writer);
    writer.finish().unwrap();
    pieces
}

/// What `read` gives from `pieces`, which must then be at their end.
fn read<Value>(
    pieces: Vec<Vec<u8>>,
    read: impl FnOnce(&mut Reader<'_>) -> Result<Value, Fault>,
) -> Result<Value, Fault> {
    let mut pieces = pieces.into_iter();
    let mut next = || pieces.next();
    let mut reader = Reader::new(&mut next);
    let value = read(&mut reader)?;
    reader.finish()?;
    Ok(value)
}

/// The bytes of one record that `write` writes, and the check.
fn record(write: impl FnOnce(&mut Writer<'_>)) -> Vec<u8> {
    written(usize::MAX, |writer| {
        write(writer);
        writer.end_record().unwrap();
    })
    .concat()
}

fn read_types(reader: &mut Reader<'_>) -> Result<Vec<ColumnType>, Fault> {
    reader.types()
}

fn read_datum(bytes: Vec<u8>) -> Result<Datum, Fault> {
    read(vec![bytes], |reader| {
        let datum = reader.datum()?;
        reader.end_record();
        Ok(datum)
    })
}

#[test]
fn the_check_is_the_same_however_the_bytes_are_cut() {
    let mut rng = Rng::new(3);
    let mut bytes = Vec::new();
    for _ in 0..100 {
        bytes.push(u8::try_from(rng.below(256)).unwrap());
    }
    let mut whole = Check::new();
    whole.update(&bytes);
    for _ in 0..200 {
        let mut cut = Check::new();
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            let (head, tail) = rest.split_at(rng.position_below(rest.len() + 1));
            cut.update(head);
            rest = tail;
        }
        assert_eq!(cut.finish(), whole.finish());
    }
}

#[test]
fn each_changed_bit_or_length_changes_the_check() {
    let bytes: Vec<u8> = (0..37).collect();
    let mut checks = BTreeSet::new();
    let mut check = Check::new();
    check.update(&bytes);
    checks.insert(check.finish());
    for bit in 0..bytes.len() * 8 {
        let mut changed = bytes.clone();
        changed[bit / 8] ^= 1 << (bit % 8);
        let mut check = Check::new();
        check.update(&changed);
        checks.insert(check.finish());
    }
    assert_eq!(checks.len(), 1 + bytes.len() * 8);
    let mut longer = Check::new();
    longer.update(&[bytes.as_slice(), &[0]].concat());
    assert!(checks.insert(longer.finish()));
}

#[test]
fn each_datum_reads_back() {
    let long: String = "straum ".repeat(6_000);
    let datums = [
        Datum::Null,
        Datum::Bool(false),
        Datum::Bool(true),
        Datum::Int(i64::MIN),
        Datum::Text("".into()),
        Datum::Text("zone".into()),
        Datum::Text(long.as_str().into()),
        Datum::Date(i32::MAX),
        Datum::Uuid([9; 16]),
    ];
    // Pieces of 20 KiB, so the long text ends a record twice.
    let pieces = written(20 << 10, |writer| {
        for datum in &datums {
            writer.datum(datum).unwrap();
            writer.end_record().unwrap();
        }
    });
    assert!(pieces.len() >= 3);
    let back = read(pieces, |reader| {
        let mut back = Vec::new();
        for _ in &datums {
            back.push(reader.datum()?);
            reader.end_record();
        }
        Ok(back)
    });
    assert_eq!(back.unwrap(), datums);
}

#[test]
fn an_unknown_datum_tag_or_flag_is_refused() {
    assert_eq!(
        read_datum(vec![6]).unwrap_err().problem,
        Problem::UnknownTag
    );
    let mut flag = record(|writer| writer.datum(&Datum::Bool(true)).unwrap());
    flag[1] = 2;
    assert_eq!(read_datum(flag).unwrap_err().problem, Problem::UnknownTag);
}

#[test]
fn each_type_reads_back() {
    let types = [
        ColumnType::Int,
        ColumnType::Numeric { scale: MAX_SCALE },
        ColumnType::Bool,
        ColumnType::Text,
        ColumnType::Time { zoned: false },
        ColumnType::Time { zoned: true },
        ColumnType::Date,
        ColumnType::Uuid,
    ];
    let pieces = written(usize::MAX, |writer| writer.types(&types).unwrap());
    assert_eq!(read(pieces, read_types).unwrap(), types);
}

/// One type after its count: a tag, and a scale or a flag.
#[test]
fn an_unknown_type_tag_or_scale_is_refused() {
    let numeric = ColumnType::Numeric { scale: 1 };
    let time = ColumnType::Time { zoned: true };
    for (column_type, at, byte) in [(ColumnType::Int, 8, 7), (numeric, 9, 99), (time, 9, 2)] {
        let mut bytes =
            written(usize::MAX, |writer| writer.types(&[column_type]).unwrap()).concat();
        bytes[at] = byte;
        let problem = read(vec![bytes], read_types).unwrap_err().problem;
        assert_eq!(problem, Problem::UnknownTag, "{column_type:?}");
    }
}

/// A fault counts the bytes of the pieces before its own.
#[test]
fn a_fault_names_its_byte_among_all_pieces() {
    let pieces = written(16, |writer| {
        for number in 0..4 {
            writer.u64(number);
            writer.end_record().unwrap();
        }
    });
    assert_eq!(pieces.len(), 3);
    let fault = read(pieces, |reader| {
        for _ in 0..4 {
            reader.u64()?;
            reader.end_record();
        }
        Err::<(), Fault>(reader.fault(Problem::Empty))
    });
    assert_eq!(fault.unwrap_err().offset, 32);
}

#[test]
fn each_problem_has_its_own_text() {
    let problems = [
        Problem::EndsEarly,
        Problem::EmptyPiece,
        Problem::RecordCrossesPiece,
        Problem::UnknownTag,
        Problem::NotUtf8,
        Problem::NotAscending,
        Problem::TwoTimes,
        Problem::Empty,
        Problem::BadState,
        Problem::UnknownCode,
        Problem::NotInWidest,
        Problem::BadBucket,
        Problem::BadHorizon,
        Problem::BadNull,
        Problem::OtherSpec,
        Problem::CheckFails,
        Problem::AfterEnd,
    ];
    // The match has no wildcard: a new variant stops the build until it is
    // in the list above, at its own position.
    let position = |problem: &Problem| match problem {
        Problem::EndsEarly => 0,
        Problem::EmptyPiece => 1,
        Problem::RecordCrossesPiece => 2,
        Problem::UnknownTag => 3,
        Problem::NotUtf8 => 4,
        Problem::NotAscending => 5,
        Problem::TwoTimes => 6,
        Problem::Empty => 7,
        Problem::BadState => 8,
        Problem::UnknownCode => 9,
        Problem::NotInWidest => 10,
        Problem::BadBucket => 11,
        Problem::BadHorizon => 12,
        Problem::BadNull => 13,
        Problem::OtherSpec => 14,
        Problem::CheckFails => 15,
        Problem::AfterEnd => 16,
    };
    let mut texts = BTreeSet::new();
    for (index, problem) in problems.iter().enumerate() {
        assert_eq!(position(problem), index);
        texts.insert(problem.to_string());
    }
    assert_eq!(texts.len(), problems.len());
}

#[test]
fn reader_text_refuses_invalid_utf8_for_short_and_chunked_text() {
    let mut short = record(|writer| writer.datum(&Datum::Text("abcd".into())).unwrap());
    short[9] = 0xff;
    assert_eq!(read_datum(short).unwrap_err().problem, Problem::NotUtf8);

    let long_text = "a".repeat(TEXT_CHUNK + 32);
    let mut pieces = written(20 << 10, |writer| {
        writer
            .datum(&Datum::Text(long_text.as_str().into()))
            .unwrap();
        writer.end_record().unwrap();
    });
    pieces[0][10] = 0xff;
    let problem = read(pieces, |reader| {
        let datum = reader.datum()?;
        reader.end_record();
        Ok(datum)
    })
    .unwrap_err()
    .problem;
    assert_eq!(problem, Problem::NotUtf8);
}
