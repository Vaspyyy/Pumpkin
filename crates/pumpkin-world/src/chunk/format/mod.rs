use std::{
    path::PathBuf,
    sync::{
        RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use bytes::{Buf, BufMut, Bytes};
use pumpkin_data::{Block, BlockId, BlockStateId, chunk::ChunkStatus, fluid::Fluid};
use pumpkin_nbt::compound::NbtCompound;
use rustc_hash::FxHashMap;

use crate::{
    chunk::{
        ChunkEntityData, ChunkReadingError, ChunkSerializingError,
        format::anvil::{SingleChunkDataSerializer, WORLD_DATA_VERSION},
        io::{Dirtiable, file_manager::PathFromLevelFolder},
    },
    level::LevelFolder,
    tick::{ScheduledTick, TickPriority, scheduler::ChunkTickScheduler},
};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;

use super::{
    ChunkData, ChunkHeightmaps, ChunkLight, ChunkParsingError, ChunkSections,
    palette::{BiomePalette, BlockPalette},
};
pub mod anvil;
mod anvil_stream;
pub mod linear;
pub mod pump;
mod zstd;

/// Root tags `internal_from_bytes` consumes or `internal_to_bytes` regenerates.
/// Everything else a chunk carries is data this server does not model, and it
/// rides through a load/save cycle untouched rather than being dropped.
pub(crate) const MODELLED_ROOT_TAGS: &[&str] = &[
    "DataVersion",
    "xPos",
    "yPos",
    "zPos",
    "Status",
    "Heightmaps",
    "sections",
    "block_entities",
    "block_ticks",
    "fluid_ticks",
    "isLightOn",
    "InhabitedTime",
    "PumpkinCustomData",
    "BukkitValues",
];

impl SingleChunkDataSerializer for ChunkData {
    #[inline]
    fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::internal_from_bytes(bytes, pos).map_err(ChunkReadingError::ParsingError)
    }

    #[inline]
    fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_bytes())
    }

    #[inline]
    fn to_pump_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_pump_bytes())
    }

    #[inline]
    fn position(&self) -> (i32, i32) {
        (self.x, self.z)
    }
}

impl PathFromLevelFolder for ChunkData {
    #[inline]
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
        folder.region_folder.join(file_name)
    }
}

impl Dirtiable for ChunkData {
    #[inline]
    fn mark_dirty(&self, flag: bool) {
        self.dirty.store(flag, Ordering::Relaxed);
    }

    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
fn extract_u16_array(tag: &pumpkin_nbt::tag::NbtTag) -> Option<Box<[pumpkin_data::BlockStateId]>> {
    use pumpkin_data::BlockStateId;
    match tag {
        pumpkin_nbt::tag::NbtTag::IntArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::ByteArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::LongArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::List(list) => {
            let ids: Box<[BlockStateId]> = list
                .iter()
                .map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Int(x) => BlockStateId::new_or_air(*x as u16),
                    pumpkin_nbt::tag::NbtTag::Short(x) => BlockStateId::new_or_air(*x as u16),
                    pumpkin_nbt::tag::NbtTag::Byte(x) => BlockStateId::new_or_air(*x as u16),
                    pumpkin_nbt::tag::NbtTag::Long(x) => BlockStateId::new_or_air(*x as u16),
                    pumpkin_nbt::tag::NbtTag::String(s) => {
                        let entry =
                            crate::generation::structure::template::PaletteEntry::new(s.to_string());
                        if let Some(state) =
                            crate::generation::structure::template::BlockStateResolver::resolve_simple(
                                &entry,
                            )
                        {
                            return state.id;
                        }
                        BlockStateId::AIR
                    }
                    pumpkin_nbt::tag::NbtTag::Compound(compound) => {
                        if let Ok(entry) =
                            crate::generation::structure::template::PaletteEntry::from_nbt_compound(
                                compound,
                            )
                            && let Some(state) =
                                crate::generation::structure::template::BlockStateResolver::resolve_simple(
                                    &entry,
                                )
                        {
                            return state.id;
                        }
                        BlockStateId::AIR
                    }
                    _ => BlockStateId::AIR,
                })
                .collect();
            Some(ids)
        }
        _ => None,
    }
}

