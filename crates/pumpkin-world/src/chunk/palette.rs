use std::{collections::HashMap, hash::Hash};

use pumpkin_data::{
    BlockState, BlockStateId,
    block_properties::{has_random_ticks, is_air, is_liquid},
    fluid::Fluid,
};
use pumpkin_util::encompassing_bits;
use tracing::warn;

use super::format::{ChunkSectionBiomes, ChunkSectionBlockStates};

fn bedrock_palette_bits(palette_len: usize) -> u8 {
    match encompassing_bits(palette_len) {
        bits @ 0..=6 => bits,
        7..=8 => 8,
        _ => 16,
    }
}

/// 3d array indexed by y,z,x
type AbstractCube<T, const DIM: usize> = [[[T; DIM]; DIM]; DIM];

#[inline]
#[must_use]
pub fn has_random_ticking_fluid(id: BlockStateId) -> bool {
    Fluid::from_state_id(id).is_some_and(|fluid| Fluid::same_fluid_type(fluid.id, Fluid::LAVA.id))
}

/// Returns the block state for Bedrock's secondary water storage.
///
/// Java stores water inside waterlogged and aquatic block states, while Bedrock stores it in a
/// separate subchunk layer. Pure fluid blocks stay in the primary layer.
#[must_use]
pub fn bedrock_water_state(id: BlockStateId) -> BlockStateId {
    let state = BlockState::from_id(id);
    if state.is_waterlogged() || (state.is_liquid() && Fluid::from_state_id(id).is_none()) {
        pumpkin_data::Block::WATER.default_state.id
    } else {
        pumpkin_data::Block::AIR.default_state.id
    }
}

#[inline]
fn alloc_zeroed_cube<const DIM: usize>() -> Box<AbstractCube<u8, DIM>> {
    use std::alloc::{Layout, alloc_zeroed, handle_alloc_error};
    let layout = Layout::new::<AbstractCube<u8, DIM>>();
    debug_assert!(layout.size() > 0);
    // SAFETY: `AbstractCube<u8, DIM>` is a plain byte array with alignment 1 and non-zero size
    // (`DIM` is 4 or 16, or 2 in tests), for which all-zeros is a valid bit pattern. We check
    // for null and hand ownership immediately to `Box::from_raw`.
    unsafe {
        let ptr = alloc_zeroed(layout);
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        Box::from_raw(ptr.cast::<AbstractCube<u8, DIM>>())
    }
}

#[inline]
fn write_var_u32(out: &mut Vec<u8>, mut val: u32) {
    while val >= 0x80 {
        out.push((val as u8) | 0x80);
        val >>= 7;
    }
    out.push(val as u8);
}

#[inline]
const fn pack_4bit_word(c: &[u8; 16]) -> u64 {
    // SWAR pack: 16 nibbles (each guaranteed < 16) packed into 64 bits with zero branches.
    let lo = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
    let lo2 = (lo & 0x00FF_00FF_00FF_00FF) | ((lo & 0xFF00_FF00_FF00_FF00) >> 4);
    let lo4 = (lo2 & 0x0000_FFFF_0000_FFFF) | ((lo2 & 0xFFFF_0000_FFFF_0000) >> 8);
    let lo_packed = (lo4 & 0xFFFF) | ((lo4 >> 16) & 0xFFFF_0000);

    let hi = u64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]);
    let hi2 = (hi & 0x00FF_00FF_00FF_00FF) | ((hi & 0xFF00_FF00_FF00_FF00) >> 4);
    let hi4 = (hi2 & 0x0000_FFFF_0000_FFFF) | ((hi2 & 0xFFFF_0000_FFFF_0000) >> 8);
    let hi_packed = (hi4 & 0xFFFF) | ((hi4 >> 16) & 0xFFFF_0000);

    lo_packed | (hi_packed << 32)
}

#[inline]
fn pack_indexed_const<const BITS: u8>(
    indices: &[u8],
    remap: Option<&[u8; 256]>,
    mut emit: impl FnMut(i64),
) {
    let per_word = (64 / BITS) as usize;
    if BITS == 4 && remap.is_none() {
        let (chunks, rem) = indices.as_chunks::<16>();
        for c in chunks {
            emit(pack_4bit_word(c) as i64);
        }
        if !rem.is_empty() {
            let mut acc = 0u64;
            for (i, &v) in rem.iter().enumerate() {
                acc |= u64::from(v) << (4 * i);
            }
            emit(acc as i64);
        }
        return;
    }
    if BITS == 8 && remap.is_none() {
        let (chunks, rem) = indices.as_chunks::<8>();
        for c in chunks {
            emit(u64::from_le_bytes(*c) as i64);
        }
        if !rem.is_empty() {
            let mut acc = 0u64;
            for (i, &v) in rem.iter().enumerate() {
                acc |= u64::from(v) << (8 * i);
            }
            emit(acc as i64);
        }
        return;
    }
    if let Some(table) = remap {
        if BITS == 4 {
            let (chunks, rem) = indices.as_chunks::<16>();
            for c in chunks {
                let mapped = [
                    table[c[0] as usize],
                    table[c[1] as usize],
                    table[c[2] as usize],
                    table[c[3] as usize],
                    table[c[4] as usize],
                    table[c[5] as usize],
                    table[c[6] as usize],
                    table[c[7] as usize],
                    table[c[8] as usize],
                    table[c[9] as usize],
                    table[c[10] as usize],
                    table[c[11] as usize],
                    table[c[12] as usize],
                    table[c[13] as usize],
                    table[c[14] as usize],
                    table[c[15] as usize],
                ];
                emit(pack_4bit_word(&mapped) as i64);
            }
            if !rem.is_empty() {
                let mut acc = 0u64;
                for (i, &v) in rem.iter().enumerate() {
                    acc |= u64::from(table[v as usize]) << (4 * i);
                }
                emit(acc as i64);
            }
            return;
        }
        for chunk in indices.chunks(per_word) {
            let mut acc = 0u64;
            for (i, &v) in chunk.iter().enumerate() {
                acc |= u64::from(table[v as usize]) << (u32::from(BITS) * i as u32);
            }
            emit(acc as i64);
        }
        return;
    }

    for chunk in indices.chunks(per_word) {
        let mut acc = 0u64;
        for (i, &v) in chunk.iter().enumerate() {
            acc |= u64::from(v) << (u32::from(BITS) * i as u32);
        }
        emit(acc as i64);
    }
}

fn pack_indexed_dispatch(
    indices: &[u8],
    bits_per_entry: u8,
    remap: Option<&[u8; 256]>,
    emit: impl FnMut(i64),
) {
    match bits_per_entry {
        1 => pack_indexed_const::<1>(indices, remap, emit),
        2 => pack_indexed_const::<2>(indices, remap, emit),
        3 => pack_indexed_const::<3>(indices, remap, emit),
        4 => pack_indexed_const::<4>(indices, remap, emit),
        5 => pack_indexed_const::<5>(indices, remap, emit),
        6 => pack_indexed_const::<6>(indices, remap, emit),
        7 => pack_indexed_const::<7>(indices, remap, emit),
        8 => pack_indexed_const::<8>(indices, remap, emit),
        _ => {
            let per_word = (64 / bits_per_entry) as usize;
            let mut emit = emit;
            for chunk in indices.chunks(per_word) {
                let mut acc = 0u64;
                for (i, &v) in chunk.iter().enumerate() {
                    let mapped = remap.map_or(v, |t| t[v as usize]);
                    acc |= u64::from(mapped) << (u32::from(bits_per_entry) * i as u32);
                }
                emit(acc as i64);
            }
        }
    }
}

#[inline]
fn unpack_be_const<const BITS: u8>(
    packed_be_bytes: &[u8],
    palette_len: usize,
    indices_flat: &mut [u8],
    counts: &mut [u16],
) {
    let per_word = (64 / BITS) as usize;
    let mask = (1u64 << BITS) - 1;
    let mut word_iter = packed_be_bytes.as_chunks::<8>().0.iter();

    if BITS == 4 {
        for chunk in indices_flat.chunks_mut(16) {
            let mut word = word_iter
                .next()
                .map_or(0u64, |bytes| u64::from_be_bytes(*bytes));
            for slot in chunk {
                let idx = (word & 0x0F) as usize;
                word >>= 4;
                if idx < palette_len {
                    *slot = idx as u8;
                    counts[idx] += 1;
                } else {
                    *slot = 0;
                    counts[0] += 1;
                }
            }
        }
        return;
    }

    for chunk in indices_flat.chunks_mut(per_word) {
        let mut word = word_iter
            .next()
            .map_or(0u64, |bytes| u64::from_be_bytes(*bytes));
        for slot in chunk {
            let idx = (word & mask) as usize;
            word >>= BITS;
            if idx < palette_len {
                *slot = idx as u8;
                counts[idx] += 1;
            } else {
                *slot = 0;
                counts[0] += 1;
            }
        }
    }
}

#[derive(Clone)]
pub struct HeterogeneousPaletteData<V: Hash + Eq + Copy, const DIM: usize> {
    storage: PaletteStorage<V, DIM>,
    palette: Vec<V>,
    counts: Vec<u16>,
    /// Number of slots with `counts[i] > 0`. Dead slots (`counts[i] == 0`) remain as lazy
    /// tombstones and are recycled on subsequent inserts instead of rescanning the 4,096-entry
    /// index cube on every `count -> 0` transition.
    live_entries: u16,
}

#[derive(Clone)]
enum PaletteStorage<V, const DIM: usize> {
    Dense(Box<AbstractCube<V, DIM>>),
    Indexed(Box<AbstractCube<u8, DIM>>),
}

impl<V: Hash + Eq + Copy + Default, const DIM: usize> HeterogeneousPaletteData<V, DIM> {
    #[inline]
    fn get(&self, x: usize, y: usize, z: usize) -> V {
        debug_assert!(x < DIM);
        debug_assert!(y < DIM);
        debug_assert!(z < DIM);

        match &self.storage {
            PaletteStorage::Dense(cube) => cube[y][z][x],
            PaletteStorage::Indexed(indices) => self.palette[indices[y][z][x] as usize],
        }
    }

