//! Marking a file list that is stored in parts: each part is an object the
//! store must keep, and is read once however many checkpoints have it.

use checkpoint_cas::BlobReader;
use checkpoint_format::files_list::{Covers, List, ListVisit, PartRef};
use checkpoint_format::{CheckpointError, ContentHash, JsonValue};

use super::{blob_size, LenientSide, ObjectKind, SharedReads};
use crate::files_lane::{file_hash, list_walk};

/// Why a list could not be marked.
pub(super) enum Stop {
    /// An object it names (id, code).
    Unreadable(String, String),
    /// A part of the list itself.
    List(CheckpointError),
}

impl From<CheckpointError> for Stop {
    fn from(error: CheckpointError) -> Self {
        Stop::List(error)
    }
}

/// What the payload names, as positions; what is below a part is in
/// [`SharedReads::below`].
#[derive(Default)]
pub(super) struct Told {
    pub(super) objects: Vec<usize>,
    pub(super) unwalked: Vec<String>,
}

struct Marker<'a> {
    reads: &'a mut SharedReads,
    blobs: &'a BlobReader,
    record: &'a str,
    lenient: Option<&'a mut LenientSide>,
    told: Told,
    /// The parts the walk is in, and what each named so far.
    open: Vec<(usize, Vec<usize>)>,
}

impl Marker<'_> {
    fn blob(&mut self, hash: &ContentHash) -> Result<usize, Stop> {
        let lenient = self.lenient.is_some();
        let size = || match blob_size(self.blobs, hash) {
            Err(code) if lenient && code == "ENOENT" => Ok(0),
            size => size,
        };
        let at = self
            .reads
            .position(ObjectKind::Blob, hash.as_str(), size)
            .map_err(|code| Stop::Unreadable(hash.to_string(), code))?;
        if let Some(side) = self.lenient.as_deref_mut() {
            side.referrers
                .entry(format!("blob:{}", hash.as_str()))
                .or_insert_with(|| self.record.to_string());
        }
        Ok(at)
    }

    /// What `covers` names is not known.
    fn gap(&mut self, covers: &Covers) {
        let gap = format!("{covers} of record {}", self.record);
        if let Some(side) = &mut self.lenient {
            side.unwalked.push(gap.clone());
        }
        self.told.unwalked.push(gap);
    }

    fn name(&mut self, at: usize) {
        match self.open.last_mut() {
            Some((_, below)) => below.push(at),
            None => self.told.objects.push(at),
        }
    }
}

impl ListVisit<Stop> for Marker<'_> {
    fn files(&mut self, rows: Vec<JsonValue>) -> Result<(), Stop> {
        for row in &rows {
            if let Some(hash) = file_hash(row) {
                let at = self.blob(&ContentHash::new(hash)?)?;
                self.name(at);
            }
        }
        Ok(())
    }

    fn enter(&mut self, part: &PartRef, _: &Covers) -> Result<(), Stop> {
        let at = self.blob(&part.hash)?;
        self.open.push((at, Vec::new()));
        Ok(())
    }

    fn leave(&mut self, _: &PartRef) -> Result<(), Stop> {
        let (at, below) = self.open.pop().expect("every part left was entered");
        self.reads.below.insert(at, below);
        self.name(at);
        Ok(())
    }

    fn again(&mut self, part: &PartRef, covers: &Covers, sound: bool) -> Result<(), Stop> {
        let at = self.blob(&part.hash)?;
        self.name(at);
        if !sound {
            self.gap(covers);
        }
        Ok(())
    }

    fn broken(&mut self, part: &PartRef, covers: &Covers, error: Stop) -> Result<(), Stop> {
        match (error, &self.lenient) {
            // Reached, missing, and listed as that; what is below is unknown.
            (Stop::List(error), Some(_)) if error.code == "cas/missing-object" => {
                self.gap(covers);
                Ok(())
            }
            (Stop::List(error), _) => Err(Stop::List(covers.name(part, error))),
            (stop, _) => Err(stop),
        }
    }
}

pub(super) fn mark_list(
    reads: &mut SharedReads,
    blobs: &BlobReader,
    list: List,
    record: &str,
    lenient: Option<&mut LenientSide>,
) -> Result<Told, Stop> {
    let mut parts = std::mem::take(&mut reads.parts);
    let mut marker = Marker {
        reads: &mut *reads,
        blobs,
        record,
        lenient,
        told: Told::default(),
        open: Vec::new(),
    };
    let walked = list_walk(blobs, &mut parts).walk(list, &mut marker);
    let told = marker.told;
    reads.parts = parts;
    walked.map(|()| told)
}