#[cfg(test)]
fn extract_u8_array(tag: &pumpkin_nbt::tag::NbtTag) -> Option<Box<[u8]>> {
    match tag {
        pumpkin_nbt::tag::NbtTag::ByteArray(arr) => Some(arr.iter().map(|&x| x as u8).collect()),
        pumpkin_nbt::tag::NbtTag::IntArray(arr) => Some(arr.iter().map(|&x| x as u8).collect()),
        pumpkin_nbt::tag::NbtTag::List(list) => {
            let bytes: Box<[u8]> = list
                .iter()
                .map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Byte(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::Int(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::Short(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::String(s) => {
                        let name = s.strip_prefix("minecraft:").unwrap_or(s);
                        pumpkin_data::biome::Biome::from_name(name).map_or(0, |b| b.id)
                    }
                    _ => 0,
                })
                .collect();
            Some(bytes)
        }
        _ => None,
    }
}

impl ChunkData {
    pub fn internal_from_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        if chunk_data.starts_with(&pump::PUMP_CHUNK_MAGIC) {
            return Self::internal_from_pump_bytes(chunk_data, position);
        }
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::ChunkIoDeserializeAnvil);
        anvil_stream::read_chunk_anvil_bytes(chunk_data, position)
    }

    pub fn internal_to_bytes(&self) -> Bytes {
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::ChunkIoSerializeAnvil);
        anvil_stream::write_chunk_anvil_bytes(self)
    }

    #[allow(clippy::too_many_lines)]
    pub fn internal_to_pump_bytes(&self) -> Bytes {
        const PUMP_CHUNK_VERSION: u8 = 2;
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::ChunkIoSerializePump);

        let is_light_correct = self.light_populated.load(Ordering::Relaxed);
        let block_entities_nbt = {
            let entities_guard = self
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entities_guard.values().cloned().collect::<Vec<_>>()
        };

        let light_lock = self
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let heightmap_lock = self
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let block_lock = self
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let biome_lock = self
            .section
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let preserved_tags = self
            .preserved_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let expected_hm_longs = ChunkHeightmaps::longs_for_height((self.section.count * 16) as i32);
        let ws = heightmap_lock
            .world_surface
            .as_deref()
            .filter(|a| a.len() == expected_hm_longs);
        let mb = heightmap_lock
            .motion_blocking
            .as_deref()
            .filter(|a| a.len() == expected_hm_longs);
        let mbnl = heightmap_lock
            .motion_blocking_no_leaves
            .as_deref()
            .filter(|a| a.len() == expected_hm_longs);
        let has_custom = !custom_data.is_empty();
        let has_preserved = !preserved_tags.is_empty();

        let mut flags = u8::from(is_light_correct);
        if ws.is_some() {
            flags |= 1 << 1;
        }
        if mb.is_some() {
            flags |= 1 << 2;
        }
        if mbnl.is_some() {
            flags |= 1 << 3;
        }
        if has_custom {
            flags |= 1 << 4;
        }
        // Unmodeled Anvil root tags, so Anvil -> Pump -> Anvil keeps them.
        if has_preserved {
            flags |= 1 << 5;
        }

        let status_u8 = match self.status {
            ChunkStatus::Empty => 0,
            ChunkStatus::StructureStarts => 1,
            ChunkStatus::StructureReferences => 2,
            ChunkStatus::Biomes => 3,
            ChunkStatus::Terrain => 4,
            ChunkStatus::Features => 5,
            ChunkStatus::InitializeLight => 6,
            ChunkStatus::Light => 7,
            ChunkStatus::Spawn => 8,
            ChunkStatus::Full => 9,
        };

        let block_ticks = self.block_ticks.to_vec();
        let fluid_ticks = self.fluid_ticks.to_vec();

        // Pre-compute exact serialized payload length to eliminate repeated Vec reallocations.
        let mut exact_len: usize = 31 + 1 + 2 + 4 + 4 + 4;
        exact_len += [ws, mb, mbnl].into_iter().flatten().count() * expected_hm_longs * 8;
        for i in 0..self.section.count {
            exact_len += block_lock[i].pump_binary_size();
            exact_len += biome_lock[i].pump_binary_size();
            exact_len += 1;
            if light_lock
                .block_light
                .get(i)
                .and_then(LightContainer::as_bytes_if_nonzero)
                .is_some()
            {
                exact_len += LightContainer::ARRAY_SIZE;
            }
            if light_lock
                .sky_light
                .get(i)
                .and_then(LightContainer::as_bytes_if_nonzero)
                .is_some()
            {
                exact_len += LightContainer::ARRAY_SIZE;
            }
        }
        exact_len += block_ticks.len() * 16 + fluid_ticks.len() * 16;

        let mut out = Vec::with_capacity(exact_len);
        out.extend_from_slice(&pump::PUMP_CHUNK_MAGIC);
        out.put_u8(PUMP_CHUNK_VERSION);
        out.put_i32(WORLD_DATA_VERSION);
        out.put_i32(self.x);
        out.put_i32(self.z);
        out.put_i32(self.section.min_y);
        out.put_u8(status_u8);
        out.put_u8(flags);
        out.put_u64(self.inhabited_time.load(Ordering::Relaxed));
        out.put_u8(expected_hm_longs as u8);

        for hm in [ws, mb, mbnl].into_iter().flatten() {
            for &val in hm {
                out.put_i64(val);
            }
        }

        out.put_u16(self.section.count as u16);
        for i in 0..self.section.count {
            block_lock[i].write_pump_binary(&mut out);
            biome_lock[i].write_pump_binary(&mut out);

            let bl = light_lock
                .block_light
                .get(i)
                .and_then(LightContainer::as_bytes_if_nonzero);
            let sl = light_lock
                .sky_light
                .get(i)
                .and_then(LightContainer::as_bytes_if_nonzero);
            let mut light_flags = 0u8;
            if bl.is_some() {
                light_flags |= 1;
            }
            if sl.is_some() {
                light_flags |= 2;
            }
            out.put_u8(light_flags);
            if let Some(data) = bl {
                out.extend_from_slice(data);
            }
            if let Some(data) = sl {
                out.extend_from_slice(data);
            }
        }

        out.put_u32(block_ticks.len() as u32);
        for tick in block_ticks {
            out.put_i32(tick.position.0.x);
            out.put_i32(tick.position.0.y);
            out.put_i32(tick.position.0.z);
            out.put_u8(tick.delay);
            out.put_i8(tick.priority as i32 as i8);
            out.put_u16(tick.value.id.as_u16());
        }

        out.put_u32(fluid_ticks.len() as u32);
        for tick in fluid_ticks {
            out.put_i32(tick.position.0.x);
            out.put_i32(tick.position.0.y);
            out.put_i32(tick.position.0.z);
            out.put_u8(tick.delay);
            out.put_i8(tick.priority as i32 as i8);
            out.put_u16(tick.value.id);
        }

        out.put_u32(block_entities_nbt.len() as u32);
        for entity_comp in block_entities_nbt {
            let bytes = pumpkin_nbt::Nbt::new(String::new(), entity_comp).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        if has_custom {
            let bytes = pumpkin_nbt::Nbt::new(String::new(), custom_data.clone()).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        if has_preserved {
            let bytes =
                pumpkin_nbt::Nbt::new(String::new(), preserved_tags.clone()).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        out.into()
    }

    #[allow(clippy::too_many_lines)]
    pub fn internal_from_pump_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        const HEADER_MIN_LEN: usize = 4 + 1 + 4 + 4 + 4 + 4 + 1 + 1 + 8;
        const MAX_SECTIONS: usize = 256;
        const MAX_TICKS: usize = 65_536;
        const MAX_BLOCK_ENTITIES: usize = 65_536;
        pumpkin_profiler::profile_scope!(pumpkin_profiler::SpanId::ChunkIoDeserializePump);

        if chunk_data.len() < HEADER_MIN_LEN || chunk_data[..4] != pump::PUMP_CHUNK_MAGIC {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid pump chunk header".into(),
            ));
        }

        let mut buf = &chunk_data[4..];
        let version = buf.get_u8();
        if version != 1 && version != 2 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unsupported pump chunk version {version}"
            )));
        }

        let _data_version = buf.get_i32();
        let x_pos = buf.get_i32();
        let z_pos = buf.get_i32();
        if x_pos != position.x || z_pos != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for chunk {},{} but got it for {},{}!",
                position.x, position.y, x_pos, z_pos,
            )));
        }

        let min_y = buf.get_i32();
        let status_u8 = buf.get_u8();
        let flags = buf.get_u8();
        let inhabited_time = buf.get_u64();
        let hm_longs = if version >= 2 {
            if buf.remaining() < 1 {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading heightmap length".into(),
                ));
            }
            usize::from(buf.get_u8())
        } else {
            ChunkHeightmaps::LONGS
        };
        if !ChunkHeightmaps::is_valid_longs(hm_longs) {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Invalid pump heightmap length {hm_longs}"
            )));
        }

        let status = match status_u8 {
            1 => ChunkStatus::StructureStarts,
            2 => ChunkStatus::StructureReferences,
            3 => ChunkStatus::Biomes,
            4 => ChunkStatus::Terrain,
            5 => ChunkStatus::Features,
            6 => ChunkStatus::InitializeLight,
            7 => ChunkStatus::Light,
            8 => ChunkStatus::Spawn,
            9 => ChunkStatus::Full,
            _ => ChunkStatus::Empty,
        };
        let light_correct = (flags & 1) != 0;

        let read_heightmap =
            |buf: &mut &[u8], present: bool| -> Result<Option<Box<[i64]>>, ChunkParsingError> {
                if !present {
                    return Ok(None);
                }
                if buf.remaining() < hm_longs * 8 {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading heightmap".into(),
                    ));
                }
                let mut hm = Vec::with_capacity(hm_longs);
                for _ in 0..hm_longs {
                    hm.push(buf.get_i64());
                }
                Ok(Some(hm.into_boxed_slice()))
            };

        let heightmaps = ChunkHeightmaps {
            world_surface: read_heightmap(&mut buf, (flags & (1 << 1)) != 0)?,
            motion_blocking: read_heightmap(&mut buf, (flags & (1 << 2)) != 0)?,
            motion_blocking_no_leaves: read_heightmap(&mut buf, (flags & (1 << 3)) != 0)?,
        };

        if buf.remaining() < 2 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading section count".into(),
            ));
        }
        let section_count = buf.get_u16() as usize;
        if section_count > MAX_SECTIONS {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Section count {section_count} exceeds maximum {MAX_SECTIONS}"
            )));
        }

        let mut block_palettes = Vec::with_capacity(section_count);
        let mut biome_palettes = Vec::with_capacity(section_count);
        let mut block_lights = Vec::with_capacity(section_count);
        let mut sky_lights = Vec::with_capacity(section_count);

        for _ in 0..section_count {
            block_palettes.push(BlockPalette::read_pump_binary(&mut buf)?);
            biome_palettes.push(BiomePalette::read_pump_binary(&mut buf)?);

            if !buf.has_remaining() {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading section light flags".into(),
                ));
            }
            let light_flags = buf.get_u8();
            let block_light = if (light_flags & 1) != 0 {
                if buf.remaining() < LightContainer::ARRAY_SIZE {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading block light".into(),
                    ));
                }
                let data: Box<[u8]> = buf[..LightContainer::ARRAY_SIZE].into();
                buf.advance(LightContainer::ARRAY_SIZE);
                LightContainer::Full(data)
            } else {
                LightContainer::Empty(0)
            };
            let sky_light = if (light_flags & 2) != 0 {
                if buf.remaining() < LightContainer::ARRAY_SIZE {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading sky light".into(),
                    ));
                }
                let data: Box<[u8]> = buf[..LightContainer::ARRAY_SIZE].into();
                buf.advance(LightContainer::ARRAY_SIZE);
                LightContainer::Full(data)
            } else {
                LightContainer::Empty(0)
            };
            block_lights.push(block_light);
            sky_lights.push(sky_light);
        }

        let (random_tick_sections, randomly_ticking_mask) =
            ChunkSections::build_random_tick_sections_cache(&block_palettes);
        let section = ChunkSections {
            count: block_palettes.len(),
            block_sections: RwLock::new(block_palettes.into_boxed_slice()),
            random_tick_sections: RwLock::new(random_tick_sections),
            randomly_ticking_mask: std::sync::atomic::AtomicU32::new(randomly_ticking_mask),
            biome_sections: RwLock::new(biome_palettes.into_boxed_slice()),
            min_y,
        };
        let light_engine = ChunkLight {
            block_light: block_lights.into_boxed_slice(),
            sky_light: sky_lights.into_boxed_slice(),
        };

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block tick count".into(),
            ));
        }
        let block_tick_count = buf.get_u32() as usize;
        if block_tick_count > MAX_TICKS || buf.remaining() < block_tick_count * 16 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid block tick count".into(),
            ));
        }
        let mut block_ticks = Vec::with_capacity(block_tick_count);
        for _ in 0..block_tick_count {
            let x = buf.get_i32();
            let y = buf.get_i32();
            let z = buf.get_i32();
            let delay = buf.get_u8();
            let priority = i32::from(buf.get_i8());
            let raw_id = buf.get_u16();
            if let Ok(priority) = TickPriority::try_from(priority)
                && let Some(block_id) = BlockId::new(raw_id)
            {
                block_ticks.push(ScheduledTick {
                    delay,
                    priority,
                    position: BlockPos::new(x, y, z),
                    value: Block::from_id(block_id),
                });
            }
        }

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading fluid tick count".into(),
            ));
        }
        let fluid_tick_count = buf.get_u32() as usize;
        if fluid_tick_count > MAX_TICKS || buf.remaining() < fluid_tick_count * 16 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid fluid tick count".into(),
            ));
        }
        let mut fluid_ticks = Vec::with_capacity(fluid_tick_count);
        for _ in 0..fluid_tick_count {
            let x = buf.get_i32();
            let y = buf.get_i32();
            let z = buf.get_i32();
            let delay = buf.get_u8();
            let priority = i32::from(buf.get_i8());
            let raw_id = buf.get_u16();
            if let Ok(priority) = TickPriority::try_from(priority)
                && let Some(fluid) = Fluid::from_id(raw_id)
            {
                fluid_ticks.push(ScheduledTick {
                    delay,
                    priority,
                    position: BlockPos::new(x, y, z),
                    value: fluid,
                });
            }
        }

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block entity count".into(),
            ));
        }
        let be_count = buf.get_u32() as usize;
        if be_count > MAX_BLOCK_ENTITIES {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid block entity count".into(),
            ));
        }
        let mut block_entities = FxHashMap::default();
        for _ in 0..be_count {
            if buf.remaining() < 4 {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading block entity length".into(),
                ));
            }
            let len = buf.get_u32() as usize;
            if buf.remaining() < len {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading block entity payload".into(),
                ));
            }
            let mut cursor = std::io::Cursor::new(&buf[..len]);
            let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
            let nbt = pumpkin_nbt::Nbt::read_unnamed(&mut reader)
                .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?
                .root_tag;
            buf.advance(len);
            if let Some(x) = nbt.get_int("x")
                && let Some(y) = nbt.get_int("y")
                && let Some(z) = nbt.get_int("z")
            {
                block_entities.insert(BlockPos::new(x, y, z), nbt);
            }
        }

        let read_nbt = |buf: &mut &[u8], what: &str| -> Result<NbtCompound, ChunkParsingError> {
            if buf.remaining() < 4 {
                return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                    "Unexpected EOF reading {what} length"
                )));
            }
            let len = buf.get_u32() as usize;
            if buf.remaining() < len {
                return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                    "Unexpected EOF reading {what} payload"
                )));
            }
            let mut cursor = std::io::Cursor::new(&buf[..len]);
            let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
            let nbt = pumpkin_nbt::Nbt::read_unnamed(&mut reader)
                .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?
                .root_tag;
            buf.advance(len);
            Ok(nbt)
        };

        let custom_data = if (flags & (1 << 4)) != 0 {
            read_nbt(&mut buf, "custom data")?
        } else {
            NbtCompound::default()
        };
        let preserved_tags = if (flags & (1 << 5)) != 0 {
            read_nbt(&mut buf, "preserved tags")?
        } else {
            NbtCompound::default()
        };

        Ok(Self {
            section,
            heightmap: std::sync::Mutex::new(heightmaps),
            x: position.x,
            z: position.y,
            dirty: AtomicBool::new(false),
            block_ticks: ChunkTickScheduler::from_iter(block_ticks),
            fluid_ticks: ChunkTickScheduler::from_iter(fluid_ticks),
            pending_block_entities: std::sync::Mutex::new(block_entities),
            light_engine: std::sync::Mutex::new(light_engine),
            light_populated: AtomicBool::new(light_correct),
            status,
            blending_data: None,
            inhabited_time: AtomicU64::new(inhabited_time),
            custom_data: std::sync::Mutex::new(custom_data),
            preserved_tags: std::sync::Mutex::new(preserved_tags),
            structure_spawn_bounds: std::sync::OnceLock::new(),
        })
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: pumpkin_nbt::tag::NbtTag) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                pumpkin_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data.child_tags.insert(
            namespace.into(),
            pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
        );
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<pumpkin_nbt::tag::NbtTag> {
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(pumpkin_nbt::tag::NbtTag::Compound(mut namespace_data)) =
            custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data.child_tags.insert(
                namespace.into(),
                pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
            );
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }
}