    /// Returns the original value at `(x, y, z)`.
    fn set(&mut self, x: usize, y: usize, z: usize, value: V) -> V {
        debug_assert!(x < DIM);
        debug_assert!(y < DIM);
        debug_assert!(z < DIM);

        match &mut self.storage {
            PaletteStorage::Indexed(indices) => {
                let original_index = indices[y][z][x] as usize;
                let original = self.palette[original_index];
                if original == value {
                    return original;
                }

                let old_count = self.counts[original_index] - 1;
                self.counts[original_index] = old_count;
                if old_count == 0 {
                    self.live_entries -= 1;
                }

                // Single scan over palette: find existing live `value` or first tombstone.
                // If `old_count == 0`, `original_index` is immediately recyclable in place.
                let mut free_index: Option<usize> = (old_count == 0).then_some(original_index);
                let mut found_index: Option<usize> = None;
                for (i, (&entry, &count)) in self.palette.iter().zip(&self.counts).enumerate() {
                    if count > 0 {
                        if entry == value {
                            found_index = Some(i);
                            break;
                        }
                    } else if free_index.is_none() {
                        free_index = Some(i);
                    }
                }

                if let Some(idx) = found_index {
                    self.counts[idx] += 1;
                    indices[y][z][x] = idx as u8;
                } else if let Some(idx) = free_index {
                    self.palette[idx] = value;
                    self.counts[idx] = 1;
                    self.live_entries += 1;
                    indices[y][z][x] = idx as u8;
                } else {
                    let new_index = self.palette.len();
                    self.palette.push(value);
                    self.counts.push(1);
                    self.live_entries += 1;
                    if new_index <= 255 {
                        indices[y][z][x] = new_index as u8;
                    } else {
                        // All 256 indexed slots are live; upgrade to dense storage.
                        let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
                        let dst = cube.as_flattened_mut().as_flattened_mut();
                        let src = indices.as_flattened().as_flattened();
                        for (d, &idx) in dst.iter_mut().zip(src.iter()) {
                            *d = self.palette[idx as usize];
                        }
                        cube[y][z][x] = value;
                        self.storage = PaletteStorage::Dense(cube);
                    }
                }

                original
            }
            PaletteStorage::Dense(cube) => {
                let original = cube[y][z][x];
                if original == value {
                    return original;
                }

                let mut original_index = None;
                let mut found_index = None;
                let mut free_index = None;
                for (i, (&entry, &count)) in self.palette.iter().zip(&self.counts).enumerate() {
                    if count > 0 {
                        if entry == original {
                            original_index = Some(i);
                        } else if entry == value {
                            found_index = Some(i);
                        }
                    } else if free_index.is_none() {
                        free_index = Some(i);
                    }
                }

                if let Some(orig_idx) = original_index {
                    let old_count = self.counts[orig_idx] - 1;
                    self.counts[orig_idx] = old_count;
                    if old_count == 0 {
                        self.live_entries -= 1;
                        if free_index.is_none() {
                            free_index = Some(orig_idx);
                        }
                    }
                }

                if let Some(idx) = found_index {
                    self.counts[idx] += 1;
                } else if let Some(idx) = free_index {
                    self.palette[idx] = value;
                    self.counts[idx] = 1;
                    self.live_entries += 1;
                } else {
                    self.palette.push(value);
                    self.counts.push(1);
                    self.live_entries += 1;
                }

                cube[y][z][x] = value;
                original
            }
        }
    }

    /// Builds a compacted live palette and optional `[u8; 256]` index remap table when tombstones
    /// shift any live entry's index. Returns `None` for the remap table when every live entry
    /// already sits at its compacted index (no tombstones, or only trailing tombstones).
    fn compact_live_palette(&self) -> (Vec<V>, Option<[u8; 256]>) {
        if self.live_entries as usize == self.palette.len() {
            return (self.palette.clone(), None);
        }
        let mut live = Vec::with_capacity(self.live_entries as usize);
        let mut remap = [0u8; 256];
        let mut needs_remap = false;
        for (old_idx, (&val, &count)) in self.palette.iter().zip(&self.counts).enumerate() {
            if count > 0 {
                let new_idx = live.len();
                live.push(val);
                if old_idx < 256 {
                    remap[old_idx] = new_idx as u8;
                }
                if old_idx != new_idx {
                    needs_remap = true;
                }
            }
        }
        (live, needs_remap.then_some(remap))
    }
}

/// A paletted container is a cube of registry ids. It uses a custom compression scheme based on how
/// may distinct registry ids are in the cube.
#[derive(Clone)]
pub enum PalettedContainer<V: Hash + Eq + Copy + Default, const DIM: usize> {
    Homogeneous(V),
    Heterogeneous(Box<HeterogeneousPaletteData<V, DIM>>),
}

impl<V: Hash + Eq + Copy + Default, const DIM: usize> PalettedContainer<V, DIM> {
    pub const SIZE: usize = DIM;
    pub const VOLUME: usize = DIM * DIM * DIM;

