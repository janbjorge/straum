//! The store as bytes for a save, and back. The encoding holds the
//! types and the keyed cells of each fact, then the types and the
//! projection of each dim. It holds no bound cells: a decode pours the
//! keyed cells into them, as a dim that a truncate replaced does. It
//! holds no touched marks: a decoded store is touched whole, as after a
//! load. The same store gives the same bytes, and decode gives a store
//! that answers each ask as the encoded one did.

use crate::encoding::{DecodeError, EncodeError, Fault, Problem, Reader, Stop, Writer};
use crate::spec::Spec;

use super::{FactIndex, Store};

#[cfg(test)]
mod tests;

impl Store {
    /// The format fingerprint: the check of the encoding of the golden
    /// store in `save/tests.rs`. A change of the encoding changes it, and
    /// that test fails until this holds the new value.
    pub const FORMAT_FINGERPRINT: u64 = 0xf6af_b067_1147_48a4;

    /// Gives the encoding of the store to `put` in pieces of at most
    /// `piece_max` bytes, each a whole number of records. Pass the most
    /// of a save frame. Only one piece is in memory at a time.
    // Generic over the error of `put`, so the caller gets its own error
    // back. A callback, so the pieces of a large store are never in memory
    // at once.
    pub fn encode<PutError>(
        &self,
        piece_max: usize,
        mut put: impl FnMut(&[u8]) -> Result<(), PutError>,
    ) -> Result<(), EncodeError<PutError>> {
        let mut failed = None;
        let mut sink = |piece: &[u8]| match put(piece) {
            Ok(()) => true,
            Err(error) => {
                failed = Some(error);
                false
            }
        };
        let written = {
            let mut writer = Writer::new(piece_max, &mut sink);
            match self.write_pieces(&mut writer) {
                Ok(()) => writer.finish(),
                Err(stop) => Err(stop),
            }
        };
        match written {
            Ok(()) => Ok(()),
            Err(Stop::RecordTooLong(bytes)) => Err(EncodeError::RecordTooLong { bytes }),
            Err(Stop::Put) => Err(EncodeError::Put(failed.expect("put failed"))),
        }
    }

    fn write_pieces(&self, writer: &mut Writer<'_>) -> Result<(), Stop> {
        writer.count(self.rollups.len());
        writer.count(self.projections.len());
        writer.end_record()?;
        for rollup in &self.rollups {
            writer.types(rollup.types())?;
            rollup.encode(writer)?;
        }
        for projection in &self.projections {
            writer.types(projection.types())?;
            projection.encode(writer)?;
        }
        Ok(())
    }

    /// The store of `spec` that the `pieces` of [`Store::encode`] hold,
    /// in their order. Each value is checked before it is used, so bytes
    /// that are not such an encoding give an error.
    // Generic over the pieces' error, as [`Store::encode`] is over `put`'s.
    pub fn decode<SourceError>(
        spec: Spec,
        pieces: impl IntoIterator<Item = Result<Vec<u8>, SourceError>>,
    ) -> Result<Store, DecodeError<SourceError>> {
        let mut pieces = pieces.into_iter();
        let mut failed = None;
        // After an error the reader stops, so it asks for no piece again.
        let mut next = || match pieces.next() {
            Some(Ok(piece)) => Some(piece),
            Some(Err(error)) => {
                failed = Some(error);
                None
            }
            None => None,
        };
        let read = Store::read_pieces(spec, Reader::new(&mut next));
        if let Some(error) = failed {
            return Err(DecodeError::Source(error));
        }
        match read {
            Ok(store) => Ok(store),
            Err(Fault { offset, problem }) => Err(DecodeError::Invalid { offset, problem }),
        }
    }

    fn read_pieces(spec: Spec, mut reader: Reader<'_>) -> Result<Store, Fault> {
        let mut store = Store::new(spec);
        if reader.count()? != store.rollups.len() || reader.count()? != store.projections.len() {
            return Err(reader.fault(Problem::OtherSpec));
        }
        reader.end_record();
        for fact in 0..store.rollups.len() {
            let types = reader.types()?;
            if store.rollups[fact].set_types(&types).is_err() {
                return Err(reader.fault(Problem::OtherSpec));
            }
            store.rollups[fact].decode(&mut reader)?;
        }
        for dim in 0..store.projections.len() {
            let types = reader.types()?;
            if store.projections[dim].set_types(&types).is_err() {
                return Err(reader.fault(Problem::OtherSpec));
            }
            store.projections[dim].decode(&mut reader)?;
        }
        reader.finish()?;
        store.bind_types();
        for fact in 0..store.rollups.len() {
            let Some(bound) = &mut store.bound[fact] else {
                continue;
            };
            bound.rollup.copy_horizons(&store.rollups[fact]);
            store.rebuild_fact(FactIndex(fact));
        }
        store.touch_all();
        Ok(store)
    }
}