impl PathFromLevelFolder for ChunkEntityData {
    #[inline]
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
        folder.entities_folder.join(file_name)
    }
}

impl Dirtiable for ChunkEntityData {
    #[inline]
    fn mark_dirty(&self, flag: bool) {
        self.dirty.store(flag, Ordering::Relaxed);
    }

    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }
}

impl SingleChunkDataSerializer for ChunkEntityData {
    #[inline]
    fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::internal_from_bytes(bytes, pos).map_err(ChunkReadingError::ParsingError)
    }

    #[inline]
    fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_bytes())
    }

    #[inline]
    fn position(&self) -> (i32, i32) {
        (self.x, self.z)
    }
}

impl ChunkEntityData {
    fn internal_from_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        let is_named = chunk_data.len() >= 3
            && chunk_data[0] == 0x0a
            && chunk_data[1] == 0x00
            && chunk_data[2] == 0x00;
        let mut cursor = std::io::Cursor::new(chunk_data);
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(
            pumpkin_nbt::deserializer::NbtStreamReader(&mut cursor),
        );
        let nbt = if is_named {
            pumpkin_nbt::Nbt::read(&mut reader)
        } else {
            pumpkin_nbt::Nbt::read_unnamed(&mut reader)
        }
        .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?;

        let pos_array = match (nbt.get_int("Position-X"), nbt.get_int("Position-Z")) {
            (Some(x), Some(z)) => [x, z],
            _ => {
                if let Some(pumpkin_nbt::tag::NbtTag::IntArray(pos)) = nbt.get("Position") {
                    if pos.len() >= 2 {
                        [pos[0], pos[1]]
                    } else {
                        [0, 0]
                    }
                } else {
                    [0, 0]
                }
            }
        };