    fn from_cube(cube: Box<AbstractCube<V, DIM>>) -> Self {
        let mut palette: Vec<V> = Vec::new();
        let mut counts: Vec<u16> = Vec::new();

        // Iterate over the flattened cube to populate the palette and counts
        for val in cube.as_flattened().as_flattened() {
            if let Some(index) = palette.iter().position(|v| v == val) {
                // Value already exists, increment its count
                counts[index] += 1;
            } else {
                // New value, add it to the palette and start its count
                palette.push(*val);
                counts.push(1);
            }
        }

        if palette.len() == 1 {
            // Fast path: the cube is homogeneous, so we can store just one value
            Self::Homogeneous(palette[0])
        } else {
            let live_entries = palette.len() as u16;
            // Heterogeneous cube, store the full data
            if palette.len() <= 256 && std::mem::size_of::<V>() > 1 {
                let mut indices = alloc_zeroed_cube::<DIM>();
                for (i, v) in cube.as_flattened().as_flattened().iter().enumerate() {
                    let idx = palette.iter().position(|p| p == v).unwrap_or(0);
                    indices.as_flattened_mut().as_flattened_mut()[i] = idx as u8;
                }
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Indexed(indices),
                    palette,
                    counts,
                    live_entries,
                }))
            } else {
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Dense(cube),
                    palette,
                    counts,
                    live_entries,
                }))
            }
        }
    }

    /// Builds a complete palette without paying the bookkeeping cost of individual mutations.
    #[expect(clippy::too_many_lines)]
    pub(crate) fn from_fn(mut value_at: impl FnMut(usize, usize, usize) -> V) -> Self {
        let first = value_at(0, 0, 0);
        let mut first_count: u16 = 1;
        let mut first_diff = None;

        'homogeneous: for y in 0..DIM {
            for z in 0..DIM {
                let x_start = usize::from(y == 0 && z == 0);
                for x in x_start..DIM {
                    let value = value_at(x, y, z);
                    if value == first {
                        first_count += 1;
                    } else {
                        first_diff = Some((x, y, z, value));
                        break 'homogeneous;
                    }
                }
            }
        }

        let Some((diff_x, diff_y, diff_z, second)) = first_diff else {
            return Self::Homogeneous(first);
        };

        let mut palette = Vec::with_capacity(16);
        palette.push(first);
        palette.push(second);
        let mut counts = Vec::<u16>::with_capacity(16);
        counts.push(first_count);
        counts.push(1);

        if std::mem::size_of::<V>() <= 1 {
            let mut cube = Box::new([[[first; DIM]; DIM]; DIM]);
            cube[diff_y][diff_z][diff_x] = second;
            let mut last_val = second;
            let mut last_idx = 1usize;

            for (y, plane) in cube.iter_mut().enumerate().skip(diff_y) {
                let z_start = if y == diff_y { diff_z } else { 0 };
                for (z, row) in plane.iter_mut().enumerate().skip(z_start) {
                    let x_start = if y == diff_y && z == diff_z {
                        diff_x + 1
                    } else {
                        0
                    };
                    for (x, cell) in row.iter_mut().enumerate().skip(x_start) {
                        let value = value_at(x, y, z);
                        *cell = value;
                        let index = if value == last_val {
                            last_idx
                        } else if let Some(idx) = palette.iter().position(|&e| e == value) {
                            last_val = value;
                            last_idx = idx;
                            idx
                        } else {
                            palette.push(value);
                            counts.push(0);
                            last_val = value;
                            last_idx = palette.len() - 1;
                            last_idx
                        };
                        counts[index] += 1;
                    }
                }
            }

            let live_entries = palette.len() as u16;
            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Dense(cube),
                palette,
                counts,
                live_entries,
            }));
        }

        let mut indices = alloc_zeroed_cube::<DIM>();
        indices[diff_y][diff_z][diff_x] = 1;
        let mut dense_cube: Option<Box<[[[V; DIM]; DIM]; DIM]>> = None;
        let mut last_val = second;
        let mut last_idx = 1usize;

        for y in diff_y..DIM {
            let z_start = if y == diff_y { diff_z } else { 0 };
            for z in z_start..DIM {
                let x_start = if y == diff_y && z == diff_z {
                    diff_x + 1
                } else {
                    0
                };
                for x in x_start..DIM {
                    let value = value_at(x, y, z);
                    let index = if value == last_val {
                        counts[last_idx] += 1;
                        last_idx
                    } else if value == first {
                        counts[0] += 1;
                        last_val = first;
                        last_idx = 0;
                        0
                    } else if let Some(idx) = palette.iter().position(|&e| e == value) {
                        counts[idx] += 1;
                        last_val = value;
                        last_idx = idx;
                        idx
                    } else {
                        palette.push(value);
                        counts.push(1);
                        let idx = palette.len() - 1;
                        last_val = value;
                        last_idx = idx;
                        if idx == 256 {
                            let mut cube = Box::new([[[first; DIM]; DIM]; DIM]);
                            for cy in 0..=y {
                                let cz_end = if cy == y { z + 1 } else { DIM };
                                for cz in 0..cz_end {
                                    let cx_end = if cy == y && cz == z { x } else { DIM };
                                    for cx in 0..cx_end {
                                        cube[cy][cz][cx] = palette[indices[cy][cz][cx] as usize];
                                    }
                                }
                            }
                            dense_cube = Some(cube);
                        }
                        idx
                    };

                    if let Some(cube) = &mut dense_cube {
                        cube[y][z][x] = value;
                    } else {
                        indices[y][z][x] = index as u8;
                    }
                }
            }
        }

        let live_entries = palette.len() as u16;
        let storage = dense_cube.map_or(PaletteStorage::Indexed(indices), PaletteStorage::Dense);
        Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
            storage,
            palette,
            counts,
            live_entries,
        }))
    }

    fn bits_per_entry(&self) -> u8 {
        match self {
            Self::Homogeneous(_) => 0,
            Self::Heterogeneous(data) => encompassing_bits(data.live_entries as usize),
        }
    }

    pub fn to_palette_and_packed_data(&self, bits_per_entry: u8) -> (Box<[V]>, Box<[i64]>) {
        match self {
            Self::Homogeneous(registry_id) => (Box::new([*registry_id]), Box::new([])),
            Self::Heterogeneous(data) => {
                let (live_palette, remap) = data.compact_live_palette();
                debug_assert!(bits_per_entry >= encompassing_bits(live_palette.len()));
                debug_assert!(bits_per_entry <= 15);

                let blocks_per_i64 = (64 / bits_per_entry) as usize;
                let word_count = Self::VOLUME.div_ceil(blocks_per_i64);
                let mut packed_indices = Vec::with_capacity(word_count);

                match &data.storage {
                    PaletteStorage::Dense(cube) => {
                        let flat = cube.as_flattened().as_flattened();
                        if live_palette.len() > 16 {
                            let lookup: rustc_hash::FxHashMap<V, usize> = live_palette
                                .iter()
                                .enumerate()
                                .map(|(idx, &v)| (v, idx))
                                .collect();
                            for chunk in flat.chunks(blocks_per_i64) {
                                let mut acc = 0u64;
                                for (index, key) in chunk.iter().enumerate() {
                                    let key_index = lookup.get(key).copied().unwrap_or(0);
                                    acc |= (key_index as u64)
                                        << (u64::from(bits_per_entry) * index as u64);
                                }
                                packed_indices.push(acc as i64);
                            }
                        } else {
                            for chunk in flat.chunks(blocks_per_i64) {
                                let mut acc = 0u64;
                                for (index, key) in chunk.iter().enumerate() {
                                    let key_index =
                                        live_palette.iter().position(|x| x == key).unwrap_or(0);
                                    acc |= (key_index as u64)
                                        << (u64::from(bits_per_entry) * index as u64);
                                }
                                packed_indices.push(acc as i64);
                            }
                        }
                    }
                    PaletteStorage::Indexed(indices) => {
                        let flat = indices.as_flattened().as_flattened();
                        pack_indexed_dispatch(flat, bits_per_entry, remap.as_ref(), |word| {
                            packed_indices.push(word);
                        });
                    }
                }

                (
                    live_palette.into_boxed_slice(),
                    packed_indices.into_boxed_slice(),
                )
            }
        }
    }

    /// Unpacks a palette directly from big-endian packed `i64` bytes (zero intermediate `Vec<i64>`).
    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn from_palette_and_packed_be_bytes(
        palette: &[V],
        packed_be_bytes: &[u8],
        minimum_bits_per_entry: u8,
    ) -> Self {
        if palette.is_empty() {
            warn!("No palette data! Defaulting...");
            return Self::Homogeneous(V::default());
        }

        if palette.len() == 1 {
            return Self::Homogeneous(palette[0]);
        }

        let bits_per_key = encompassing_bits(palette.len()).max(minimum_bits_per_entry);
        let keys_per_i64 = (64 / bits_per_key) as usize;

        if palette.len() <= 256 && std::mem::size_of::<V>() > 1 {
            let mut indices = alloc_zeroed_cube::<DIM>();
            let mut counts = vec![0u16; palette.len()];
            let indices_flat = indices.as_flattened_mut().as_flattened_mut();

            match bits_per_key {
                1 => {
                    unpack_be_const::<1>(packed_be_bytes, palette.len(), indices_flat, &mut counts);
                }
                2 => {
                    unpack_be_const::<2>(packed_be_bytes, palette.len(), indices_flat, &mut counts);
                }
                3 => {
                    unpack_be_const::<3>(packed_be_bytes, palette.len(), indices_flat, &mut counts);
                }
                4 => {
                    unpack_be_const::<4>(packed_be_bytes, palette.len(), indices_flat, &mut counts);
                }
                5 => {
                    unpack_be_const::<5>(packed_be_bytes, palette.len(), indices_flat, &mut counts);
                }
                6 => {
                    unpack_be_const::<6>(packed_be_bytes, palette.len(), indices_flat, &mut counts);
                }
                7 => {
                    unpack_be_const::<7>(packed_be_bytes, palette.len(), indices_flat, &mut counts);
                }
                8 => {
                    unpack_be_const::<8>(packed_be_bytes, palette.len(), indices_flat, &mut counts);
                }
                _ => {
                    let index_mask = (1u64 << bits_per_key) - 1;
                    let mut word_iter = packed_be_bytes.as_chunks::<8>().0.iter();
                    for chunk in indices_flat.chunks_mut(keys_per_i64) {
                        let mut word = word_iter
                            .next()
                            .map_or(0u64, |bytes| u64::from_be_bytes(*bytes));
                        for slot in chunk {
                            let idx = (word & index_mask) as usize;
                            word >>= bits_per_key;
                            if idx < palette.len() {
                                *slot = idx as u8;
                                counts[idx] += 1;
                            } else {
                                *slot = 0;
                                counts[0] += 1;
                            }
                        }
                    }
                }
            }

            let live_entries = counts.iter().filter(|&&c| c > 0).count() as u16;
            if live_entries == 1
                && let Some((idx, _)) = counts.iter().enumerate().find(|(_, c)| **c > 0)
            {
                return Self::Homogeneous(palette[idx]);
            }

            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Indexed(indices),
                palette: palette.to_vec(),
                counts,
                live_entries,
            }));
        }

        let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
        let flat = cube.as_flattened_mut().as_flattened_mut();
        let mut counts = vec![0u16; palette.len()];
        let index_mask = (1u64 << bits_per_key) - 1;
        let mut word_iter = packed_be_bytes.as_chunks::<8>().0.iter();
        for chunk in flat.chunks_mut(keys_per_i64) {
            let mut word = word_iter
                .next()
                .map_or(0u64, |bytes| u64::from_be_bytes(*bytes));
            for slot in chunk {
                let idx = (word & index_mask) as usize;
                word >>= bits_per_key;
                if let Some(&val) = palette.get(idx) {
                    *slot = val;
                    counts[idx] += 1;
                } else {
                    *slot = V::default();
                }
            }
        }

        let live_entries = counts.iter().filter(|&&c| c > 0).count() as u16;
        if live_entries == 1
            && let Some((idx, _)) = counts.iter().enumerate().find(|(_, c)| **c > 0)
        {
            return Self::Homogeneous(palette[idx]);
        }

        Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
            storage: PaletteStorage::Dense(cube),
            palette: palette.to_vec(),
            counts,
            live_entries,
        }))
    }

    #[must_use]
    pub fn from_palette_and_packed_data(
        palette: &[V],
        packed_data: &[i64],
        minimum_bits_per_entry: u8,
    ) -> Self {
        if palette.is_empty() {
            warn!("No palette data! Defaulting...");
            return Self::Homogeneous(V::default());
        }

        if palette.len() == 1 {
            return Self::Homogeneous(palette[0]);
        }

        let bits_per_key = encompassing_bits(palette.len()).max(minimum_bits_per_entry);
        let index_mask = (1u64 << bits_per_key) - 1;
        let keys_per_i64 = (64 / bits_per_key) as usize;

        // Optimized path for indexed storage if palette is small enough
        if palette.len() <= 256 && std::mem::size_of::<V>() > 1 {
            let mut indices = alloc_zeroed_cube::<DIM>();
            let mut counts = vec![0u16; palette.len()];
            let indices_flat = indices.as_flattened_mut().as_flattened_mut();

            let mut packed_data_iter = packed_data.iter();
            for chunk in indices_flat.chunks_mut(keys_per_i64) {
                let mut word = (*packed_data_iter.next().unwrap_or(&0)) as u64;
                for slot in chunk {
                    let idx = (word & index_mask) as usize;
                    word >>= bits_per_key;
                    if idx < palette.len() {
                        *slot = idx as u8;
                        counts[idx] += 1;
                    } else {
                        warn!("Lookup index out of bounds! Defaulting...");
                        counts[0] += 1;
                    }
                }
            }

            let live_entries = counts.iter().filter(|&&c| c > 0).count() as u16;
            if live_entries == 1
                && let Some((idx, _)) = counts.iter().enumerate().find(|(_, c)| **c > 0)
            {
                return Self::Homogeneous(palette[idx]);
            }

            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Indexed(indices),
                palette: palette.to_vec(),
                counts,
                live_entries,
            }));
        }

        let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
        let flat = cube.as_flattened_mut().as_flattened_mut();
        let mut counts = vec![0u16; palette.len()];
        let mut packed_data_iter = packed_data.iter();
        for chunk in flat.chunks_mut(keys_per_i64) {
            let mut word = (*packed_data_iter.next().unwrap_or(&0)) as u64;
            for slot in chunk {
                let idx = (word & index_mask) as usize;
                word >>= bits_per_key;
                if let Some(&value) = palette.get(idx) {
                    *slot = value;
                    counts[idx] += 1;
                } else {
                    warn!("Lookup index out of bounds! Defaulting...");
                    *slot = V::default();
                }
            }
        }

        let live_entries = counts.iter().filter(|&&c| c > 0).count() as u16;
        if live_entries == 1
            && let Some((idx, _)) = counts.iter().enumerate().find(|(_, c)| **c > 0)
        {
            return Self::Homogeneous(palette[idx]);
        }

        Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
            storage: PaletteStorage::Dense(cube),
            palette: palette.to_vec(),
            counts,
            live_entries,
        }))
    }

    pub fn get(&self, x: usize, y: usize, z: usize) -> V {
        match self {
            Self::Homogeneous(value) => *value,
            Self::Heterogeneous(data) => data.get(x, y, z),
        }
    }

    pub fn set(&mut self, x: usize, y: usize, z: usize, value: V) -> V {
        debug_assert!(x < Self::SIZE);
        debug_assert!(y < Self::SIZE);
        debug_assert!(z < Self::SIZE);

        match self {
            Self::Homogeneous(original) => {
                let original = *original;
                if value != original {
                    pumpkin_profiler::profile_count!(
                        pumpkin_profiler::CounterId::PaletteHomoToHetero
                    );
                    let mut palette = Vec::with_capacity(4);
                    palette.push(original);
                    palette.push(value);
                    let mut counts = Vec::with_capacity(4);
                    counts.push((Self::VOLUME - 1) as u16);
                    counts.push(1);

                    let storage = if std::mem::size_of::<V>() > 1 {
                        let mut indices = alloc_zeroed_cube::<DIM>();
                        indices[y][z][x] = 1;
                        PaletteStorage::Indexed(indices)
                    } else {
                        let mut cube = Box::new([[[original; DIM]; DIM]; DIM]);
                        cube[y][z][x] = value;
                        PaletteStorage::Dense(cube)
                    };

                    *self = Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                        storage,
                        palette,
                        counts,
                        live_entries: 2,
                    }));
                }
                original
            }
            Self::Heterogeneous(data) => {
                let original = data.set(x, y, z, value);
                if data.live_entries <= 1 {
                    *self = Self::Homogeneous(value);
                }
                original
            }
        }
    }

    /// Returns the single stored value when the container is homogeneous.
    #[inline]
    #[must_use]
    pub const fn homogeneous(&self) -> Option<V> {
        match self {
            Self::Homogeneous(value) => Some(*value),
            Self::Heterogeneous(_) => None,
        }
    }

    /// Returns whether any stored value matches the predicate.
    #[must_use]
    pub fn contains_matching(&self, mut predicate: impl FnMut(V) -> bool) -> bool {
        match self {
            Self::Homogeneous(value) => predicate(*value),
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(&data.counts)
                .any(|(&value, &count)| count > 0 && predicate(value)),
        }
    }

    pub fn iter(&self) -> Box<dyn Iterator<Item = V> + '_> {
        match self {
            Self::Homogeneous(registry_id) => {
                Box::new(std::iter::repeat_n(*registry_id, Self::VOLUME))
            }
            Self::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Dense(cube) => {
                    Box::new(cube.as_flattened().as_flattened().iter().copied())
                }
                PaletteStorage::Indexed(indices) => Box::new(
                    indices
                        .as_flattened()
                        .as_flattened()
                        .iter()
                        .map(|&idx| data.palette[idx as usize]),
                ),
            },
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Homogeneous(value) => *value == V::default(),
            Self::Heterogeneous(_) => false,
        }
    }
}

