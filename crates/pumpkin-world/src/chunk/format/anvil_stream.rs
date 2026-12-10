//! Zero-DOM streaming Java Anvil NBT chunk reader and writer.
//!
//! Reads and writes standard Anvil chunk NBT payloads directly off `&[u8]` / into `Vec<u8>`
//! without constructing intermediate `NbtCompound` / `NbtTag` DOM trees for block palettes,
//! biome palettes, packed `i64` arrays, heightmaps, light nibbles, or scheduled ticks.
//! Unknown root tags, block entities, and custom data still round-trip via `NbtCompound`.

use std::{
    borrow::Cow,
    io::Cursor,
    str::FromStr,
    sync::{
        Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};

use bytes::{BufMut, Bytes};
use pumpkin_data::{Block, BlockStateId, chunk::ChunkStatus, fluid::Fluid};
use pumpkin_nbt::{
    BYTE_ARRAY_ID, BYTE_ID, COMPOUND_ID, DOUBLE_ID, END_ID, FLOAT_ID, INT_ARRAY_ID, INT_ID,
    LIST_ID, LONG_ARRAY_ID, LONG_ID, MAX_ARRAY_LENGTH, MAX_NBT_DEPTH, SHORT_ID, STRING_ID,
    cesu8::from_java_cesu8,
    compound::NbtCompound,
    deserializer::NbtReadHelperJava,
    serializer::{NbtWriteHelper, NbtWriteHelperJava},
    tag::NbtTag,
};
use pumpkin_util::{
    math::{position::BlockPos, vector2::Vector2},
    resource_location::{FromResourceLocation, ResourceLocation, ToResourceLocation},
};
use rustc_hash::FxHashMap;

use crate::{
    chunk::{
        ChunkData, ChunkHeightmaps, ChunkLight, ChunkParsingError, ChunkSections,
        format::{LightContainer, MODELLED_ROOT_TAGS, anvil::WORLD_DATA_VERSION},
        palette::{BiomePalette, BlockPalette},
    },
    generation::section_coords,
    tick::{ScheduledTick, TickPriority, scheduler::ChunkTickScheduler},
};

const BLOCK_DISK_MIN_BITS: u8 = 4;
const BIOME_DISK_MIN_BITS: u8 = 0;

#[inline]
fn err(msg: impl Into<String>) -> ChunkParsingError {
    ChunkParsingError::ErrorDeserializingChunk(msg.into())
}

struct NbtCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> NbtCursor<'a> {
    #[inline]
    const fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    #[inline]
    const fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    #[inline]
    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], ChunkParsingError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| err("NBT length overflow"))?;
        if end > self.data.len() {
            return Err(err("Unexpected EOF in Anvil NBT"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    fn read_u8(&mut self) -> Result<u8, ChunkParsingError> {
        let b = self.read_bytes(1)?;
        Ok(b[0])
    }

    #[inline]
    fn read_i8(&mut self) -> Result<i8, ChunkParsingError> {
        Ok(self.read_u8()? as i8)
    }

    #[inline]
    fn read_u16(&mut self) -> Result<u16, ChunkParsingError> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    #[inline]
    fn read_i16(&mut self) -> Result<i16, ChunkParsingError> {
        Ok(self.read_u16()? as i16)
    }

    #[inline]
    fn read_i32(&mut self) -> Result<i32, ChunkParsingError> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    fn read_i64(&mut self) -> Result<i64, ChunkParsingError> {
        let b = self.read_bytes(8)?;
        Ok(i64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    fn read_len(&mut self) -> Result<usize, ChunkParsingError> {
        let len = self.read_i32()?;
        if len < 0 {
            return Err(err(format!("Negative NBT array/list length: {len}")));
        }
        let len = len as usize;
        if len > MAX_ARRAY_LENGTH {
            return Err(err(format!("NBT array/list length too large: {len}")));
        }
        Ok(len)
    }

    #[inline]
    fn read_str_bytes(&mut self) -> Result<&'a [u8], ChunkParsingError> {
        let len = usize::from(self.read_u16()?);
        self.read_bytes(len)
    }

    #[inline]
    fn read_str(&mut self) -> Result<Cow<'a, str>, ChunkParsingError> {
        let bytes = self.read_str_bytes()?;
        from_java_cesu8(bytes).map_err(|e| err(e.to_string()))
    }

    fn skip_tag(&mut self, tag_id: u8, depth: usize) -> Result<(), ChunkParsingError> {
        if depth > MAX_NBT_DEPTH {
            return Err(err("NBT depth exceeded maximum allowed limit"));
        }
        match tag_id {
            END_ID => Ok(()),
            BYTE_ID => {
                self.read_bytes(1)?;
                Ok(())
            }
            SHORT_ID => {
                self.read_bytes(2)?;
                Ok(())
            }
            INT_ID | FLOAT_ID => {
                self.read_bytes(4)?;
                Ok(())
            }
            LONG_ID | DOUBLE_ID => {
                self.read_bytes(8)?;
                Ok(())
            }
            BYTE_ARRAY_ID => {
                let n = self.read_len()?;
                self.read_bytes(n)?;
                Ok(())
            }
            STRING_ID => {
                let len = usize::from(self.read_u16()?);
                self.read_bytes(len)?;
                Ok(())
            }
            INT_ARRAY_ID => {
                let n = self.read_len()?;
                self.read_bytes(
                    n.checked_mul(4)
                        .ok_or_else(|| err("NBT int array overflow"))?,
                )?;
                Ok(())
            }
            LONG_ARRAY_ID => {
                let n = self.read_len()?;
                self.read_bytes(
                    n.checked_mul(8)
                        .ok_or_else(|| err("NBT long array overflow"))?,
                )?;
                Ok(())
            }
            LIST_ID => {
                let elem_id = self.read_u8()?;
                let raw_len = self.read_i32()?;
                if raw_len <= 0 {
                    return Ok(());
                }
                let n = raw_len as usize;
                if n > MAX_ARRAY_LENGTH {
                    return Err(err(format!("NBT list length too large: {n}")));
                }
                match elem_id {
                    END_ID => Ok(()),
                    BYTE_ID => {
                        self.read_bytes(n)?;
                        Ok(())
                    }
                    SHORT_ID => {
                        self.read_bytes(n.checked_mul(2).ok_or_else(|| err("NBT list overflow"))?)?;
                        Ok(())
                    }
                    INT_ID | FLOAT_ID => {
                        self.read_bytes(n.checked_mul(4).ok_or_else(|| err("NBT list overflow"))?)?;
                        Ok(())
                    }
                    LONG_ID | DOUBLE_ID => {
                        self.read_bytes(n.checked_mul(8).ok_or_else(|| err("NBT list overflow"))?)?;
                        Ok(())
                    }
                    _ => {
                        for _ in 0..n {
                            self.skip_tag(elem_id, depth + 1)?;
                        }
                        Ok(())
                    }
                }
            }
            COMPOUND_ID => loop {
                let child_id = self.read_u8()?;
                if child_id == END_ID {
                    return Ok(());
                }
                let _ = self.read_str_bytes()?;
                self.skip_tag(child_id, depth + 1)?;
            },
            other => Err(err(format!("Unknown NBT tag id: {other}"))),
        }
    }

    fn read_dom_tag(&mut self, tag_id: u8) -> Result<NbtTag, ChunkParsingError> {
        let mut cursor = Cursor::new(&self.data[self.pos..]);
        let mut reader = NbtReadHelperJava::new(&mut cursor);
        let tag = NbtTag::deserialize_data(&mut reader, tag_id).map_err(|e| err(e.to_string()))?;
        self.pos += cursor.position() as usize;
        Ok(tag)
    }

    fn read_dom_compound(&mut self) -> Result<NbtCompound, ChunkParsingError> {
        let mut cursor = Cursor::new(&self.data[self.pos..]);
        let mut reader = NbtReadHelperJava::new(&mut cursor);
        let compound =
            NbtCompound::deserialize_content(&mut reader).map_err(|e| err(e.to_string()))?;
        self.pos += cursor.position() as usize;
        Ok(compound)
    }
}

#[inline]
fn resolve_block_by_name(name: &str) -> Option<&'static Block> {
    let stripped = name.strip_prefix("minecraft:").unwrap_or(name);
    Block::from_name(name).or_else(|| Block::from_registry_key(stripped))
}

#[inline]
fn apply_property_str(block: &Block, state_id: BlockStateId, key: &str, val: &str) -> BlockStateId {
    if let Some(slot) = block.property_slots.iter().find(|s| s.key.to_str() == key)
        && let Some(val_idx) = slot.values.iter().position(|p| p.value_str() == val)
    {
        return block
            .with_property_index(state_id, slot.key, val_idx as u16)
            .unwrap_or(state_id);
    }
    state_id
}

fn apply_properties_from_slice(
    block: &Block,
    mut state_id: BlockStateId,
    props_bytes: &[u8],
) -> Result<BlockStateId, ChunkParsingError> {
    let mut c = NbtCursor::new(props_bytes, 0);
    loop {
        let tag_id = c.read_u8()?;
        if tag_id == END_ID {
            break;
        }
        let key = c.read_str()?;
        if tag_id == STRING_ID {
            let val = c.read_str()?;
            state_id = apply_property_str(block, state_id, &key, &val);
        } else {
            c.skip_tag(tag_id, 4)?;
        }
    }
    Ok(state_id)
}

fn read_block_palette_entry(cur: &mut NbtCursor<'_>) -> Result<BlockStateId, ChunkParsingError> {
    let mut block: Option<&'static Block> = None;
    let mut state_id = BlockStateId::AIR;
    // If `Properties` appears before `Name`, borrow its byte range and replay once `Name` arrives.
    let mut deferred_props: Option<&[u8]> = None;

    loop {
        let tag_id = cur.read_u8()?;
        if tag_id == END_ID {
            break;
        }
        let key = cur.read_str_bytes()?;
        match (tag_id, key) {
            (STRING_ID, b"Name" | b"id" | b"") if block.is_none() => {
                let name = cur.read_str()?;
                if let Some(b) = resolve_block_by_name(&name) {
                    block = Some(b);
                    state_id = b.default_state.id;
                }
            }
            (COMPOUND_ID, b"Properties" | b"properties") => {
                if let Some(b) = block {
                    loop {
                        let p_tag = cur.read_u8()?;
                        if p_tag == END_ID {
                            break;
                        }
                        let p_key = cur.read_str()?;
                        if p_tag == STRING_ID {
                            let p_val = cur.read_str()?;
                            state_id = apply_property_str(b, state_id, &p_key, &p_val);
                        } else {
                            cur.skip_tag(p_tag, 4)?;
                        }
                    }
                } else {
                    let start = cur.pos;
                    cur.skip_tag(COMPOUND_ID, 4)?;
                    deferred_props = Some(&cur.data[start..cur.pos]);
                }
            }
            _ => cur.skip_tag(tag_id, 4)?,
        }
    }

    if let (Some(b), Some(props_slice)) = (block, deferred_props) {
        state_id = apply_properties_from_slice(b, state_id, props_slice)?;
    }

    Ok(state_id)
}

fn read_block_palette_list(
    cur: &mut NbtCursor<'_>,
    tag_id: u8,
) -> Result<Vec<BlockStateId>, ChunkParsingError> {
    match tag_id {
        LIST_ID => {
            let elem_id = cur.read_u8()?;
            let raw_len = cur.read_i32()?;
            if raw_len <= 0 {
                return Ok(Vec::new());
            }
            let len = raw_len as usize;
            if len > MAX_ARRAY_LENGTH {
                return Err(err(format!("Block palette list too large: {len}")));
            }
            let mut out = Vec::with_capacity(len.min(4096));
            match elem_id {
                COMPOUND_ID => {
                    for _ in 0..len {
                        out.push(read_block_palette_entry(cur)?);
                    }
                }
                INT_ID => {
                    for _ in 0..len {
                        out.push(BlockStateId::new_or_air(cur.read_i32()? as u16));
                    }
                }
                SHORT_ID => {
                    for _ in 0..len {
                        out.push(BlockStateId::new_or_air(cur.read_i16()? as u16));
                    }
                }
                BYTE_ID => {
                    for _ in 0..len {
                        out.push(BlockStateId::new_or_air(cur.read_i8()? as u16));
                    }
                }
                LONG_ID => {
                    for _ in 0..len {
                        out.push(BlockStateId::new_or_air(cur.read_i64()? as u16));
                    }
                }
                STRING_ID => {
                    for _ in 0..len {
                        let s = cur.read_str()?;
                        let id = resolve_block_by_name(&s)
                            .map_or(BlockStateId::AIR, |b| b.default_state.id);
                        out.push(id);
                    }
                }
                other => {
                    for _ in 0..len {
                        cur.skip_tag(other, 4)?;
                        out.push(BlockStateId::AIR);
                    }
                }
            }
            Ok(out)
        }
        INT_ARRAY_ID => {
            let len = cur.read_len()?;
            let mut out = Vec::with_capacity(len);
            for _ in 0..len {
                out.push(BlockStateId::new_or_air(cur.read_i32()? as u16));
            }
            Ok(out)
        }
        BYTE_ARRAY_ID => {
            let len = cur.read_len()?;
            let bytes = cur.read_bytes(len)?;
            Ok(bytes
                .iter()
                .map(|&b| BlockStateId::new_or_air(u16::from(b)))
                .collect())
        }
        LONG_ARRAY_ID => {
            let len = cur.read_len()?;
            let mut out = Vec::with_capacity(len);
            for _ in 0..len {
                out.push(BlockStateId::new_or_air(cur.read_i64()? as u16));
            }
            Ok(out)
        }
        other => {
            cur.skip_tag(other, 3)?;
            Ok(vec![BlockStateId::AIR])
        }
    }
}

fn read_biome_palette_list(
    cur: &mut NbtCursor<'_>,
    tag_id: u8,
) -> Result<Vec<u8>, ChunkParsingError> {
    match tag_id {
        LIST_ID => {
            let elem_id = cur.read_u8()?;
            let raw_len = cur.read_i32()?;
            if raw_len <= 0 {
                return Ok(Vec::new());
            }
            let len = raw_len as usize;
            if len > MAX_ARRAY_LENGTH {
                return Err(err(format!("Biome palette list too large: {len}")));
            }
            let mut out = Vec::with_capacity(len.min(64));
            match elem_id {
                STRING_ID => {
                    for _ in 0..len {
                        let s = cur.read_str()?;
                        let name = s.strip_prefix("minecraft:").unwrap_or(&s);
                        out.push(pumpkin_data::biome::Biome::from_name(name).map_or(0, |b| b.id));
                    }
                }
                BYTE_ID => {
                    let bytes = cur.read_bytes(len)?;
                    out.extend_from_slice(bytes);
                }
                INT_ID => {
                    for _ in 0..len {
                        out.push(cur.read_i32()? as u8);
                    }
                }
                SHORT_ID => {
                    for _ in 0..len {
                        out.push(cur.read_i16()? as u8);
                    }
                }
                other => {
                    for _ in 0..len {
                        cur.skip_tag(other, 4)?;
                        out.push(0);
                    }
                }
            }
            Ok(out)
        }
        BYTE_ARRAY_ID => {
            let len = cur.read_len()?;
            Ok(cur.read_bytes(len)?.to_vec())
        }
        INT_ARRAY_ID => {
            let len = cur.read_len()?;
            let mut out = Vec::with_capacity(len);
            for _ in 0..len {
                out.push(cur.read_i32()? as u8);
            }
            Ok(out)
        }
        other => {
            cur.skip_tag(other, 3)?;
            Ok(vec![0])
        }
    }
}

fn read_block_states_compound(cur: &mut NbtCursor<'_>) -> Result<BlockPalette, ChunkParsingError> {
    let mut palette: Option<Vec<BlockStateId>> = None;
    let mut data_be: &[u8] = &[];

    loop {
        let tag_id = cur.read_u8()?;
        if tag_id == END_ID {
            break;
        }
        let key = cur.read_str_bytes()?;
        match (tag_id, key) {
            (_, b"palette") => {
                palette = Some(read_block_palette_list(cur, tag_id)?);
            }
            (LONG_ARRAY_ID, b"data") => {
                let len = cur.read_len()?;
                let byte_len = len
                    .checked_mul(8)
                    .ok_or_else(|| err("block_states.data length overflow"))?;
                data_be = cur.read_bytes(byte_len)?;
            }
            _ => cur.skip_tag(tag_id, 3)?,
        }
    }

    let palette = palette.unwrap_or_else(|| vec![BlockStateId::AIR]);
    Ok(BlockPalette::from_palette_and_packed_be_bytes(
        &palette,
        data_be,
        BLOCK_DISK_MIN_BITS,
    ))
}

fn read_biomes_compound(cur: &mut NbtCursor<'_>) -> Result<BiomePalette, ChunkParsingError> {
    let mut palette: Option<Vec<u8>> = None;
    let mut data_be: &[u8] = &[];

    loop {
        let tag_id = cur.read_u8()?;
        if tag_id == END_ID {
            break;
        }
        let key = cur.read_str_bytes()?;
        match (tag_id, key) {
            (_, b"palette") => {
                palette = Some(read_biome_palette_list(cur, tag_id)?);
            }
            (LONG_ARRAY_ID, b"data") => {
                let len = cur.read_len()?;
                let byte_len = len
                    .checked_mul(8)
                    .ok_or_else(|| err("biomes.data length overflow"))?;
                data_be = cur.read_bytes(byte_len)?;
            }
            _ => cur.skip_tag(tag_id, 3)?,
        }
    }

    let palette = palette.unwrap_or_else(|| vec![0]);
    Ok(BiomePalette::from_palette_and_packed_be_bytes(
        &palette,
        data_be,
        BIOME_DISK_MIN_BITS,
    ))
}

struct ParsedSection {
    y: i32,
    has_biomes: bool,
    block_palette: BlockPalette,
    biome_palette: BiomePalette,
    block_light: LightContainer,
    sky_light: LightContainer,
}

fn read_section_compound(cur: &mut NbtCursor<'_>) -> Result<ParsedSection, ChunkParsingError> {
    let mut y: i32 = 0;
    let mut has_biomes = false;
    let mut block_palette = BlockPalette::default();
    let mut biome_palette = BiomePalette::default();
    let mut block_light = LightContainer::Empty(0);
    let mut sky_light = LightContainer::Empty(0);

    loop {
        let tag_id = cur.read_u8()?;
        if tag_id == END_ID {
            break;
        }
        let key = cur.read_str_bytes()?;
        match (tag_id, key) {
            (BYTE_ID, b"Y") => y = i32::from(cur.read_i8()?),
            (SHORT_ID, b"Y") => y = i32::from(cur.read_i16()?),
            (INT_ID, b"Y") => y = cur.read_i32()?,
            (LONG_ID, b"Y") => y = i32::try_from(cur.read_i64()?).unwrap_or(0),
            (COMPOUND_ID, b"block_states") => {
                block_palette = read_block_states_compound(cur)?;
            }
            (COMPOUND_ID, b"biomes") => {
                has_biomes = true;
                biome_palette = read_biomes_compound(cur)?;
            }
            (BYTE_ARRAY_ID, b"BlockLight") => {
                let len = cur.read_len()?;
                let bytes = cur.read_bytes(len)?;
                if bytes.len() == LightContainer::ARRAY_SIZE {
                    block_light = LightContainer::Full(Box::from(bytes));
                }
            }
            (BYTE_ARRAY_ID, b"SkyLight") => {
                let len = cur.read_len()?;
                let bytes = cur.read_bytes(len)?;
                if bytes.len() == LightContainer::ARRAY_SIZE {
                    sky_light = LightContainer::Full(Box::from(bytes));
                }
            }
            _ => cur.skip_tag(tag_id, 2)?,
        }
    }

    Ok(ParsedSection {
        y,
        has_biomes,
        block_palette,
        biome_palette,
        block_light,
        sky_light,
    })
}

fn read_heightmap_long_array(
    cur: &mut NbtCursor<'_>,
) -> Result<Option<Box<[i64]>>, ChunkParsingError> {
    let len = cur.read_len()?;
    let byte_len = len
        .checked_mul(8)
        .ok_or_else(|| err("Heightmap length overflow"))?;
    let bytes = cur.read_bytes(byte_len)?;
    if len != ChunkHeightmaps::LONGS {
        return Ok(None);
    }
    let mut arr = Vec::with_capacity(ChunkHeightmaps::LONGS);
    let (chunks, _) = bytes.as_chunks::<8>();
    for c in chunks {
        arr.push(i64::from_be_bytes(*c));
    }
    Ok(Some(arr.into_boxed_slice()))
}

fn read_heightmaps_compound(cur: &mut NbtCursor<'_>) -> Result<ChunkHeightmaps, ChunkParsingError> {
    let mut world_surface = None;
    let mut motion_blocking = None;
    let mut motion_blocking_no_leaves = None;

    loop {
        let tag_id = cur.read_u8()?;
        if tag_id == END_ID {
            break;
        }
        let key = cur.read_str_bytes()?;
        match (tag_id, key) {
            (LONG_ARRAY_ID, b"WORLD_SURFACE") => {
                world_surface = read_heightmap_long_array(cur)?;
            }
            (LONG_ARRAY_ID, b"MOTION_BLOCKING") => {
                motion_blocking = read_heightmap_long_array(cur)?;
            }
            (LONG_ARRAY_ID, b"MOTION_BLOCKING_NO_LEAVES") => {
                motion_blocking_no_leaves = read_heightmap_long_array(cur)?;
            }
            _ => cur.skip_tag(tag_id, 2)?,
        }
    }

    Ok(ChunkHeightmaps {
        world_surface,
        motion_blocking,
        motion_blocking_no_leaves,
    })
}

fn read_scheduled_ticks_list<T: FromResourceLocation>(
    cur: &mut NbtCursor<'_>,
) -> Result<Vec<ScheduledTick<T>>, ChunkParsingError> {
    let elem_id = cur.read_u8()?;
    let raw_len = cur.read_i32()?;
    if raw_len <= 0 {
        return Ok(Vec::new());
    }
    let len = raw_len as usize;
    if len > MAX_ARRAY_LENGTH {
        return Err(err(format!("Scheduled ticks list too large: {len}")));
    }
    if elem_id != COMPOUND_ID {
        for _ in 0..len {
            cur.skip_tag(elem_id, 2)?;
        }
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        let mut x = None;
        let mut y = None;
        let mut z = None;
        let mut delay = None;
        let mut priority = None;
        let mut value: Option<T> = None;

        loop {
            let tag_id = cur.read_u8()?;
            if tag_id == END_ID {
                break;
            }
            let key = cur.read_str_bytes()?;
            match (tag_id, key) {
                (INT_ID, b"x") => x = Some(cur.read_i32()?),
                (INT_ID, b"y") => y = Some(cur.read_i32()?),
                (INT_ID, b"z") => z = Some(cur.read_i32()?),
                (INT_ID, b"t") => delay = Some(cur.read_i32()? as u8),
                (INT_ID, b"p") => priority = TickPriority::try_from(cur.read_i32()?).ok(),
                (STRING_ID, b"i") => {
                    let s = cur.read_str()?;
                    let Ok(res_loc) = ResourceLocation::from_str(&s);
                    value = T::from_resource_location(&res_loc);
                }
                _ => cur.skip_tag(tag_id, 3)?,
            }
        }

        if let (Some(x), Some(y), Some(z), Some(delay), Some(priority), Some(value)) =
            (x, y, z, delay, priority, value)
        {
            out.push(ScheduledTick {
                delay,
                priority,
                position: BlockPos::new(x, y, z),
                value,
            });
        }
    }

    Ok(out)
}

#[expect(clippy::too_many_lines)]
pub fn read_chunk_anvil_bytes(
    chunk_data: &[u8],
    position: Vector2<i32>,
) -> Result<ChunkData, ChunkParsingError> {
    if chunk_data.is_empty() {
        return Err(err("Empty Anvil chunk payload"));
    }
    if chunk_data[0] != COMPOUND_ID {
        return Err(err(format!(
            "The root tag of the NBT file is not a compound tag. Received tag id: {}",
            chunk_data[0]
        )));
    }
    let is_named = chunk_data.len() >= 3
        && chunk_data[0] == COMPOUND_ID
        && chunk_data[1] == 0x00
        && chunk_data[2] == 0x00;
    let mut cur = NbtCursor::new(chunk_data, if is_named { 3 } else { 1 });

    let mut x_pos: Option<i32> = None;
    let mut z_pos: Option<i32> = None;
    let mut y_pos: Option<i32> = None;
    let mut status = ChunkStatus::Empty;
    let mut light_correct = false;
    let mut inhabited_time: u64 = 0;
    let mut heightmaps = ChunkHeightmaps {
        world_surface: None,
        motion_blocking: None,
        motion_blocking_no_leaves: None,
    };
    let mut raw_sections: Vec<ParsedSection> = Vec::with_capacity(24);
    let mut block_ticks: Vec<ScheduledTick<&'static Block>> = Vec::new();
    let mut fluid_ticks: Vec<ScheduledTick<&'static Fluid>> = Vec::new();
    let mut block_entities: FxHashMap<BlockPos, NbtCompound> = FxHashMap::default();
    let mut pumpkin_custom_data: Option<NbtCompound> = None;
    let mut bukkit_values: Option<NbtCompound> = None;
    let mut preserved_tags = NbtCompound::new();

    loop {
        if cur.remaining() == 0 {
            return Err(err("Unexpected EOF reading Anvil root compound"));
        }
        let tag_id = cur.read_u8()?;
        if tag_id == END_ID {
            break;
        }
        let name_bytes = cur.read_str_bytes()?;

        match name_bytes {
            b"DataVersion" => cur.skip_tag(tag_id, 1)?,
            b"xPos" if tag_id == INT_ID => x_pos = Some(cur.read_i32()?),
            b"zPos" if tag_id == INT_ID => z_pos = Some(cur.read_i32()?),
            b"yPos" if tag_id == INT_ID => y_pos = Some(cur.read_i32()?),
            b"Status" if tag_id == STRING_ID => {
                let s = cur.read_str_bytes()?;
                status = match s {
                    b"minecraft:structure_starts" => ChunkStatus::StructureStarts,
                    b"minecraft:structure_references" => ChunkStatus::StructureReferences,
                    b"minecraft:biomes" => ChunkStatus::Biomes,
                    b"minecraft:terrain" | b"minecraft:noise" | b"minecraft:surface"
                    | b"minecraft:carvers" => ChunkStatus::Terrain,
                    b"minecraft:features" => ChunkStatus::Features,
                    b"minecraft:initialize_light" => ChunkStatus::InitializeLight,
                    b"minecraft:light" => ChunkStatus::Light,
                    b"minecraft:spawn" => ChunkStatus::Spawn,
                    b"minecraft:full" => ChunkStatus::Full,
                    _ => ChunkStatus::Empty,
                };
            }
            b"isLightOn" if tag_id == BYTE_ID => light_correct = cur.read_i8()? != 0,
            b"InhabitedTime" if tag_id == LONG_ID => inhabited_time = cur.read_i64()? as u64,
            b"Heightmaps" if tag_id == COMPOUND_ID => {
                heightmaps = read_heightmaps_compound(&mut cur)?;
            }
            b"sections" if tag_id == LIST_ID => {
                let elem_id = cur.read_u8()?;
                let raw_len = cur.read_i32()?;
                if raw_len > 0 {
                    let len = raw_len as usize;
                    if len > MAX_ARRAY_LENGTH {
                        return Err(err(format!("Sections list too large: {len}")));
                    }
                    if elem_id == COMPOUND_ID {
                        raw_sections.reserve(len.min(64));
                        for _ in 0..len {
                            raw_sections.push(read_section_compound(&mut cur)?);
                        }
                    } else {
                        for _ in 0..len {
                            cur.skip_tag(elem_id, 2)?;
                        }
                    }
                }
            }
            b"block_ticks" if tag_id == LIST_ID => {
                block_ticks = read_scheduled_ticks_list::<&'static Block>(&mut cur)?;
            }
            b"fluid_ticks" if tag_id == LIST_ID => {
                fluid_ticks = read_scheduled_ticks_list::<&'static Fluid>(&mut cur)?;
            }
            b"block_entities" if tag_id == LIST_ID => {
                let elem_id = cur.read_u8()?;
                let raw_len = cur.read_i32()?;
                if raw_len > 0 {
                    let len = raw_len as usize;
                    if len > MAX_ARRAY_LENGTH {
                        return Err(err(format!("block_entities list too large: {len}")));
                    }
                    if elem_id == COMPOUND_ID {
                        for _ in 0..len {
                            let comp = cur.read_dom_compound()?;
                            if let Some(x) = comp.get_int("x")
                                && let Some(y) = comp.get_int("y")
                                && let Some(z) = comp.get_int("z")
                            {
                                block_entities.insert(BlockPos::new(x, y, z), comp);
                            }
                        }
                    } else {
                        for _ in 0..len {
                            cur.skip_tag(elem_id, 2)?;
                        }
                    }
                }
            }
            b"PumpkinCustomData" if tag_id == COMPOUND_ID => {
                pumpkin_custom_data = Some(cur.read_dom_compound()?);
            }
            b"BukkitValues" if tag_id == COMPOUND_ID => {
                bukkit_values = Some(cur.read_dom_compound()?);
            }
            _ => {
                let key_str = from_java_cesu8(name_bytes).map_err(|e| err(e.to_string()))?;
                if MODELLED_ROOT_TAGS.contains(&key_str.as_ref()) {
                    // Modelled tag with unexpected type: skip cleanly.
                    cur.skip_tag(tag_id, 1)?;
                } else {
                    let tag = cur.read_dom_tag(tag_id)?;
                    preserved_tags.put(&key_str, tag);
                }
            }
        }
    }

    let x_pos = x_pos.ok_or_else(|| err("Missing xPos"))?;
    let z_pos = z_pos.ok_or_else(|| err("Missing zPos"))?;
    if x_pos != position.x || z_pos != position.y {
        return Err(err(format!(
            "Expected data for chunk {},{} but got it for {},{}!",
            position.x, position.y, x_pos, z_pos,
        )));
    }

    let min_y_section = match y_pos {
        Some(y) => y,
        None => raw_sections
            .iter()
            .filter(|s| s.has_biomes)
            .map(|s| s.y)
            .min()
            .map(|y| y.min(0))
            .ok_or_else(|| err("Missing yPos"))?,
    };

    let Ok(min_y_section) = i8::try_from(min_y_section) else {
        return Err(err(format!(
            "yPos {min_y_section} is outside the range of a section index"
        )));
    };

    let mut max_y_section = min_y_section;
    for sec in &raw_sections {
        let y = sec.y as i8;
        if y > max_y_section {
            max_y_section = y;
        }
    }

    let section_count = (i32::from(max_y_section) - i32::from(min_y_section) + 1).max(0) as usize;
    let mut block_lights = vec![LightContainer::Empty(0); section_count];
    let mut sky_lights = vec![LightContainer::Empty(0); section_count];
    let mut block_palettes = vec![BlockPalette::default(); section_count];
    let mut biome_palettes = vec![BiomePalette::default(); section_count];

    for sec in raw_sections {
        let Ok(index) = usize::try_from(sec.y.saturating_sub(i32::from(min_y_section))) else {
            continue;
        };
        if index >= section_count {
            continue;
        }
        block_palettes[index] = sec.block_palette;
        biome_palettes[index] = sec.biome_palette;
        block_lights[index] = sec.block_light;
        sky_lights[index] = sec.sky_light;
    }

    let light_engine = ChunkLight {
        block_light: block_lights.into_boxed_slice(),
        sky_light: sky_lights.into_boxed_slice(),
    };

    let min_y = section_coords::section_to_block(i32::from(min_y_section));
    let (random_tick_sections, randomly_ticking_mask) =
        ChunkSections::build_random_tick_sections_cache(&block_palettes);
    let section = ChunkSections {
        count: block_palettes.len(),
        block_sections: RwLock::new(block_palettes.into_boxed_slice()),
        random_tick_sections: RwLock::new(random_tick_sections),
        randomly_ticking_mask: AtomicU32::new(randomly_ticking_mask),
        biome_sections: RwLock::new(biome_palettes.into_boxed_slice()),
        min_y,
    };

    let custom_data = pumpkin_custom_data.or(bukkit_values).unwrap_or_default();

    Ok(ChunkData {
        section,
        heightmap: Mutex::new(heightmaps),
        x: position.x,
        z: position.y,
        dirty: AtomicBool::new(false),
        block_ticks: ChunkTickScheduler::from_iter(block_ticks),
        fluid_ticks: ChunkTickScheduler::from_iter(fluid_ticks),
        pending_block_entities: Mutex::new(block_entities),
        light_engine: Mutex::new(light_engine),
        light_populated: AtomicBool::new(light_correct),
        status,
        blending_data: None,
        inhabited_time: AtomicU64::new(inhabited_time),
        custom_data: Mutex::new(custom_data),
        preserved_tags: Mutex::new(preserved_tags),
        structure_spawn_bounds: OnceLock::new(),
    })
}

#[inline]
fn write_tag_header(out: &mut Vec<u8>, tag_id: u8, name: &[u8]) {
    out.put_u8(tag_id);
    out.put_u16(name.len() as u16);
    out.extend_from_slice(name);
}

#[inline]
fn write_int_tag(out: &mut Vec<u8>, name: &[u8], val: i32) {
    write_tag_header(out, INT_ID, name);
    out.put_i32(val);
}

#[inline]
fn write_byte_tag(out: &mut Vec<u8>, name: &[u8], val: i8) {
    write_tag_header(out, BYTE_ID, name);
    out.put_i8(val);
}

#[inline]
fn write_long_tag(out: &mut Vec<u8>, name: &[u8], val: i64) {
    write_tag_header(out, LONG_ID, name);
    out.put_i64(val);
}

#[inline]
fn write_ascii_string_tag(out: &mut Vec<u8>, name: &[u8], val: &str) {
    write_tag_header(out, STRING_ID, name);
    out.put_u16(val.len() as u16);
    out.extend_from_slice(val.as_bytes());
}

#[inline]
fn write_long_array_tag(out: &mut Vec<u8>, name: &[u8], data: &[i64]) {
    write_tag_header(out, LONG_ARRAY_ID, name);
    out.put_i32(data.len() as i32);
    out.reserve(data.len() * 8);
    for &v in data {
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn write_scheduled_ticks_nbt<T: ToResourceLocation>(
    out: &mut Vec<u8>,
    name: &[u8],
    ticks: &[ScheduledTick<T>],
) {
    write_tag_header(out, LIST_ID, name);
    if ticks.is_empty() {
        out.put_u8(END_ID);
        out.put_i32(0);
        return;
    }
    out.put_u8(COMPOUND_ID);
    out.put_i32(ticks.len() as i32);
    for tick in ticks {
        write_int_tag(out, b"x", tick.position.0.x);
        write_int_tag(out, b"y", tick.position.0.y);
        write_int_tag(out, b"z", tick.position.0.z);
        write_int_tag(out, b"t", i32::from(tick.delay));
        write_int_tag(out, b"p", tick.priority as i32);
        let loc = tick.value.to_resource_location();
        write_ascii_string_tag(out, b"i", &loc);
        out.put_u8(END_ID);
    }
}

#[expect(clippy::too_many_lines)]
pub fn write_chunk_anvil_bytes(chunk: &ChunkData) -> Bytes {
    let is_light_correct = chunk.light_populated.load(Ordering::Relaxed);

    let light_lock = chunk
        .light_engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let heightmap_lock = chunk
        .heightmap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let block_lock = chunk
        .section
        .block_sections
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let biome_lock = chunk
        .section
        .biome_sections
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let min_section_y = (chunk.section.min_y >> 4) as i8;

    // Pre-size a single buffer large enough for typical Overworld chunks (64–96 KiB) to avoid reallocs.
    let mut out = Vec::with_capacity(96 * 1024);

    // Root named empty-string compound header: TAG_Compound + 0-length name.
    out.put_u8(COMPOUND_ID);
    out.put_u16(0);

    // Emit unmodelled preserved root tags first, filtering out any tag owned by this server so
    // stale preserved values can never shadow or duplicate computed tags.
    {
        let preserved = chunk
            .preserved_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !preserved.is_empty() {
            let mut writer = NbtWriteHelperJava::new(&mut out);
            for (name, tag) in &preserved.child_tags {
                if MODELLED_ROOT_TAGS.contains(&&**name) {
                    continue;
                }
                let _ = writer.write_u8(tag.get_type_id());
                let _ = writer.write_string(name);
                let _ = tag.clone().serialize_data(&mut writer);
            }
        }
    }

    write_int_tag(&mut out, b"DataVersion", WORLD_DATA_VERSION);
    write_int_tag(&mut out, b"xPos", chunk.x);
    write_int_tag(&mut out, b"zPos", chunk.z);
    write_int_tag(
        &mut out,
        b"yPos",
        section_coords::block_to_section(chunk.section.min_y),
    );

    let status_str = match chunk.status {
        ChunkStatus::Empty => "minecraft:empty",
        ChunkStatus::StructureStarts => "minecraft:structure_starts",
        ChunkStatus::StructureReferences => "minecraft:structure_references",
        ChunkStatus::Biomes => "minecraft:biomes",
        ChunkStatus::Terrain => "minecraft:terrain",
        ChunkStatus::Features => "minecraft:features",
        ChunkStatus::InitializeLight => "minecraft:initialize_light",
        ChunkStatus::Light => "minecraft:light",
        ChunkStatus::Spawn => "minecraft:spawn",
        ChunkStatus::Full => "minecraft:full",
    };
    write_ascii_string_tag(&mut out, b"Status", status_str);

    // Heightmaps compound
    write_tag_header(&mut out, COMPOUND_ID, b"Heightmaps");
    if let Some(ref arr) = heightmap_lock.world_surface {
        write_long_array_tag(&mut out, b"WORLD_SURFACE", arr);
    }
    if let Some(ref arr) = heightmap_lock.motion_blocking {
        write_long_array_tag(&mut out, b"MOTION_BLOCKING", arr);
    }
    if let Some(ref arr) = heightmap_lock.motion_blocking_no_leaves {
        write_long_array_tag(&mut out, b"MOTION_BLOCKING_NO_LEAVES", arr);
    }
    out.put_u8(END_ID);

    // sections list
    write_tag_header(&mut out, LIST_ID, b"sections");
    if chunk.section.count == 0 {
        out.put_u8(END_ID);
        out.put_i32(0);
    } else {
        out.put_u8(COMPOUND_ID);
        out.put_i32(chunk.section.count as i32);
        for i in 0..chunk.section.count {
            let y_val = i as i8 + min_section_y;
            write_byte_tag(&mut out, b"Y", y_val);

            write_tag_header(&mut out, COMPOUND_ID, b"block_states");
            block_lock[i].write_anvil_nbt(&mut out);
            out.put_u8(END_ID);

            write_tag_header(&mut out, COMPOUND_ID, b"biomes");
            biome_lock[i].write_anvil_nbt(&mut out);
            out.put_u8(END_ID);

            if let Some(light_data) = light_lock
                .block_light
                .get(i)
                .and_then(LightContainer::as_bytes_if_nonzero)
            {
                write_tag_header(&mut out, BYTE_ARRAY_ID, b"BlockLight");
                out.put_i32(light_data.len() as i32);
                out.extend_from_slice(light_data);
            }

            if let Some(light_data) = light_lock
                .sky_light
                .get(i)
                .and_then(LightContainer::as_bytes_if_nonzero)
            {
                write_tag_header(&mut out, BYTE_ARRAY_ID, b"SkyLight");
                out.put_i32(light_data.len() as i32);
                out.extend_from_slice(light_data);
            }

            out.put_u8(END_ID);
        }
    }

    drop(biome_lock);
    drop(block_lock);
    drop(heightmap_lock);
    drop(light_lock);

    let block_ticks = chunk.block_ticks.to_vec();
    write_scheduled_ticks_nbt(&mut out, b"block_ticks", &block_ticks);

    let fluid_ticks = chunk.fluid_ticks.to_vec();
    write_scheduled_ticks_nbt(&mut out, b"fluid_ticks", &fluid_ticks);

    // block_entities list
    {
        let entities_guard = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        write_tag_header(&mut out, LIST_ID, b"block_entities");
        if entities_guard.is_empty() {
            out.put_u8(END_ID);
            out.put_i32(0);
        } else {
            out.put_u8(COMPOUND_ID);
            out.put_i32(entities_guard.len() as i32);
            let mut writer = NbtWriteHelperJava::new(&mut out);
            for entity_comp in entities_guard.values() {
                let _ = entity_comp.clone().serialize_content(&mut writer);
            }
        }
    }

    write_byte_tag(&mut out, b"isLightOn", i8::from(is_light_correct));
    write_long_tag(
        &mut out,
        b"InhabitedTime",
        chunk.inhabited_time.load(Ordering::Relaxed) as i64,
    );

    {
        let custom_data = chunk
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !custom_data.is_empty() {
            write_tag_header(&mut out, COMPOUND_ID, b"PumpkinCustomData");
            let mut writer = NbtWriteHelperJava::new(&mut out);
            let _ = custom_data.clone().serialize_content(&mut writer);
        }
    }

    // End root compound
    out.put_u8(END_ID);
    out.into()
}