        if pos_array[0] != position.x || pos_array[1] != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for entity chunk {},{} but got it for {},{}!",
                position.x, position.y, pos_array[0], pos_array[1],
            )));
        }

        let entities = match nbt.get("Entities") {
            Some(pumpkin_nbt::tag::NbtTag::List(list)) => list
                .iter()
                .filter_map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Compound(c) => Some(c.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };

        Ok(Self {
            x: position.x,
            z: position.y,
            data: std::sync::Mutex::new(entities),
            live: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
        })
    }

    fn internal_to_bytes(&self) -> Bytes {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", WORLD_DATA_VERSION);
        root.put(
            "Position",
            pumpkin_nbt::tag::NbtTag::IntArray(vec![self.x, self.z]),
        );
        let entities_tag: Vec<pumpkin_nbt::tag::NbtTag> = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|c| pumpkin_nbt::tag::NbtTag::Compound(c.clone()))
            .collect();
        root.put_list("Entities", entities_tag);

        let nbt = pumpkin_nbt::Nbt::from(root);
        nbt.write()
    }
}

#[derive(Clone)]
pub struct ChunkSectionBiomes {
    pub(crate) data: Option<Box<[i64]>>,
    pub(crate) palette: Box<[u8]>,
}

#[derive(Clone)]
pub struct ChunkSectionBlockStates {
    pub(crate) data: Option<Box<[i64]>>,
    pub(crate) palette: Box<[BlockStateId]>,
}