impl<'a, V: Hash + Eq + Copy + Default, const DIM: usize> IntoIterator
    for &'a PalettedContainer<V, DIM>
{
    type Item = V;
    type IntoIter = Box<dyn Iterator<Item = Self::Item> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            PalettedContainer::Homogeneous(registry_id) => Box::new(std::iter::repeat_n(
                *registry_id,
                PalettedContainer::<V, DIM>::VOLUME,
            )),
            PalettedContainer::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Dense(cube) => {
                    Box::new(cube.as_flattened().as_flattened().iter().copied())
                }
                PaletteStorage::Indexed(indices) => Box::new(
                    indices
                        .as_flattened()
                        .as_flattened()
                        .iter()
                        .map(|&idx| data.palette[idx as usize]),
                ),
            },
        }
    }
}

impl<V: Default + Hash + Eq + Copy, const DIM: usize> Default for PalettedContainer<V, DIM> {
    fn default() -> Self {
        Self::Homogeneous(V::default())
    }
}

impl BiomePalette {
    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u8> {
        match self {
            Self::Homogeneous(registry_id) => NetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(*registry_id),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.live_entries as usize);
                if raw_bits_per_entry > BIOME_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = BIOME_NETWORK_MAX_BITS;
                    let values_per_i64 = (64 / bits_per_entry) as usize;
                    let mut packed_data = Vec::with_capacity(Self::VOLUME.div_ceil(values_per_i64));
                    match &data.storage {
                        PaletteStorage::Dense(cube) => {
                            let flat = cube.as_flattened().as_flattened();
                            for chunk in flat.chunks(values_per_i64) {
                                let mut acc = 0u64;
                                for (i, &value) in chunk.iter().enumerate() {
                                    acc |=
                                        u64::from(value) << (u64::from(bits_per_entry) * i as u64);
                                }
                                packed_data.push(acc as i64);
                            }
                        }
                        PaletteStorage::Indexed(indices) => {
                            let flat = indices.as_flattened().as_flattened();
                            for chunk in flat.chunks(values_per_i64) {
                                let mut acc = 0u64;
                                for (i, &idx) in chunk.iter().enumerate() {
                                    let value = data.palette[idx as usize];
                                    acc |=
                                        u64::from(value) << (u64::from(bits_per_entry) * i as u64);
                                }
                                packed_data.push(acc as i64);
                            }
                        }
                    }

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Direct,
                        packed_data: packed_data.into_boxed_slice(),
                    }
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BIOME_NETWORK_MIN_MAP_BITS);
                    let (palette, packed) = self.to_palette_and_packed_data(bits_per_entry);

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Indirect(palette),
                        packed_data: packed,
                    }
                }
            }
        }
    }

    /// Streams this biome palette directly into a Java network chunk buffer with zero heap
    /// allocations. Returns the number of packed `i64` words written.
    pub fn write_java_network(&self, out: &mut Vec<u8>, write_data_len: bool) -> i32 {
        match self {
            Self::Homogeneous(registry_id) => {
                out.push(0);
                write_var_u32(out, u32::from(*registry_id));
                if write_data_len {
                    out.push(0);
                }
                0
            }
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.live_entries as usize);
                if raw_bits_per_entry > BIOME_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = BIOME_NETWORK_MAX_BITS;
                    let values_per_i64 = (64 / bits_per_entry) as usize;
                    let word_count = Self::VOLUME.div_ceil(values_per_i64);
                    out.push(bits_per_entry);
                    if write_data_len {
                        write_var_u32(out, word_count as u32);
                    }
                    out.reserve(word_count * 8);
                    match &data.storage {
                        PaletteStorage::Dense(cube) => {
                            for chunk in cube.as_flattened().as_flattened().chunks(values_per_i64) {
                                let mut acc = 0u64;
                                for (i, &value) in chunk.iter().enumerate() {
                                    acc |=
                                        u64::from(value) << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                        PaletteStorage::Indexed(indices) => {
                            for chunk in
                                indices.as_flattened().as_flattened().chunks(values_per_i64)
                            {
                                let mut acc = 0u64;
                                for (i, &idx) in chunk.iter().enumerate() {
                                    let value = data.palette[idx as usize];
                                    acc |=
                                        u64::from(value) << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                    }
                    word_count as i32
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BIOME_NETWORK_MIN_MAP_BITS);
                    let values_per_i64 = (64 / bits_per_entry) as usize;
                    let word_count = Self::VOLUME.div_ceil(values_per_i64);
                    out.push(bits_per_entry);
                    write_var_u32(out, u32::from(data.live_entries));
                    let mut biome_to_idx = [0u8; 256];
                    let mut compact_idx = 0u8;
                    for (&biome_id, &count) in data.palette.iter().zip(&data.counts) {
                        if count > 0 {
                            write_var_u32(out, u32::from(biome_id));
                            biome_to_idx[biome_id as usize] = compact_idx;
                            compact_idx += 1;
                        }
                    }
                    if write_data_len {
                        write_var_u32(out, word_count as u32);
                    }
                    out.reserve(word_count * 8);
                    match &data.storage {
                        PaletteStorage::Dense(cube) => {
                            for chunk in cube.as_flattened().as_flattened().chunks(values_per_i64) {
                                let mut acc = 0u64;
                                for (i, &biome_id) in chunk.iter().enumerate() {
                                    acc |= u64::from(biome_to_idx[biome_id as usize])
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                        PaletteStorage::Indexed(indices) => {
                            for chunk in
                                indices.as_flattened().as_flattened().chunks(values_per_i64)
                            {
                                let mut acc = 0u64;
                                for (i, &idx) in chunk.iter().enumerate() {
                                    let biome_id = data.palette[idx as usize];
                                    acc |= u64::from(biome_to_idx[biome_id as usize])
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                    }
                    word_count as i32
                }
            }
        }
    }

    /// Streams this biome palette into an Anvil NBT `biomes` compound (`palette` + optional `data`).
    pub(crate) fn write_anvil_nbt(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;
        // TAG_List (0x09) "palette" of TAG_String (0x08)
        out.put_u8(0x09);
        out.put_u16(7);
        out.extend_from_slice(b"palette");
        out.put_u8(0x08);

        let write_biome_str = |out: &mut Vec<u8>, id: u8| {
            let name = pumpkin_data::biome::Biome::from_id(id).map_or("plains", |b| b.registry_id);
            if name.starts_with("minecraft:") {
                out.put_u16(name.len() as u16);
            } else {
                out.put_u16((10 + name.len()) as u16);
                out.extend_from_slice(b"minecraft:");
            }
            out.extend_from_slice(name.as_bytes());
        };

        match self {
            Self::Homogeneous(id) => {
                out.put_i32(1);
                write_biome_str(out, *id);
            }
            Self::Heterogeneous(data) => {
                let live_len = data.live_entries as usize;
                out.put_i32(live_len as i32);
                let mut biome_to_idx = [0u8; 256];
                let mut compact_idx = 0u8;
                for (&biome_id, &count) in data.palette.iter().zip(&data.counts) {
                    if count > 0 {
                        write_biome_str(out, biome_id);
                        biome_to_idx[biome_id as usize] = compact_idx;
                        compact_idx += 1;
                    }
                }
                #[expect(clippy::unnecessary_min_or_max)]
                let bits_per_entry = encompassing_bits(live_len).max(BIOME_DISK_MIN_BITS);
                if let Some(values_per_i64) = 64u8.checked_div(bits_per_entry) {
                    let values_per_i64 = values_per_i64 as usize;
                    let word_count = Self::VOLUME.div_ceil(values_per_i64);
                    // TAG_LongArray (0x0C) "data"
                    out.put_u8(0x0C);
                    out.put_u16(4);
                    out.extend_from_slice(b"data");
                    out.put_i32(word_count as i32);
                    out.reserve(word_count * 8);
                    match &data.storage {
                        PaletteStorage::Dense(cube) => {
                            for chunk in cube.as_flattened().as_flattened().chunks(values_per_i64) {
                                let mut acc = 0u64;
                                for (i, &biome_id) in chunk.iter().enumerate() {
                                    acc |= u64::from(biome_to_idx[biome_id as usize])
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                        PaletteStorage::Indexed(indices) => {
                            for chunk in
                                indices.as_flattened().as_flattened().chunks(values_per_i64)
                            {
                                let mut acc = 0u64;
                                for (i, &idx) in chunk.iter().enumerate() {
                                    let biome_id = data.palette[idx as usize];
                                    acc |= u64::from(biome_to_idx[biome_id as usize])
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn pump_binary_size(&self) -> usize {
        match self {
            Self::Homogeneous(_) => 2,
            Self::Heterogeneous(data) => 2 + data.live_entries as usize * 3 + Self::VOLUME,
        }
    }

    #[must_use]
    pub fn convert_be_network(&self) -> BeNetworkSerialization<u8> {
        match self {
            Self::Homogeneous(registry_id) => BeNetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(
                    pumpkin_data::biome::Biome::from_id(*registry_id)
                        .map_or(1, |b| b.be_network_id),
                ),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let (live_palette, _) = data.compact_live_palette();
                let bits_per_entry = bedrock_palette_bits(live_palette.len());

                let key_to_index_map: HashMap<_, usize> = live_palette
                    .iter()
                    .enumerate()
                    .map(|(index, key)| (*key, index))
                    .collect();

                let biomes_per_word = 32 / bits_per_entry;
                let volume: usize = 4096;
                let expected_word_count = volume.div_ceil(biomes_per_word as usize);
                let mut packed_data = Vec::with_capacity(expected_word_count);

                let mut current_word: u32 = 0;
                let mut current_index_in_word = 0;

                for x in 0..16 {
                    for y in 0..16 {
                        for z in 0..16 {
                            let key = self.get(x / 4, z / 4, y / 4);
                            let key_index = key_to_index_map.get(&key).unwrap_or(&0);
                            debug_assert!((1 << bits_per_entry) > *key_index);

                            current_word |= (*key_index as u32)
                                << (bits_per_entry as u32 * current_index_in_word);
                            current_index_in_word += 1;

                            if current_index_in_word == biomes_per_word as u32 {
                                packed_data.push(current_word);
                                current_word = 0;
                                current_index_in_word = 0;
                            }
                        }
                    }
                }

                // Push any remaining bits if the volume isn't a multiple of biomes_per_word
                if current_index_in_word > 0 {
                    packed_data.push(current_word);
                }

                BeNetworkSerialization {
                    bits_per_entry,
                    palette: NetworkPalette::Indirect(
                        live_palette
                            .iter()
                            .map(|&id| {
                                pumpkin_data::biome::Biome::from_id(id)
                                    .map_or(1, |b| b.be_network_id)
                            })
                            .collect::<Vec<_>>()
                            .into_boxed_slice(),
                    ),
                    packed_data: packed_data.into_boxed_slice(),
                }
            }
        }
    }

    #[must_use]
    pub fn from_disk_nbt(nbt: ChunkSectionBiomes) -> Self {
        let palette = nbt.palette;

        Self::from_palette_and_packed_data(
            &palette,
            nbt.data.as_ref().unwrap_or(&Box::default()),
            BIOME_DISK_MIN_BITS,
        )
    }

    #[must_use]
    pub fn to_disk_nbt(&self) -> ChunkSectionBiomes {
        #[expect(clippy::unnecessary_min_or_max)]
        let bits_per_entry = self.bits_per_entry().max(BIOME_DISK_MIN_BITS);
        let (palette, packed_data) = self.to_palette_and_packed_data(bits_per_entry);
        ChunkSectionBiomes {
            data: if packed_data.is_empty() {
                None
            } else {
                Some(packed_data)
            },
            palette,
        }
    }
}

impl BlockPalette {
    /// Builds Bedrock's secondary water storage for blocks whose Java state also contains water.
    ///
    /// Bedrock expects mixed secondary storages to use a one-bit, air-first palette. The first
    /// entry is the default for every position not occupied by water.
    #[must_use]
    pub fn convert_be_water_network(&self) -> Option<BeNetworkSerialization<u32>> {
        let air = pumpkin_data::Block::AIR.default_state.id;
        let water = pumpkin_data::Block::WATER.default_state.id;
        match self {
            Self::Homogeneous(id) => {
                (bedrock_water_state(*id) != air).then_some(BeNetworkSerialization {
                    bits_per_entry: 0,
                    palette: NetworkPalette::Single(BlockState::to_be_network_id(water)),
                    packed_data: Box::new([]),
                })
            }
            Self::Heterogeneous(data) => {
                let has_water = data
                    .palette
                    .iter()
                    .zip(&data.counts)
                    .any(|(&id, &count)| count > 0 && bedrock_water_state(id) != air);
                if !has_water {
                    return None;
                }

                let mut packed_data = vec![0u32; Self::VOLUME / u32::BITS as usize];
                let mut output_index = 0;
                for x in 0..Self::SIZE {
                    for y in 0..Self::SIZE {
                        for z in 0..Self::SIZE {
                            if bedrock_water_state(data.get(x, z, y)) != air {
                                packed_data[output_index / u32::BITS as usize] |=
                                    1 << (output_index % u32::BITS as usize);
                            }
                            output_index += 1;
                        }
                    }
                }

                Some(BeNetworkSerialization {
                    bits_per_entry: 1,
                    palette: NetworkPalette::Indirect(Box::new([
                        BlockState::to_be_network_id(air),
                        BlockState::to_be_network_id(water),
                    ])),
                    packed_data: packed_data.into_boxed_slice(),
                })
            }
        }
    }

    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn convert_network(&self) -> NetworkSerialization<u16> {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::BlockPaletteConvertNetwork);
        pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::PaletteConvertNetwork);
        match self {
            Self::Homogeneous(registry_id) => NetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(registry_id.as_u16()),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.live_entries as usize);
                if raw_bits_per_entry > BLOCK_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = BLOCK_NETWORK_MAX_BITS;
                    let values_per_i64 = (64 / bits_per_entry) as usize;
                    let mut packed_data = Vec::with_capacity(Self::VOLUME.div_ceil(values_per_i64));
                    match &data.storage {
                        PaletteStorage::Dense(cube) => {
                            for chunk in cube.as_flattened().as_flattened().chunks(values_per_i64) {
                                let mut acc = 0u64;
                                for (i, &val) in chunk.iter().enumerate() {
                                    acc |= u64::from(val.as_u16())
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                packed_data.push(acc as i64);
                            }
                        }
                        PaletteStorage::Indexed(indices) => {
                            for chunk in
                                indices.as_flattened().as_flattened().chunks(values_per_i64)
                            {
                                let mut acc = 0u64;
                                for (i, &idx) in chunk.iter().enumerate() {
                                    acc |= u64::from(data.palette[idx as usize].as_u16())
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                packed_data.push(acc as i64);
                            }
                        }
                    }

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Direct,
                        packed_data: packed_data.into_boxed_slice(),
                    }
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BLOCK_NETWORK_MIN_MAP_BITS);
                    let blocks_per_i64 = (64 / bits_per_entry) as usize;
                    let mut packed_data = Vec::with_capacity(Self::VOLUME.div_ceil(blocks_per_i64));

                    let (live_u16, remap): (Box<[u16]>, Option<[u8; 256]>) =
                        if data.live_entries as usize == data.palette.len() {
                            (data.palette.iter().map(|v| v.as_u16()).collect(), None)
                        } else {
                            let mut live = Vec::with_capacity(data.live_entries as usize);
                            let mut map = [0u8; 256];
                            let mut needs_remap = false;
                            for (old_idx, (&val, &count)) in
                                data.palette.iter().zip(&data.counts).enumerate()
                            {
                                if count > 0 {
                                    let new_idx = live.len();
                                    if old_idx < 256 {
                                        map[old_idx] = new_idx as u8;
                                    }
                                    if old_idx != new_idx {
                                        needs_remap = true;
                                    }
                                    live.push(val.as_u16());
                                }
                            }
                            (live.into_boxed_slice(), needs_remap.then_some(map))
                        };

                    match &data.storage {
                        PaletteStorage::Indexed(indices) => {
                            let flat = indices.as_flattened().as_flattened();
                            if bits_per_entry == 4 && remap.is_none() {
                                let (chunks, _) = flat.as_chunks::<16>();
                                packed_data.extend(chunks.iter().map(|c| pack_4bit_word(c) as i64));
                            } else {
                                pack_indexed_dispatch(
                                    flat,
                                    bits_per_entry,
                                    remap.as_ref(),
                                    |word| {
                                        packed_data.push(word);
                                    },
                                );
                            }
                        }
                        PaletteStorage::Dense(cube) => {
                            let lookup: rustc_hash::FxHashMap<u16, usize> = live_u16
                                .iter()
                                .enumerate()
                                .map(|(idx, &v)| (v, idx))
                                .collect();
                            for chunk in cube.as_flattened().as_flattened().chunks(blocks_per_i64) {
                                let mut acc = 0u64;
                                for (i, &val) in chunk.iter().enumerate() {
                                    let key_index = lookup.get(&val.as_u16()).copied().unwrap_or(0);
                                    acc |= (key_index as u64)
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                packed_data.push(acc as i64);
                            }
                        }
                    }

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Indirect(live_u16),
                        packed_data: packed_data.into_boxed_slice(),
                    }
                }
            }
        }
    }

    /// Streams this block palette directly into a Java network chunk buffer with zero heap
    /// allocations. Returns the number of packed `i64` words written.
    #[expect(clippy::too_many_lines)]
    pub fn write_java_network(&self, out: &mut Vec<u8>, write_data_len: bool) -> i32 {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::BlockPaletteConvertNetwork);
        pumpkin_profiler::profile_count!(pumpkin_profiler::CounterId::PaletteConvertNetwork);
        match self {
            Self::Homogeneous(registry_id) => {
                out.push(0);
                write_var_u32(out, u32::from(registry_id.as_u16()));
                if write_data_len {
                    out.push(0);
                }
                0
            }
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.live_entries as usize);
                if raw_bits_per_entry > BLOCK_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = BLOCK_NETWORK_MAX_BITS;
                    let values_per_i64 = (64 / bits_per_entry) as usize;
                    let word_count = Self::VOLUME.div_ceil(values_per_i64);
                    out.push(bits_per_entry);
                    if write_data_len {
                        write_var_u32(out, word_count as u32);
                    }
                    out.reserve(word_count * 8);
                    match &data.storage {
                        PaletteStorage::Dense(cube) => {
                            for chunk in cube.as_flattened().as_flattened().chunks(values_per_i64) {
                                let mut acc = 0u64;
                                for (i, &val) in chunk.iter().enumerate() {
                                    acc |= u64::from(val.as_u16())
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                        PaletteStorage::Indexed(indices) => {
                            for chunk in
                                indices.as_flattened().as_flattened().chunks(values_per_i64)
                            {
                                let mut acc = 0u64;
                                for (i, &idx) in chunk.iter().enumerate() {
                                    acc |= u64::from(data.palette[idx as usize].as_u16())
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                    }
                    word_count as i32
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BLOCK_NETWORK_MIN_MAP_BITS);
                    let blocks_per_i64 = (64 / bits_per_entry) as usize;
                    let word_count = Self::VOLUME.div_ceil(blocks_per_i64);
                    out.push(bits_per_entry);
                    write_var_u32(out, u32::from(data.live_entries));

                    let remap: Option<[u8; 256]> =
                        if data.live_entries as usize == data.palette.len() {
                            for &val in &data.palette {
                                write_var_u32(out, u32::from(val.as_u16()));
                            }
                            None
                        } else {
                            let mut map = [0u8; 256];
                            let mut compact_idx = 0usize;
                            let mut needs_remap = false;
                            for (old_idx, (&val, &count)) in
                                data.palette.iter().zip(&data.counts).enumerate()
                            {
                                if count > 0 {
                                    if old_idx < 256 {
                                        map[old_idx] = compact_idx as u8;
                                    }
                                    if old_idx != compact_idx {
                                        needs_remap = true;
                                    }
                                    write_var_u32(out, u32::from(val.as_u16()));
                                    compact_idx += 1;
                                }
                            }
                            needs_remap.then_some(map)
                        };

                    if write_data_len {
                        write_var_u32(out, word_count as u32);
                    }
                    out.reserve(word_count * 8);
                    match &data.storage {
                        PaletteStorage::Indexed(indices) => {
                            let flat = indices.as_flattened().as_flattened();
                            pack_indexed_dispatch(flat, bits_per_entry, remap.as_ref(), |word| {
                                out.extend_from_slice(&word.to_be_bytes());
                            });
                        }
                        PaletteStorage::Dense(cube) => {
                            let mut lookup = rustc_hash::FxHashMap::default();
                            let mut compact_idx = 0usize;
                            for (&val, &count) in data.palette.iter().zip(&data.counts) {
                                if count > 0 {
                                    lookup.insert(val, compact_idx);
                                    compact_idx += 1;
                                }
                            }
                            for chunk in cube.as_flattened().as_flattened().chunks(blocks_per_i64) {
                                let mut acc = 0u64;
                                for (i, &val) in chunk.iter().enumerate() {
                                    let key_index = lookup.get(&val).copied().unwrap_or(0);
                                    acc |= (key_index as u64)
                                        << (u64::from(bits_per_entry) * i as u64);
                                }
                                out.extend_from_slice(&acc.to_be_bytes());
                            }
                        }
                    }
                    word_count as i32
                }
            }
        }
    }

    /// Streams this block palette directly into an Anvil NBT `block_states` compound body
    /// (`palette` list + optional `data` long array) with zero intermediate allocations.
    #[expect(clippy::too_many_lines)]
    pub(crate) fn write_anvil_nbt(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;
        use pumpkin_data::Block;

        let write_state_compound = |out: &mut Vec<u8>, id: BlockStateId| {
            let block = Block::from_state_id(id);
            // TAG_String (0x08) "Name"
            out.put_u8(0x08);
            out.put_u16(4);
            out.extend_from_slice(b"Name");
            if block.name.starts_with("minecraft:") {
                out.put_u16(block.name.len() as u16);
            } else {
                out.put_u16((10 + block.name.len()) as u16);
                out.extend_from_slice(b"minecraft:");
            }
            out.extend_from_slice(block.name.as_bytes());

            if !block.property_slots.is_empty() {
                // TAG_Compound (0x0A) "Properties"
                out.put_u8(0x0A);
                out.put_u16(10);
                out.extend_from_slice(b"Properties");
                for p in block.property_values(id) {
                    let k = p.key_str();
                    let v = p.value_str();
                    out.put_u8(0x08);
                    out.put_u16(k.len() as u16);
                    out.extend_from_slice(k.as_bytes());
                    out.put_u16(v.len() as u16);
                    out.extend_from_slice(v.as_bytes());
                }
                out.put_u8(0x00); // TAG_End Properties
            }
            out.put_u8(0x00); // TAG_End palette entry
        };

        // TAG_List (0x09) "palette" of TAG_Compound (0x0A)
        out.put_u8(0x09);
        out.put_u16(7);
        out.extend_from_slice(b"palette");
        out.put_u8(0x0A);

        match self {
            Self::Homogeneous(id) => {
                out.put_i32(1);
                write_state_compound(out, *id);
            }
            Self::Heterogeneous(data) => {
                let live_len = data.live_entries as usize;
                out.put_i32(live_len as i32);

                let remap: Option<[u8; 256]> = if live_len == data.palette.len() {
                    for &id in &data.palette {
                        write_state_compound(out, id);
                    }
                    None
                } else {
                    let mut map = [0u8; 256];
                    let mut compact_idx = 0usize;
                    let mut needs_remap = false;
                    for (old_idx, (&id, &count)) in
                        data.palette.iter().zip(&data.counts).enumerate()
                    {
                        if count > 0 {
                            if old_idx < 256 {
                                map[old_idx] = compact_idx as u8;
                            }
                            if old_idx != compact_idx {
                                needs_remap = true;
                            }
                            write_state_compound(out, id);
                            compact_idx += 1;
                        }
                    }
                    needs_remap.then_some(map)
                };

                let bits_per_entry = encompassing_bits(live_len).max(BLOCK_DISK_MIN_BITS);
                let blocks_per_i64 = (64 / bits_per_entry) as usize;
                let word_count = Self::VOLUME.div_ceil(blocks_per_i64);

                // TAG_LongArray (0x0C) "data"
                out.put_u8(0x0C);
                out.put_u16(4);
                out.extend_from_slice(b"data");
                out.put_i32(word_count as i32);
                out.reserve(word_count * 8);

                match &data.storage {
                    PaletteStorage::Indexed(indices) => {
                        let flat = indices.as_flattened().as_flattened();
                        pack_indexed_dispatch(flat, bits_per_entry, remap.as_ref(), |word| {
                            out.extend_from_slice(&word.to_be_bytes());
                        });
                    }
                    PaletteStorage::Dense(cube) => {
                        let mut lookup = rustc_hash::FxHashMap::default();
                        let mut compact_idx = 0usize;
                        for (&val, &count) in data.palette.iter().zip(&data.counts) {
                            if count > 0 {
                                lookup.insert(val, compact_idx);
                                compact_idx += 1;
                            }
                        }
                        for chunk in cube.as_flattened().as_flattened().chunks(blocks_per_i64) {
                            let mut acc = 0u64;
                            for (i, &val) in chunk.iter().enumerate() {
                                let key_index = lookup.get(&val).copied().unwrap_or(0);
                                acc |= (key_index as u64) << (u64::from(bits_per_entry) * i as u64);
                            }
                            out.extend_from_slice(&acc.to_be_bytes());
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn pump_binary_size(&self) -> usize {
        match self {
            Self::Homogeneous(_) => 3,
            Self::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Indexed(_) => 3 + data.live_entries as usize * 4 + Self::VOLUME,
                PaletteStorage::Dense(_) => 1 + Self::VOLUME * 2,
            },
        }
    }

    #[must_use]
    pub fn convert_be_network(&self) -> BeNetworkSerialization<u32> {
        match self {
            Self::Homogeneous(registry_id) => BeNetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(BlockState::to_be_network_id(*registry_id)),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let (live_palette, _) = data.compact_live_palette();
                let bits_per_entry = bedrock_palette_bits(live_palette.len());

                let key_to_index_map: HashMap<_, usize> = live_palette
                    .iter()
                    .enumerate()
                    .map(|(index, key)| (*key, index))
                    .collect();

                let blocks_per_word = 32 / bits_per_entry;
                let expected_word_count = Self::VOLUME.div_ceil(blocks_per_word as usize);
                let mut packed_data = Vec::with_capacity(expected_word_count);

                let mut current_word: u32 = 0;
                let mut current_index_in_word = 0;

                for x in 0..16 {
                    for y in 0..16 {
                        for z in 0..16 {
                            // Java has it in y, z, x order, so we need to convert it back to x, y, z
                            // Please test your code on bedrock before merging
                            let key = data.get(x, z, y);
                            let key_index = key_to_index_map.get(&key).unwrap_or(&0);
                            debug_assert!((1 << bits_per_entry) > *key_index);

                            current_word |= (*key_index as u32)
                                << (bits_per_entry as u32 * current_index_in_word);
                            current_index_in_word += 1;

                            if current_index_in_word == blocks_per_word as u32 {
                                packed_data.push(current_word);
                                current_word = 0;
                                current_index_in_word = 0;
                            }
                        }
                    }
                }

                // Push any remaining bits if the volume isn't a multiple of blocks_per_word
                if current_index_in_word > 0 {
                    packed_data.push(current_word);
                }

                BeNetworkSerialization {
                    bits_per_entry,
                    palette: NetworkPalette::Indirect(
                        live_palette
                            .iter()
                            .map(|&id| BlockState::to_be_network_id(id))
                            .collect(),
                    ),
                    packed_data: packed_data.into_boxed_slice(),
                }
            }
        }
    }

    /// Check if the entire chunk is filled with only air
    #[must_use]
    pub fn has_only_air(&self) -> bool {
        match self {
            Self::Homogeneous(id) => is_air(*id),
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(&data.counts)
                .all(|(&id, &count)| count == 0 || is_air(id)),
        }
    }

    #[must_use]
    pub fn random_ticking_counts(&self) -> (u16, u16) {
        match self {
            Self::Homogeneous(registry_id) => {
                let block_count = if has_random_ticks(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                };
                let fluid_count = if has_random_ticking_fluid(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                };
                (block_count, fluid_count)
            }
            Self::Heterogeneous(data) => data.palette.iter().zip(data.counts.iter()).fold(
                (0, 0),
                |(block_count, fluid_count), (registry_id, count)| {
                    let block_count = if has_random_ticks(*registry_id) {
                        block_count.saturating_add(*count)
                    } else {
                        block_count
                    };
                    let fluid_count = if has_random_ticking_fluid(*registry_id) {
                        fluid_count.saturating_add(*count)
                    } else {
                        fluid_count
                    };
                    (block_count, fluid_count)
                },
            ),
        }
    }

    #[must_use]
    pub fn non_air_block_count(&self) -> u16 {
        match self {
            Self::Homogeneous(registry_id) => {
                if is_air(*registry_id) {
                    0
                } else {
                    Self::VOLUME as u16
                }
            }
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(data.counts.iter())
                .filter_map(|(registry_id, count)| (!is_air(*registry_id)).then_some(*count))
                .sum(),
        }
    }

    #[must_use]
    pub fn liquid_block_count(&self) -> u16 {
        match self {
            Self::Homogeneous(registry_id) => {
                if is_liquid(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                }
            }
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(data.counts.iter())
                .filter_map(|(registry_id, count)| is_liquid(*registry_id).then_some(*count))
                .sum(),
        }
    }

    #[must_use]
    pub fn from_disk_nbt(nbt: ChunkSectionBlockStates) -> Self {
        let palette = nbt.palette;

        Self::from_palette_and_packed_data(
            &palette,
            nbt.data.as_ref().unwrap_or(&Box::default()),
            BLOCK_DISK_MIN_BITS,
        )
    }

    #[must_use]
    pub fn to_disk_nbt(&self) -> ChunkSectionBlockStates {
        let bits_per_entry = self.bits_per_entry().max(BLOCK_DISK_MIN_BITS);
        let (palette, packed_data) = self.to_palette_and_packed_data(bits_per_entry);
        ChunkSectionBlockStates {
            data: if packed_data.is_empty() {
                None
            } else {
                Some(packed_data)
            },
            palette,
        }
    }

    pub(crate) fn write_pump_binary(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;

        match self {
            Self::Homogeneous(id) => {
                out.put_u8(0);
                out.put_u16(id.as_u16());
            }
            Self::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Indexed(indices) => {
                    out.put_u8(1);
                    if data.live_entries as usize == data.palette.len() {
                        out.put_u16(data.palette.len() as u16);
                        for (&id, &count) in data.palette.iter().zip(&data.counts) {
                            out.put_u16(id.as_u16());
                            out.put_u16(count);
                        }
                        out.extend_from_slice(indices.as_flattened().as_flattened());
                    } else {
                        out.put_u16(data.live_entries);
                        let mut remap = [0u8; 256];
                        let mut compact_idx = 0u8;
                        for (old_idx, (&id, &count)) in
                            data.palette.iter().zip(&data.counts).enumerate()
                        {
                            if count > 0 {
                                remap[old_idx] = compact_idx;
                                compact_idx += 1;
                                out.put_u16(id.as_u16());
                                out.put_u16(count);
                            }
                        }
                        out.reserve(Self::VOLUME);
                        for &idx in indices.as_flattened().as_flattened() {
                            out.push(remap[idx as usize]);
                        }
                    }
                }
                PaletteStorage::Dense(cube) => {
                    out.put_u8(2);
                    out.reserve(Self::VOLUME * 2);
                    for &id in cube.as_flattened().as_flattened() {
                        out.put_u16(id.as_u16());
                    }
                }
            },
        }
    }

    pub(crate) fn read_pump_binary(buf: &mut &[u8]) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;

        if !buf.has_remaining() {
            return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block palette mode".into(),
            ));
        }
        match buf.get_u8() {
            0 => {
                if buf.remaining() < 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading homogeneous block palette".into(),
                    ));
                }
                Ok(Self::Homogeneous(BlockStateId::new_or_air(buf.get_u16())))
            }
            1 => {
                if buf.remaining() < 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading indexed block palette length".into(),
                    ));
                }
                let palette_len = buf.get_u16() as usize;
                if !(1..=256).contains(&palette_len)
                    || buf.remaining() < palette_len * 4 + Self::VOLUME
                {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Invalid indexed block palette length".into(),
                    ));
                }
                let mut palette = Vec::with_capacity(palette_len);
                for _ in 0..palette_len {
                    palette.push(BlockStateId::new_or_air(buf.get_u16()));
                    buf.advance(2);
                }
                if palette_len == 1 {
                    buf.advance(Self::VOLUME);
                    return Ok(Self::Homogeneous(palette[0]));
                }
                let mut indices = alloc_zeroed_cube::<{ Self::SIZE }>();
                let flat = indices.as_flattened_mut().as_flattened_mut();
                flat.copy_from_slice(&buf[..Self::VOLUME]);
                buf.advance(Self::VOLUME);

                let mut counts = vec![0; palette_len];
                for idx in flat.iter_mut() {
                    if *idx as usize >= palette_len {
                        *idx = 0;
                    }
                    counts[*idx as usize] += 1;
                }
                let live_entries = counts.iter().filter(|&&c| c > 0).count() as u16;
                if live_entries == 1
                    && let Some((idx, _)) = counts.iter().enumerate().find(|(_, c)| **c > 0)
                {
                    return Ok(Self::Homogeneous(palette[idx]));
                }
                Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Indexed(indices),
                    palette,
                    counts,
                    live_entries,
                })))
            }
            2 => {
                if buf.remaining() < Self::VOLUME * 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading dense block palette".into(),
                    ));
                }
                let mut cube =
                    Box::new([[[BlockStateId::AIR; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                for slot in cube.as_flattened_mut().as_flattened_mut() {
                    *slot = BlockStateId::new_or_air(buf.get_u16());
                }
                Ok(Self::from_cube(cube))
            }
            mode => Err(super::ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unknown block palette mode {mode}"
            ))),
        }
    }
}

