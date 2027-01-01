// SPDX-FileCopyrightText: 2026 Wyss Center for Bio and Neuroengineering
// SPDX-License-Identifier: Apache-2.0

//! Memory of the browser outside the WebAssembly module: images that wait between the levels of a
//! registration, and the zip archive. The module's own memory never shrinks, so what it does not
//! have to hold does not count for the rest of the run.

use std::cell::RefCell;
use std::io;

use fastwarp_reg::image_store::{ImageStore, StoredImage};
use fastwarp_reg::RegError;
use js_sys::{Array, Float64Array, Reflect, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::zip::Archive;

const CHUNK: usize = 4 << 20;

#[wasm_bindgen]
extern "C" {
    type Transferable;

    #[wasm_bindgen(method, catch)]
    fn transfer(this: &Transferable, length: u32) -> Result<JsValue, JsValue>;
}

fn new_array<T: JsCast>(name: &str, length: usize) -> Option<T> {
    let constructor: js_sys::Function = Reflect::get(&js_sys::global(), &JsValue::from_str(name))
        .ok()?
        .dyn_into()
        .ok()?;
    Reflect::construct(&constructor, &Array::of1(&JsValue::from_f64(length as f64)))
        .ok()?
        .dyn_into()
        .ok()
}

/// Keeps images in JavaScript arrays.
pub struct JsImages;

struct JsImage {
    values: RefCell<Option<Float64Array>>,
}

impl ImageStore for JsImages {
    fn store(&self, values: Vec<f64>) -> Result<Box<dyn StoredImage>, Vec<f64>> {
        let Some(array) = new_array::<Float64Array>("Float64Array", values.len()) else {
            return Err(values);
        };
        array.copy_from(&values);
        Ok(Box::new(JsImage {
            values: RefCell::new(Some(array)),
        }))
    }
}

impl StoredImage for JsImage {
    fn load(&self) -> fastwarp_reg::Result<Vec<f64>> {
        self.values
            .borrow()
            .as_ref()
            .map(Float64Array::to_vec)
            .ok_or_else(|| RegError::Invalid {
                what: "image store",
                message: "the image was released before its last use".into(),
            })
    }

    fn release(&self) {
        if let Some(array) = self.values.borrow_mut().take() {
            let buffer: Transferable = JsValue::from(array.buffer()).unchecked_into();
            let _ = buffer.transfer(0);
        }
    }
}

impl Drop for JsImage {
    fn drop(&mut self) {
        self.release();
    }
}

/// A zip archive in JavaScript arrays of 4 MiB.
#[derive(Default)]
pub struct JsArchive {
    chunks: Vec<Uint8Array>,
    size: usize,
}

impl JsArchive {
    /// The chunks in order, the last one cut to its content.
    pub fn into_parts(self) -> Array {
        let parts = Array::new();
        let mut left = self.size;
        for chunk in self.chunks {
            if left >= CHUNK {
                parts.push(&chunk);
            } else {
                parts.push(&chunk.slice(0, left as u32));
            }
            left = left.saturating_sub(CHUNK);
        }
        parts
    }

    fn put(&self, at: usize, bytes: &[u8]) -> io::Result<()> {
        let (mut at, mut left) = (at, bytes);
        while !left.is_empty() {
            let start = at % CHUNK;
            let (now, later) = left.split_at(left.len().min(CHUNK - start));
            let chunk = self
                .chunks
                .get(at / CHUNK)
                .ok_or_else(|| io::Error::other("a write past the end of the archive"))?;
            chunk
                .subarray(start as u32, (start + now.len()) as u32)
                .copy_from(now);
            at += now.len();
            left = later;
        }
        Ok(())
    }
}

impl Archive for JsArchive {
    fn size(&self) -> usize {
        self.size
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let end = self.size + bytes.len();
        while self.chunks.len() * CHUNK < end {
            let chunk = new_array::<Uint8Array>("Uint8Array", CHUNK).ok_or_else(|| {
                io::Error::other("the browser has no memory left for the zip file")
            })?;
            self.chunks.push(chunk);
        }
        self.put(self.size, bytes)?;
        self.size = end;
        Ok(())
    }

    fn overwrite(&mut self, at: usize, bytes: &[u8]) -> io::Result<()> {
        self.put(at, bytes)
    }
}