#[derive(Debug, Clone)]
pub enum LightContainer {
    Empty(u8),
    Full(Box<[u8]>),
}

impl LightContainer {
    pub const DIM: usize = 16;
    pub const ARRAY_SIZE: usize = Self::DIM * Self::DIM * Self::DIM / 2;

    #[must_use]
    pub fn new_empty(default: u8) -> Self {
        assert!(default <= 15, "Default value must be between 0 and 15");
        Self::Empty(default)
    }

    #[must_use]
    pub fn new(data: Box<[u8]>) -> Self {
        assert!(
            data.len() == Self::ARRAY_SIZE,
            "Data length must be {}",
            Self::ARRAY_SIZE
        );
        Self::Full(data)
    }

    #[must_use]
    pub fn new_filled(default: u8) -> Self {
        assert!(default <= 15, "Default value must be between 0 and 15");
        let value = default << 4 | default;
        Self::Full([value; Self::ARRAY_SIZE].into())
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty(_))
    }

    #[inline]
    const fn index(x: usize, y: usize, z: usize) -> usize {
        y * 16 * 16 + z * 16 + x
    }

    #[inline]
    #[must_use]
    pub fn get(&self, x: usize, y: usize, z: usize) -> u8 {
        match self {
            Self::Full(data) => {
                let index = Self::index(x, y, z);
                (data[index >> 1] >> (4 * (index & 1))) & 0x0F
            }
            Self::Empty(default) => *default,
        }
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, z: usize, value: u8) {
        match self {
            Self::Full(data) => {
                let index = Self::index(x, y, z);
                let shift = 4 * (index & 1);
                let mask = 0x0F << shift;
                data[index >> 1] = (data[index >> 1] & !mask) | (value << shift);
            }
            Self::Empty(default) => {
                if value != *default {
                    *self = Self::new_filled(*default);
                    self.set(x, y, z, value);
                }
            }
        }
    }

    #[inline]
    pub fn set_column_y_range(
        &mut self,
        x: usize,
        z: usize,
        y_start: usize,
        y_end: usize,
        value: u8,
    ) {
        if y_start >= y_end {
            return;
        }
        match self {
            Self::Full(data) => {
                let shift = 4 * (x & 1);
                let mask = 0x0F << shift;
                let val = (value & 0x0F) << shift;
                let mut byte_idx = (y_start * 256 + z * 16 + x) >> 1;
                for _ in y_start..y_end {
                    data[byte_idx] = (data[byte_idx] & !mask) | val;
                    byte_idx += 128;
                }
            }
            Self::Empty(default) => {
                if value != *default {
                    *self = Self::new_filled(*default);
                    self.set_column_y_range(x, z, y_start, y_end, value);
                }
            }
        }
    }

    /// Returns a 2048-byte slice for non-zero sections (`Full`, or a static uniform array
    /// for `Empty(v)` when `v > 0`) without allocating on the heap.
    #[inline]
    #[must_use]
    pub fn as_bytes_if_nonzero(&self) -> Option<&[u8]> {
        static UNIFORM_LIGHT_ARRAYS: [[u8; LightContainer::ARRAY_SIZE]; 16] = {
            let mut table = [[0u8; LightContainer::ARRAY_SIZE]; 16];
            let mut v = 0usize;
            while v < 16 {
                let packed = ((v as u8) << 4) | (v as u8);
                table[v] = [packed; LightContainer::ARRAY_SIZE];
                v += 1;
            }
            table
        };

        match self {
            Self::Full(data) if data.len() == Self::ARRAY_SIZE => Some(data.as_ref()),
            Self::Empty(v) if *v > 0 => Some(&UNIFORM_LIGHT_ARRAYS[(*v & 0x0F) as usize]),
            _ => None,
        }
    }

    #[inline]
    pub fn fill(&mut self, value: u8) {
        *self = Self::Empty(value & 0x0F);
    }

    /// Packs a 16x16x16 section of `u8` light levels (`0..=15`) from a flat `[y][z][x]`
    /// grid with row stride `row_stride` (`z` step) and plane stride `plane_stride` (`y` step),
    /// starting at `base_offset`.
    ///
    /// Uniform sections collapse directly to `Self::Empty(v)` with zero heap allocation,
    /// and heterogeneous sections pack 2 nibbles per byte in place when already `Self::Full`.
    pub fn pack_from_strided_grid(
        &mut self,
        grid: &[u8],
        base_offset: usize,
        row_stride: usize,
        plane_stride: usize,
    ) {
        let first = grid[base_offset];
        let mut uniform = true;
        'check: for ly in 0..Self::DIM {
            let plane = base_offset + ly * plane_stride;
            for lz in 0..Self::DIM {
                let row = plane + lz * row_stride;
                let slice = &grid[row..row + Self::DIM];
                if slice.iter().any(|&v| v != first) {
                    uniform = false;
                    break 'check;
                }
            }
        }
        if uniform {
            *self = Self::Empty(first & 0x0F);
            return;
        }

        let buf = match self {
            Self::Full(data) if data.len() == Self::ARRAY_SIZE => data.as_mut(),
            _ => {
                *self = Self::Full(vec![0u8; Self::ARRAY_SIZE].into_boxed_slice());
                match self {
                    Self::Full(data) => data.as_mut(),
                    Self::Empty(_) => unreachable!(),
                }
            }
        };

        let mut dst = 0usize;
        for ly in 0..Self::DIM {
            let plane = base_offset + ly * plane_stride;
            for lz in 0..Self::DIM {
                let row = plane + lz * row_stride;
                let src = &grid[row..row + Self::DIM];
                let out = &mut buf[dst..dst + 8];
                for k in 0..8 {
                    out[k] = (src[k * 2] & 0x0F) | ((src[k * 2 + 1] & 0x0F) << 4);
                }
                dst += 8;
            }
        }
    }

    /// Unpacks this section's 4-bit nibbles into a contiguous 4096-byte `[y][z][x]` slab.
    #[inline]
    pub fn unpack_into_slab(&self, dst: &mut [u8; 4096]) {
        match self {
            Self::Empty(v) => dst.fill(*v & 0x0F),
            Self::Full(data) => {
                let (pairs, _) = dst.as_chunks_mut::<2>();
                for (pair, &byte) in pairs.iter_mut().zip(data.iter()) {
                    pair[0] = byte & 0x0F;
                    pair[1] = (byte >> 4) & 0x0F;
                }
            }
        }
    }

    /// Packs a contiguous 4096-byte `[y][z][x]` slab back into this `LightContainer`,
    /// collapsing uniform slabs to `Self::Empty(v)` with zero heap allocation.
    pub fn pack_from_slab(&mut self, src: &[u8; 4096]) {
        let first = src[0];
        if src.iter().all(|&v| v == first) {
            *self = Self::Empty(first & 0x0F);
            return;
        }

        let buf = match self {
            Self::Full(data) if data.len() == Self::ARRAY_SIZE => data.as_mut(),
            _ => {
                *self = Self::Full(vec![0u8; Self::ARRAY_SIZE].into_boxed_slice());
                match self {
                    Self::Full(data) => data.as_mut(),
                    Self::Empty(_) => unreachable!(),
                }
            }
        };

        let (pairs, _) = src.as_chunks::<2>();
        for (out, pair) in buf.iter_mut().zip(pairs.iter()) {
            *out = (pair[0] & 0x0F) | ((pair[1] & 0x0F) << 4);
        }
    }
}