impl BiomePalette {
    pub(crate) fn write_pump_binary(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;

        match self {
            Self::Homogeneous(id) => {
                out.put_u8(0);
                out.put_u8(*id);
            }
            Self::Heterogeneous(data) => {
                out.put_u8(1);
                out.put_u8(data.live_entries as u8);
                for (&id, &count) in data.palette.iter().zip(&data.counts) {
                    if count > 0 {
                        out.put_u8(id);
                        out.put_u16(count);
                    }
                }
                match &data.storage {
                    PaletteStorage::Dense(cube) => {
                        out.extend_from_slice(cube.as_flattened().as_flattened());
                    }
                    PaletteStorage::Indexed(indices) => {
                        for &idx in indices.as_flattened().as_flattened() {
                            out.put_u8(data.palette.get(idx as usize).copied().unwrap_or(0));
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn read_pump_binary(buf: &mut &[u8]) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;

        if !buf.has_remaining() {
            return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading biome palette mode".into(),
            ));
        }
        match buf.get_u8() {
            0 => {
                if !buf.has_remaining() {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading homogeneous biome palette".into(),
                    ));
                }
                Ok(Self::Homogeneous(buf.get_u8()))
            }
            1 => {
                if !buf.has_remaining() {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading heterogeneous biome palette length".into(),
                    ));
                }
                let palette_len = buf.get_u8() as usize;
                if !(1..=Self::VOLUME).contains(&palette_len)
                    || buf.remaining() < palette_len * 3 + Self::VOLUME
                {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Invalid heterogeneous biome palette length".into(),
                    ));
                }
                let mut palette = Vec::with_capacity(palette_len);
                let mut counts = Vec::with_capacity(palette_len);
                let mut count_sum = 0u32;
                for _ in 0..palette_len {
                    palette.push(buf.get_u8());
                    let c = buf.get_u16();
                    counts.push(c);
                    count_sum += u32::from(c);
                }
                let mut cube = Box::new([[[0u8; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                cube.as_flattened_mut()
                    .as_flattened_mut()
                    .copy_from_slice(&buf[..Self::VOLUME]);
                buf.advance(Self::VOLUME);
                if palette_len == 1 {
                    return Ok(Self::Homogeneous(palette[0]));
                }
                if count_sum != Self::VOLUME as u32 {
                    return Ok(Self::from_cube(cube));
                }
                let live_entries = counts.iter().filter(|&&c| c > 0).count() as u16;
                if live_entries == 1
                    && let Some((idx, _)) = counts.iter().enumerate().find(|(_, c)| **c > 0)
                {
                    return Ok(Self::Homogeneous(palette[idx]));
                }
                Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Dense(cube),
                    palette,
                    counts,
                    live_entries,
                })))
            }
            mode => Err(super::ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unknown biome palette mode {mode}"
            ))),
        }
    }
}

