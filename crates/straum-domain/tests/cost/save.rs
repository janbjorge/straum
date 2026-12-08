//! What a save of a store costs: the bytes of the encoding of a store
//! the size of the taxi month, the time to encode and decode it, and the
//! heap of the encoding, which holds one piece at a time. A length far
//! past the bytes allocates nothing for itself.

use std::convert::Infallible;
use std::time::Instant;

use straum_domain::{DecodeError, Spec, Store};

use crate::{ZONES, ask, peak, spec, store};

/// The pieces of the encoding of `store`, each at most `piece_max`
/// bytes.
fn encoded(store: &Store, piece_max: usize) -> Vec<Vec<u8>> {
    let mut pieces = Vec::new();
    let encoding = store.encode(piece_max, |piece: &[u8]| {
        pieces.push(piece.to_vec());
        Ok::<(), Infallible>(())
    });
    encoding.unwrap();
    pieces
}

fn decoded(spec: Spec, pieces: Vec<Vec<u8>>) -> Result<Store, DecodeError<Infallible>> {
    Store::decode(spec, pieces.into_iter().map(Ok))
}

/// The most of a save frame of `straum-disk`.
const PIECE_MAX: usize = 4 << 20;

/// The encoding of a store the size of the taxi month, and the time to
/// encode and decode it. The encoding gives one piece at a time, so its
/// heap stays within a few pieces however large the store is.
/// Runs on request, as `an_ask_stays_within_its_time_per_cell` does.
#[test]
#[ignore = "timing depends on the machine and the build"]
fn a_save_of_the_taxi_month_takes_its_time() {
    const CELLS: i64 = 173_600;
    let store = store(CELLS);
    let mut bytes = 0;
    let mut pieces = 0;
    let clock = Instant::now();
    let encode_peak = peak(|| {
        let encoding = store.encode(PIECE_MAX, |piece: &[u8]| {
            bytes += piece.len();
            pieces += 1;
            Ok::<(), Infallible>(())
        });
        encoding.unwrap();
    });
    let encode_time = clock.elapsed();
    let all = encoded(&store, PIECE_MAX);
    let clock = Instant::now();
    let decoded = decoded(spec(&[]), all).unwrap();
    let decode_time = clock.elapsed();
    #[expect(
        clippy::cast_precision_loss,
        reason = "bytes per row need no more digits than a float holds"
    )]
    let per_row = bytes as f64 / CELLS as f64;
    eprintln!("rows: {CELLS}, one a cell");
    eprintln!("encoded: {bytes} bytes, {per_row:.1} bytes a row, {pieces} pieces");
    eprintln!("encode: {encode_time:?}, decode: {decode_time:?}");
    eprintln!("encode heap peak: {encode_peak} bytes");
    let ask = ask(&["borough"], 0, CELLS / (2 * ZONES));
    assert_eq!(decoded.ask(&ask), store.ask(&ask));
    assert!(
        encode_peak <= 4 * isize::try_from(PIECE_MAX).unwrap(),
        "{encode_peak}"
    );
}

/// A length or a count far past the bytes allocates nothing for itself:
/// its decode holds no more heap than a decode of the bytes cut just
/// after it. The borough "m" is text of one byte, among five values.
#[test]
fn a_false_length_allocates_nothing_for_itself() {
    let store = store(1_000);
    let bytes = encoded(&store, usize::MAX).concat();
    let mut text = vec![3];
    text.extend_from_slice(&1_u64.to_le_bytes());
    text.push(b'm');
    let length = bytes
        .windows(text.len())
        .position(|window| window == text)
        .unwrap()
        + 1;
    let count = length - 1 - 1 - 8;
    assert_eq!(bytes[count..count + 8], 5_u64.to_le_bytes());
    for at in [length, count] {
        let mut hostile = bytes.clone();
        hostile[at..at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        let cut = bytes[..at + 8].to_vec();
        let hostile_peak = peak(|| assert!(decoded(spec(&[]), vec![hostile]).is_err()));
        let cut_peak = peak(|| assert!(decoded(spec(&[]), vec![cut]).is_err()));
        eprintln!("at {at}: {hostile_peak} bytes, {cut_peak} cut there");
        assert!(
            hostile_peak <= cut_peak + 4_096,
            "{hostile_peak} against {cut_peak}"
        );
    }
}