impl Default for LightContainer {
    fn default() -> Self {
        Self::new_empty(15)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::Block;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_nbt::tag::NbtTag;

    fn test_section(y: i32, block: &str, with_biomes: bool) -> NbtCompound {
        let mut block_states = NbtCompound::new();
        let mut air = NbtCompound::new();
        air.put_string("Name", "minecraft:air".to_string());
        let mut solid = NbtCompound::new();
        solid.put_string("Name", block.to_string());
        block_states.put(
            "palette",
            NbtTag::List(vec![NbtTag::Compound(air), NbtTag::Compound(solid)]),
        );
        block_states.put("data", NbtTag::LongArray(vec![1; 256]));

        let mut section = NbtCompound::new();
        section.put_int("Y", y);
        section.put("block_states", NbtTag::Compound(block_states));
        if with_biomes {
            let mut biomes = NbtCompound::new();
            biomes.put(
                "palette",
                NbtTag::List(vec![NbtTag::String("minecraft:plains".into())]),
            );
            section.put("biomes", NbtTag::Compound(biomes));
        }
        section
    }

    fn test_chunk(sections: Vec<NbtCompound>) -> pumpkin_nbt::Nbt {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", 5023);
        root.put_int("xPos", 0);
        root.put_int("zPos", 0);
        root.put_string("Status", "minecraft:full".to_string());
        root.put(
            "sections",
            NbtTag::List(sections.into_iter().map(NbtTag::Compound).collect()),
        );
        pumpkin_nbt::Nbt::new(String::new(), root)
    }

    #[test]
    fn chunk_without_y_pos_uses_the_lowest_biome_section() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        // The datafixer writes Y as an int, so the test must too.
        let bytes = test_chunk(vec![test_section(-4, "minecraft:stone", true)]).write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("chunk without yPos parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, -64, 0),
            Some(Block::STONE.default_state.id)
        );
    }

