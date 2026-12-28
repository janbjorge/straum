//! The parts of the encoding under the store: datums and types, cut at any
//! byte, and the bytes that a reader refuses.

use super::*;

/// The pieces that `write` gives, each at most `piece_max` bytes.
fn written(piece_max: usize, write: impl FnOnce(&mut Writer<'_>)) -> Vec<Vec<u8>> {
    let mut pieces = Vec::new();
    let mut put = |piece: &[u8]| pieces.push(piece.to_vec());
    let mut writer = Writer::new(piece_max, &mut put);
    write(&mut writer);
    writer.finish();
    pieces
}

/// What `read` gives from `pieces`, which must then be at their end.
fn read<Value>(
    pieces: Vec<Vec<u8>>,
    read: impl FnOnce(&mut Reader<'_>) -> Result<Value, Problem>,
) -> Result<Value, Problem> {
    let mut pieces = pieces.into_iter();
    let mut next = || pieces.next();
    let mut reader = Reader::new(&mut next);
    let value = read(&mut reader)?;
    reader.finish()?;
    Ok(value)
}

#[test]
fn values_and_types_read_back_from_pieces_of_any_length() {
    let values = [
        Datum::Null,
        Datum::Bool(false),
        Datum::Bool(true),
        Datum::Int(i64::MIN),
        Datum::Text("".into()),
        Datum::Text("Ålesund, a text longer than most of the pieces".into()),
        Datum::Date(i32::MAX),
        Datum::Uuid([9; 16]),
    ];
    let types = [
        ColumnType::Int,
        ColumnType::Numeric { scale: 7 },
        ColumnType::Bool,
        ColumnType::Text,
        ColumnType::Time { zoned: false },
        ColumnType::Time { zoned: true },
        ColumnType::Date,
        ColumnType::Uuid,
    ];
    for piece_max in 1..200 {
        let pieces = written(piece_max, |writer| {
            writer.values(&values);
            writer.types(&types);
        });
        for piece in &pieces {
            assert!((1..=piece_max).contains(&piece.len()), "{piece_max}");
        }
        let back = read(pieces, |reader| Ok((reader.values()?, reader.types()?)));
        assert_eq!(back, Ok((values.to_vec(), types.to_vec())), "{piece_max}");
    }
}

fn read_datum(reader: &mut Reader<'_>) -> Result<Datum, Problem> {
    reader.datum()
}

fn read_types(reader: &mut Reader<'_>) -> Result<Vec<ColumnType>, Problem> {
    reader.types()
}

#[test]
fn bytes_that_the_encoding_does_not_use_are_refused() {
    for (bytes, problem) in [
        (vec![6], Problem::UnknownTag),
        (vec![BOOL, 2], Problem::UnknownTag),
        (vec![TEXT, 1, 0, 0, 0, 0, 0, 0, 0, 0xff], Problem::NotUtf8),
        (vec![TEXT, 2, 0, 0, 0, 0, 0, 0, 0, b'a'], Problem::EndsEarly),
        (vec![NULL, NULL], Problem::AfterEnd),
    ] {
        assert_eq!(read(vec![bytes], read_datum), Err(problem));
    }
    let one_type = vec![1, 0, 0, 0, 0, 0, 0, 0, 7];
    let types = read(vec![one_type], read_types);
    assert_eq!(types, Err(Problem::UnknownTag));
}