/// Represents the different types of data encoding used in Minecraft's bit-packed chunk sections.
///
/// Minecraft uses a "Palette" system to compress chunk data. Instead of sending a full
/// 15-bit `BlockState` ID for every block, it sends a smaller index (e.g., 4 bits) that
/// points to a value in these palettes.
pub enum NetworkPalette<V> {
    /// **Single Value Palette (Bits per entry: 0)**
    ///
    /// Used when an entire chunk section (16x16x16) consists of only one type of block or biome.
    /// No data array follows this palette in the network buffer.
    Single(V),
    /// **Indirect Palette (Bits per entry: 1-8 for blocks, 1-3 for biomes)**
    ///
    /// A list of unique values present in the section. The data array contains indices
    /// pointing into this list.
    Indirect(Box<[V]>),
    /// **Direct Palette (Bits per entry: 15+ for blocks, 6+ for biomes)**
    ///
    /// Used when the section is too complex for a small palette. The data array
    /// contains global Registry IDs directly. No palette list is sent.
    Direct,
}

pub struct NetworkSerialization<V> {
    pub bits_per_entry: u8,
    pub palette: NetworkPalette<V>,
    pub packed_data: Box<[i64]>,
}

pub struct BeNetworkSerialization<V> {
    pub bits_per_entry: u8,
    pub palette: NetworkPalette<V>,
    pub packed_data: Box<[u32]>,
}