    #[test]
    fn chunk_with_int_y_sections_keeps_every_section() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        let bytes = test_chunk(vec![
            test_section(-4, "minecraft:stone", true),
            test_section(0, "minecraft:dirt", true),
        ])
        .write();
        let chunk = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("int Y chunk parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, -64, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::DIRT.default_state.id)
        );
    }

    #[test]
    fn chunk_with_mixed_numeric_y_tags_keeps_sections() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        // What a real upgraded chunk looks like: the map's own sections store Y
        // as a byte, the datafixer writes ints. The int section must still land
        // at its own height instead of collapsing to Y = 0.
        let mut byte_section = test_section(-4, "minecraft:air", true);
        byte_section.put_byte("Y", -4);

        let bytes = test_chunk(vec![
            byte_section,
            test_section(0, "minecraft:stone", true),
            test_section(4, "minecraft:dirt", true),
        ])
        .write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("mixed Y chunk parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 64, 0),
            Some(Block::DIRT.default_state.id)
        );
    }

    #[test]
    fn fallback_ignores_light_only_sections_below_zero() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        // Old worlds keep a light grid at Y = -1 after the upgrade. It has no
        // biomes and must not decide where the chunk starts.
        let mut light_section = NbtCompound::new();
        light_section.put_byte("Y", -1);
        light_section.put(
            "BlockLight",
            NbtTag::ByteArray(vec![0x0Fi8; 2048].into_boxed_slice()),
        );

        let bytes = test_chunk(vec![
            light_section,
            test_section(0, "minecraft:stone", true),
        ])
        .write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("light section ignored");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(chunk.section.get_block_absolute_y(0, -1, 0), None);
    }

    #[test]
    fn fallback_never_goes_above_zero() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        let bytes = test_chunk(vec![test_section(1, "minecraft:stone", true)]).write();
        let chunk = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("caps at zero");
        // The only section sits at Y=1, so the cap has to bring the chunk down
        // to Y=0. Without the cap the chunk would start at Y=1 and a block at
        // Y=0 would be out of range.
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::AIR.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 16, 0),
            Some(Block::STONE.default_state.id)
        );
    }

    #[test]
    fn chunk_without_y_pos_or_biomes_still_fails() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        let mut light_section = NbtCompound::new();
        light_section.put_byte("Y", -1);
        light_section.put(
            "BlockLight",
            NbtTag::ByteArray(vec![0x0Fi8; 2048].into_boxed_slice()),
        );

        let bytes = test_chunk(vec![light_section]).write();
        let Err(error) = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)) else {
            panic!("chunk without yPos and without biomes must fail");
        };
        assert!(format!("{error:?}").contains("Missing yPos"));
    }

    #[test]
    fn extract_u16_array_from_vanilla_compound_palette() {
        let mut entry1 = NbtCompound::new();
        entry1.put_string("Name", "minecraft:stone".to_string());

        let mut entry2 = NbtCompound::new();
        entry2.put_string("Name", "minecraft:repeater".to_string());
        let mut props = NbtCompound::new();
        props.put_string("facing", "north".to_string());
        props.put_string("delay", "2".to_string());
        props.put_string("locked", "false".to_string());
        props.put_string("powered", "false".to_string());
        entry2.put_compound("Properties", props);

        let list_tag = NbtTag::List(vec![NbtTag::Compound(entry1), NbtTag::Compound(entry2)]);
        let result = extract_u16_array(&list_tag).expect("should extract palette");

        assert_eq!(result.len(), 2);
        assert_eq!(result[0], Block::STONE.default_state.id);

        let repeater_state = Block::REPEATER
            .from_properties(&[
                pumpkin_data::Property::Facing(pumpkin_data::block_properties::Facing::North),
                pumpkin_data::Property::Delay(2),
                pumpkin_data::Property::Locked(false),
                pumpkin_data::Property::Powered(false),
            ])
            .to_state_id(&Block::REPEATER);
        assert_eq!(result[1], repeater_state);
    }

    #[test]
    fn extract_u8_array_from_vanilla_string_palette() {
        let list_tag = NbtTag::List(vec![
            NbtTag::String("minecraft:plains".to_string().into()),
            NbtTag::String("minecraft:the_void".to_string().into()),
        ]);
        let result = extract_u8_array(&list_tag).expect("should extract biome palette");

        assert_eq!(result.len(), 2);
        assert_eq!(
            result[0],
            pumpkin_data::biome::Biome::from_name("plains").unwrap().id
        );
        assert_eq!(
            result[1],
            pumpkin_data::biome::Biome::from_name("the_void")
                .unwrap()
                .id
        );
    }

    /// A vanilla chunk carries tags this server has no field for. Dropping them
    /// on save destroys map data: `structures` is what makes a village a
    /// village to every structure-aware feature, and the generation-phase tags
    /// decide what still has to happen to a chunk that is not finished yet.
    #[test]
    fn saving_keeps_the_top_level_tags_this_server_never_reads() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        let mut nbt = test_chunk(vec![test_section(-4, "minecraft:stone", true)]);

        let mut structures = NbtCompound::new();
        structures.put("starts", NbtTag::Compound(NbtCompound::new()));
        structures.put("References", NbtTag::Compound(NbtCompound::new()));
        nbt.root_tag.put("structures", NbtTag::Compound(structures));
        nbt.root_tag.put(
            "PostProcessing",
            NbtTag::List(vec![NbtTag::List(Vec::new())]),
        );
        nbt.root_tag.put(
            "carving_mask",
            NbtTag::ByteArray(vec![1i8, 2, 3].into_boxed_slice()),
        );
        nbt.root_tag.put_long("LastUpdate", 1_287_805);

        let written = nbt.root_tag.clone();
        let chunk = ChunkData::from_bytes(&nbt.write(), Vector2::new(0, 0)).expect("chunk parses");
        let saved = chunk.to_bytes().expect("chunk serializes");

        let mut cursor = std::io::Cursor::new(saved.as_ref());
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let reloaded = pumpkin_nbt::Nbt::read(&mut reader).expect("saved chunk parses");

        for key in ["structures", "PostProcessing", "carving_mask", "LastUpdate"] {
            assert_eq!(
                reloaded.root_tag.get(key),
                written.get(key),
                "{key} did not survive the save"
            );
        }
    }

    /// `MODELLED_ROOT_TAGS` can fall behind the writer. When it does, the name
    /// lands in the preserved bag as well, and the value the server computed
    /// still has to be the one that reaches disk — a stale tag winning would be
    /// a worse bug than the dropped tags this preservation exists to prevent.
    #[test]
    fn a_preserved_tag_never_shadows_one_this_server_owns() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        let nbt = test_chunk(vec![test_section(-4, "minecraft:stone", true)]);
        let chunk = ChunkData::from_bytes(&nbt.write(), Vector2::new(0, 0)).expect("chunk parses");
        chunk
            .preserved_tags
            .lock()
            .unwrap()
            .put_int("DataVersion", 1);

        let saved = chunk.to_bytes().expect("chunk serializes");
        let mut cursor = std::io::Cursor::new(saved.as_ref());
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let reloaded = pumpkin_nbt::Nbt::read(&mut reader).expect("saved chunk parses");

        assert_eq!(
            reloaded.root_tag.get_int("DataVersion"),
            Some(WORLD_DATA_VERSION)
        );
    }

    #[test]
    #[expect(clippy::too_many_lines)]
    fn streaming_anvil_roundtrips_complex_chunk_and_out_of_order_fields() {
        use crate::chunk::ChunkData;
        use pumpkin_data::block_properties::{Facing, Property};
        use pumpkin_util::math::vector2::Vector2;

        // Build a palette entry where Properties appears BEFORE Name and data BEFORE palette,
        // plus ticks, block entities, lights, heightmaps, custom data, and preserved tags.
        let repeater_state = Block::REPEATER
            .from_properties(&[
                Property::Facing(Facing::South),
                Property::Delay(3),
                Property::Locked(true),
                Property::Powered(true),
            ])
            .to_state_id(&Block::REPEATER);

        let mut root = NbtCompound::new();
        root.put_int("DataVersion", WORLD_DATA_VERSION);
        root.put_int("xPos", 3);
        root.put_int("zPos", -2);
        root.put_int("yPos", -4);
        root.put_string("Status", "minecraft:full".to_string());
        root.put_bool("isLightOn", true);
        root.put_long("InhabitedTime", 12_345);

        let mut hms = NbtCompound::new();
        hms.put(
            "WORLD_SURFACE",
            NbtTag::LongArray((0..ChunkHeightmaps::LONGS as i64).collect()),
        );
        hms.put(
            "MOTION_BLOCKING",
            NbtTag::LongArray((100..100 + ChunkHeightmaps::LONGS as i64).collect()),
        );
        root.put_compound("Heightmaps", hms);

        let mut air_entry = NbtCompound::new();
        air_entry.put_string("Name", "minecraft:air".to_string());

        let mut rep_props = NbtCompound::new();
        rep_props.put_string("facing", "south".to_string());
        rep_props.put_string("delay", "3".to_string());
        rep_props.put_string("locked", "true".to_string());
        rep_props.put_string("powered", "true".to_string());
        let mut rep_entry = NbtCompound::new();
        rep_entry.put_compound("Properties", rep_props);
        rep_entry.put_string("Name", "minecraft:repeater".to_string());

        let mut bs = NbtCompound::new();
        bs.put("data", NbtTag::LongArray(vec![1; 256]));
        bs.put(
            "palette",
            NbtTag::List(vec![
                NbtTag::Compound(air_entry),
                NbtTag::Compound(rep_entry),
            ]),
        );

        let mut biomes = NbtCompound::new();
        biomes.put(
            "palette",
            NbtTag::List(vec![
                NbtTag::String("minecraft:plains".into()),
                NbtTag::String("minecraft:desert".into()),
            ]),
        );
        biomes.put("data", NbtTag::LongArray(vec![1]));

        let mut sec = NbtCompound::new();
        sec.put_byte("Y", -4);
        sec.put_compound("block_states", bs);
        sec.put_compound("biomes", biomes);
        sec.put(
            "BlockLight",
            NbtTag::ByteArray(vec![0x5Au8 as i8; LightContainer::ARRAY_SIZE].into_boxed_slice()),
        );
        sec.put(
            "SkyLight",
            NbtTag::ByteArray(vec![0xF0u8 as i8; LightContainer::ARRAY_SIZE].into_boxed_slice()),
        );
        root.put_list("sections", vec![NbtTag::Compound(sec)]);

        let mut be = NbtCompound::new();
        be.put_string("id", "minecraft:chest".to_string());
        be.put_int("x", 48);
        be.put_int("y", -64);
        be.put_int("z", -32);
        root.put_list("block_entities", vec![NbtTag::Compound(be)]);

        let mut btick = NbtCompound::new();
        btick.put_int("x", 48);
        btick.put_int("y", -64);
        btick.put_int("z", -32);
        btick.put_int("t", 4);
        btick.put_int("p", 0);
        btick.put_string("i", "minecraft:repeater".to_string());
        root.put_list("block_ticks", vec![NbtTag::Compound(btick)]);

        let mut custom = NbtCompound::new();
        custom.put_int("flag", 99);
        root.put_compound("PumpkinCustomData", custom);
        root.put_long("ExtraUnknownTag", 777);

        let bytes = pumpkin_nbt::Nbt::from(root).write();
        let pos = Vector2::new(3, -2);
        let loaded = ChunkData::internal_from_bytes(&bytes, pos).expect("stream read succeeds");
        assert_eq!(
            loaded.section.get_block_absolute_y(0, -64, 0),
            Some(repeater_state)
        );
        assert_eq!(loaded.inhabited_time.load(Ordering::Relaxed), 12_345);
        assert!(loaded.light_populated.load(Ordering::Relaxed));
        assert_eq!(loaded.block_ticks.to_vec().len(), 1);
        assert_eq!(loaded.pending_block_entities.lock().unwrap().len(), 1);

        // Now serialize with streaming Anvil writer and verify both DOM Nbt::read AND stream read!
        let saved = loaded.internal_to_bytes();
        let mut cursor = std::io::Cursor::new(saved.as_ref());
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let dom = pumpkin_nbt::Nbt::read(&mut reader).expect("stream-written NBT is valid DOM");
        assert_eq!(dom.root_tag.get_long("ExtraUnknownTag"), Some(777));
        assert_eq!(dom.root_tag.get_int("xPos"), Some(3));
        assert_eq!(dom.root_tag.get_int("zPos"), Some(-2));

        let reloaded = ChunkData::internal_from_bytes(&saved, pos).expect("re-read succeeds");
        assert_eq!(
            reloaded.section.get_block_absolute_y(0, -64, 0),
            Some(repeater_state)
        );
        assert_eq!(reloaded.block_ticks.to_vec().len(), 1);
        assert_eq!(reloaded.pending_block_entities.lock().unwrap().len(), 1);
        assert_eq!(
            reloaded.custom_data.lock().unwrap().get_int("flag"),
            Some(99)
        );
        assert_eq!(
            reloaded.light_engine.lock().unwrap().block_light[0]
                .as_bytes_if_nonzero()
                .map(|s| s[0]),
            Some(0x5A)
        );
        assert_eq!(
            reloaded.light_engine.lock().unwrap().sky_light[0]
                .as_bytes_if_nonzero()
                .map(|s| s[0]),
            Some(0xF0)
        );
    }
}
