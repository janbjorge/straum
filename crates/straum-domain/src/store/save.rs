//! The store as bytes for a save, and back. The encoding holds the
//! types and the keyed cells of each fact, then the types and the
//! projection of each dim. It holds no bound cells: a decode pours the
//! keyed cells into them, as a dim that a truncate replaced does. The
//! same store gives the same bytes, and decode gives a store that answers
//! each ask as the encoded one did.

use crate::encoding::{DecodeError, Problem, Reader, Writer};
use crate::spec::Spec;

use super::{FactIndex, Store};

#[cfg(test)]
mod tests;

impl Store {
    /// The format fingerprint: a hash of the encoding of the golden store
    /// in `save/tests.rs`. A change of the encoding changes it, and that
    /// test fails until this holds the new value.
    pub const FORMAT_FINGERPRINT: u64 = 0xc717_8946_55c7_72a7;

    /// Gives the encoding of the store to `put` in pieces of 1 to
    /// `piece_max` bytes. Pass the most of a save frame. After an error
    /// `put` gets no piece again.
    // Generic over the error of `put`, so the caller gets its own error
    // back. A callback, so the pieces of a large store are never in memory
    // at once.
    pub fn encode<PutError>(
        &self,
        piece_max: usize,
        mut put: impl FnMut(&[u8]) -> Result<(), PutError>,
    ) -> Result<(), PutError> {
        let mut result = Ok(());
        let mut sink = |piece: &[u8]| {
            if result.is_ok() {
                result = put(piece);
            }
        };
        let mut writer = Writer::new(piece_max, &mut sink);
        writer.count(self.rollups.len());
        writer.count(self.projections.len());
        for rollup in &self.rollups {
            writer.types(rollup.types());
            rollup.encode(&mut writer);
        }
        for projection in &self.projections {
            writer.types(projection.types());
            projection.encode(&mut writer);
        }
        writer.finish();
        result
    }

    /// The store of `spec` that the `pieces` of [`Store::encode`] hold,
    /// in their order. The caller checks that the bytes did not change, as
    /// the save file does: a decode does not look for a wrong value.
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
        read.map_err(DecodeError::Invalid)
    }

    fn read_pieces(spec: Spec, mut reader: Reader<'_>) -> Result<Store, Problem> {
        let mut store = Store::new(spec);
        if reader.count()? != store.rollups.len() || reader.count()? != store.projections.len() {
            return Err(Problem::OtherSpec);
        }
        for fact in 0..store.rollups.len() {
            let types = reader.types()?;
            if store.rollups[fact].set_types(&types).is_err() {
                return Err(Problem::OtherSpec);
            }
            store.rollups[fact].decode(&mut reader)?;
        }
        for dim in 0..store.projections.len() {
            let types = reader.types()?;
            if store.projections[dim].set_types(&types).is_err() {
                return Err(Problem::OtherSpec);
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
        Ok(store)
    }
}