// According to the wiki, palette serialization for disk and network is different. Disk
// serialization always uses a palette if greater than one entry. Network serialization packs ids
// directly instead of using a palette above a certain bits-per-entry

// TODO: Do our own testing; do we really need to handle network and disk serialization differently?
pub type BlockPalette = PalettedContainer<BlockStateId, 16>;
const BLOCK_DISK_MIN_BITS: u8 = 4;
const BLOCK_NETWORK_MIN_MAP_BITS: u8 = 4;
const BLOCK_NETWORK_MAX_MAP_BITS: u8 = 8;
pub(crate) const BLOCK_NETWORK_MAX_BITS: u8 = 16;

pub type BiomePalette = PalettedContainer<u8, 4>;
const BIOME_DISK_MIN_BITS: u8 = 0;
const BIOME_NETWORK_MIN_MAP_BITS: u8 = 1;
const BIOME_NETWORK_MAX_MAP_BITS: u8 = 3;
pub(crate) const BIOME_NETWORK_MAX_BITS: u8 = 7;

#[cfg(test)]
mod tests {
    use super::{BlockPalette, NetworkPalette, PalettedContainer};
    use pumpkin_data::{Block, BlockStateId};

    #[test]
    fn matching_visits_distinct_values_after_mutations() {
        let mut palette = BlockPalette::default();
        let plate = Block::STONE_PRESSURE_PLATE.default_state.id;
        assert!(!palette.contains_matching(|state| state == plate));
        palette.set(1, 2, 3, plate);
        assert!(palette.contains_matching(|state| state == plate));
        let mut visited = Vec::new();
        assert!(!palette.contains_matching(|state| {
            visited.push(state);
            false
        }));
        assert_eq!(visited.len(), 2);
        palette.set(1, 2, 3, Block::AIR.default_state.id);
        assert!(!palette.contains_matching(|state| state == plate));
    }

