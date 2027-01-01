// SPDX-FileCopyrightText: 2026 Wyss Center for Bio and Neuroengineering
// SPDX-License-Identifier: Apache-2.0

//! Full-resolution images kept outside the memory of the program between the levels that read them.
//!
//! The linear and the SyN stages smooth the full-resolution images anew at every level and do not
//! need the unsmoothed ones in between. In WebAssembly, whose memory never shrinks, an
//! [`ImageStore`] can hold them elsewhere, so that they do not add to the peak of every level.

use std::borrow::Cow;

use crate::error::Result;
use crate::grid::Grid;
use crate::pyramid::{smooth_for_level_cow, smooth_for_level_owned, SigmaUnits};
use crate::syn::SynChannel;
use crate::volume::Volume;

/// Takes the voxel values of an image out of the program's memory.
pub trait ImageStore {
    /// Stores `values`, or returns them when there is no room for them; the image then stays in
    /// the program's memory.
    fn store(&self, values: Vec<f64>) -> std::result::Result<Box<dyn StoredImage>, Vec<f64>>;
}

/// The voxel values of one image in an [`ImageStore`].
pub trait StoredImage {
    /// A copy of the values, bit for bit as they were stored; an error after
    /// [`StoredImage::release`].
    fn load(&self) -> Result<Vec<f64>>;

    /// Frees the stored values; called once no later level reads them.
    fn release(&self);
}

pub(crate) struct StoredVolume {
    grid: Grid,
    values: Box<dyn StoredImage>,
}

pub(crate) enum StageImage {
    Held(Volume<f64>),
    Stored(StoredVolume),
}

impl StageImage {
    pub(crate) fn new(volume: Volume<f64>, store: Option<&dyn ImageStore>) -> Result<Self> {
        let Some(store) = store else {
            return Ok(Self::Held(volume));
        };
        let (grid, values) = volume.into_parts();
        match store.store(values) {
            Ok(values) => Ok(Self::Stored(StoredVolume { grid, values })),
            Err(values) => Volume::from_vec(grid, values).map(Self::Held),
        }
    }

    fn source(&self) -> ImageSource<'_> {
        match self {
            Self::Held(volume) => ImageSource::Held(volume),
            Self::Stored(stored) => ImageSource::Stored(stored),
        }
    }
}

pub(crate) struct StageChannel {
    pub(crate) fixed: StageImage,
    pub(crate) moving: StageImage,
}

impl StageChannel {
    pub(crate) fn sources(&self) -> SourcePair<'_> {
        SourcePair {
            fixed: self.fixed.source(),
            moving: self.moving.source(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ImageSource<'a> {
    Held(&'a Volume<f64>),
    Stored(&'a StoredVolume),
}

impl<'a> ImageSource<'a> {
    pub(crate) fn grid(&self) -> &'a Grid {
        match *self {
            Self::Held(volume) => volume.grid(),
            Self::Stored(stored) => &stored.grid,
        }
    }

    pub(crate) fn smoothed(&self, sigma: f64, units: SigmaUnits) -> Result<Cow<'a, Volume<f64>>> {
        match *self {
            Self::Held(volume) => smooth_for_level_cow(volume, sigma, units),
            Self::Stored(stored) => {
                let volume = Volume::from_vec(stored.grid, stored.values.load()?)?;
                smooth_for_level_owned(volume, sigma, units).map(Cow::Owned)
            }
        }
    }

    pub(crate) fn release(&self) {
        if let Self::Stored(stored) = self {
            stored.values.release();
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SourcePair<'a> {
    pub(crate) fixed: ImageSource<'a>,
    pub(crate) moving: ImageSource<'a>,
}

impl<'a> SourcePair<'a> {
    pub(crate) fn held(fixed: &'a Volume<f64>, moving: &'a Volume<f64>) -> Self {
        Self {
            fixed: ImageSource::Held(fixed),
            moving: ImageSource::Held(moving),
        }
    }

    pub(crate) fn volumes(&self) -> Option<(&'a Volume<f64>, &'a Volume<f64>)> {
        match (self.fixed, self.moving) {
            (ImageSource::Held(fixed), ImageSource::Held(moving)) => Some((fixed, moving)),
            _ => None,
        }
    }
}

pub(crate) fn held_channels(channels: &[SynChannel]) -> Vec<SourcePair<'_>> {
    channels
        .iter()
        .map(|c| SourcePair::held(&c.fixed, &c.moving))
        .collect()
}