    #[test]
    fn matching_ignores_unused_entries_in_packed_palettes() {
        let indexed =
            PalettedContainer::<u16, 2>::from_palette_and_packed_data(&[10, 20, 30], &[2], 2);
        assert!(indexed.contains_matching(|value| value == 10));
        assert!(indexed.contains_matching(|value| value == 30));
        assert!(!indexed.contains_matching(|value| value == 20));

        let dense =
            PalettedContainer::<u8, 2>::from_palette_and_packed_data(&[10, 20, 30], &[2], 2);
        assert!(dense.contains_matching(|value| value == 10));
        assert!(dense.contains_matching(|value| value == 30));
        assert!(!dense.contains_matching(|value| value == 20));
    }

    #[test]
    fn matching_includes_fallback_for_invalid_packed_indices() {
        let palette =
            PalettedContainer::<u16, 2>::from_palette_and_packed_data(&[10, 20, 30], &[0xffff], 2);
        assert!(palette.iter().all(|value| value == 10));
        assert!(palette.contains_matching(|value| value == 10));
        assert!(!palette.contains_matching(|value| value == 20 || value == 30));
    }

    #[test]
    fn matching_uses_stored_indices_when_binary_counts_are_incorrect()
    -> Result<(), Box<dyn std::error::Error>> {
        use bytes::BufMut;

        let plate = Block::STONE_PRESSURE_PLATE.default_state.id;
        let air = Block::AIR.default_state.id;
        let mut encoded = vec![1, 0, 2];
        encoded.put_u16(plate.as_u16());
        encoded.put_u16(0);
        encoded.put_u16(air.as_u16());
        encoded.put_u16(BlockPalette::VOLUME as u16);
        encoded.resize(encoded.len() + BlockPalette::VOLUME, 0);
        let palette = BlockPalette::read_pump_binary(&mut encoded.as_slice())?;
        assert!(palette.iter().all(|value| value == plate));
        assert!(palette.contains_matching(|value| value == plate));
        assert!(!palette.contains_matching(|value| value == air));
        Ok(())
    }

    fn network_palette_values(palette: NetworkPalette<u16>) -> Option<Box<[u16]>> {
        match palette {
            NetworkPalette::Single(value) => Some(Box::new([value])),
            NetworkPalette::Indirect(values) => Some(values),
            NetworkPalette::Direct => None,
        }
    }

    fn assert_bulk_matches_mutations(value_at: impl Fn(usize, usize, usize) -> BlockStateId) {
        let mut mutated = BlockPalette::default();
        for y in 0..BlockPalette::SIZE {
            for z in 0..BlockPalette::SIZE {
                for x in 0..BlockPalette::SIZE {
                    mutated.set(x, y, z, value_at(x, y, z));
                }
            }
        }
        let bulk = BlockPalette::from_fn(value_at);

        assert_eq!(
            mutated.iter().collect::<Vec<_>>(),
            bulk.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            mutated.random_ticking_counts(),
            bulk.random_ticking_counts()
        );
        assert_eq!(mutated.non_air_block_count(), bulk.non_air_block_count());
        assert_eq!(mutated.liquid_block_count(), bulk.liquid_block_count());

        let mutated_network = mutated.convert_network();
        let bulk_network = bulk.convert_network();
        assert_eq!(mutated_network.bits_per_entry, bulk_network.bits_per_entry);
        assert_eq!(mutated_network.packed_data, bulk_network.packed_data);
        assert_eq!(
            network_palette_values(mutated_network.palette),
            network_palette_values(bulk_network.palette)
        );
    }

    #[test]
    fn bulk_palette_matches_individual_mutations() {
        let states = [
            Block::AIR.default_state.id,
            Block::STONE.default_state.id,
            Block::WATER.default_state.id,
            Block::LAVA.default_state.id,
        ];
        assert_bulk_matches_mutations(|x, y, z| states[(x + y + z) % states.len()]);
    }

    #[test]
    fn bulk_palette_handles_homogeneous_sections() {
        assert_bulk_matches_mutations(|_, _, _| Block::STONE.default_state.id);
    }

    #[test]
    fn bulk_palette_handles_direct_network_palettes() {
        assert_bulk_matches_mutations(|x, y, z| {
            BlockStateId::new_or_air(((y * 256 + z * 16 + x) % 300) as u16)
        });
    }

    #[test]
    fn bedrock_palette_uses_supported_bit_widths() {
        let palette = BlockPalette::from_fn(|x, y, z| {
            BlockStateId::new(((y * 256 + z * 16 + x) % 65) as u16).unwrap()
        });
        let network = palette.convert_be_network();

        assert_eq!(network.bits_per_entry, 8);
        assert_eq!(network.packed_data.len(), 1024);
        assert!(matches!(network.palette, NetworkPalette::Indirect(values) if values.len() == 65));
    }

    #[test]
    fn bedrock_water_palette_uses_bedrock_block_order() {
        let mut palette = BlockPalette::default();
        palette.set(1, 2, 3, Block::SEAGRASS.default_state.id);

        let network = palette.convert_be_water_network().unwrap();
        let (x, y, z) = (1, 2, 3);
        let bedrock_index = x * 256 + z * 16 + y;

        assert_eq!(network.bits_per_entry, 1);
        assert_eq!(
            network.packed_data[bedrock_index / 32],
            1 << (bedrock_index % 32)
        );
        assert_eq!(
            network
                .packed_data
                .iter()
                .filter(|&&word| word != 0)
                .count(),
            1
        );
    }

    #[test]
    fn lazy_tombstones_recycle_and_compact_on_network_and_pump() {
        let air = Block::AIR.default_state.id;
        let stone = Block::STONE.default_state.id;
        let dirt = Block::DIRT.default_state.id;
        let gold = Block::GOLD_BLOCK.default_state.id;
        let diamond = Block::DIAMOND_BLOCK.default_state.id;

        let mut pal = BlockPalette::Homogeneous(air);
        assert_eq!(pal.set(0, 0, 0, stone), air);
        assert_eq!(pal.set(1, 0, 0, dirt), air);
        assert_eq!(pal.set(2, 0, 0, gold), air);

        // Leave a tombstone by removing the sole gold block and replacing with stone.
        assert_eq!(pal.set(2, 0, 0, stone), gold);
        assert!(!pal.contains_matching(|s| s == gold));
        assert!(!pal.has_only_air());
        assert_eq!(pal.non_air_block_count(), 3);

        // Tombstone must not leak into convert_network or write_java_network.
        let net = pal.convert_network();
        match &net.palette {
            NetworkPalette::Indirect(vals) => {
                assert_eq!(vals.len(), 3);
                assert!(!vals.contains(&gold.as_u16()));
            }
            _ => panic!("expected indirect palette"),
        }

        let mut streamed = Vec::new();
        let word_count = pal.write_java_network(&mut streamed, true);
        assert_eq!(word_count as usize, net.packed_data.len());
        let mut expected_bytes = Vec::new();
        expected_bytes.push(net.bits_per_entry);
        if let NetworkPalette::Indirect(vals) = &net.palette {
            super::write_var_u32(&mut expected_bytes, vals.len() as u32);
            for &v in vals {
                super::write_var_u32(&mut expected_bytes, u32::from(v));
            }
        }
        super::write_var_u32(&mut expected_bytes, net.packed_data.len() as u32);
        for &w in &net.packed_data {
            expected_bytes.extend_from_slice(&w.to_be_bytes());
        }
        assert_eq!(streamed, expected_bytes);

        // Pump binary roundtrip with tombstones active must stay compact and exact.
        let mut pump_buf = Vec::new();
        pal.write_pump_binary(&mut pump_buf);
        assert_eq!(pump_buf.len(), pal.pump_binary_size());
        let reloaded = BlockPalette::read_pump_binary(&mut pump_buf.as_slice()).unwrap();
        assert_eq!(
            pal.iter().collect::<Vec<_>>(),
            reloaded.iter().collect::<Vec<_>>()
        );

        // Inserting diamond recycles the gold tombstone without growing palette.
        assert_eq!(pal.set(3, 0, 0, diamond), air);
        assert_eq!(pal.get(3, 0, 0), diamond);

        // Clearing every non-air block collapses back to Homogeneous(air).
        pal.set(0, 0, 0, air);
        pal.set(1, 0, 0, air);
        pal.set(2, 0, 0, air);
        pal.set(3, 0, 0, air);
        assert_eq!(pal.homogeneous(), Some(air));
        assert!(pal.has_only_air());
    }

    #[test]
    fn be_bytes_unpack_matches_packed_i64_across_bit_widths() {
        for distinct in [2usize, 16, 17, 33, 129, 260] {
            let original = BlockPalette::from_fn(|x, y, z| {
                let idx = (y * 256 + z * 16 + x) % distinct;
                BlockStateId::new_or_air(idx as u16)
            });
            let disk = original.to_disk_nbt();
            let packed_i64 = disk.data.as_deref().unwrap_or(&[]);
            let mut be_bytes = Vec::with_capacity(packed_i64.len() * 8);
            for &w in packed_i64 {
                be_bytes.extend_from_slice(&w.to_be_bytes());
            }
            let from_be = BlockPalette::from_palette_and_packed_be_bytes(
                &disk.palette,
                &be_bytes,
                super::BLOCK_DISK_MIN_BITS,
            );
            assert_eq!(
                original.iter().collect::<Vec<_>>(),
                from_be.iter().collect::<Vec<_>>(),
                "mismatch for distinct={distinct}"
            );
        }
    }
}
