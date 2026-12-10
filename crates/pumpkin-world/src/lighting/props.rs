use std::sync::LazyLock;

use pumpkin_data::BlockStateId;

/// Bitmask for `LIGHT_META`: raw `opacity` (`0..=15`) in bits `0..4`.
pub const META_RAW_OPACITY_MASK: u8 = 0x0F;
/// Bitflag in `LIGHT_META`: `state.can_occlude()`.
pub const META_CAN_OCCLUDE: u8 = 1 << 4;
/// Bitflag in `LIGHT_META`: `state.is_solid_render()`.
pub const META_SOLID_RENDER: u8 = 1 << 5;
/// Bitflag in `LIGHT_META`: `eff_opacity >= 15 || state.is_solid_render()`.
pub const META_BLOCKS_SKY: u8 = 1 << 6;

/// L1-resident 1-byte-per-state lighting LUT indexed by `BlockStateId::as_u16()`.
///
/// Sized to the full `u16` domain (`65_536` bytes; only the active `0..BlockStateId::COUNT`
/// prefix is ever touched in cache) so `lookup_props` compiles to a single bounds-check-free load.
///
/// Layout:
/// - bits `0..4`: `luminance` (`0..=15`)
/// - bits `4..8`: `effective_opacity` (`0..=15`), where `can_occlude` forces opacity >= 1.
static LIGHT_PROPS: LazyLock<Box<[u8; 65_536]>> = LazyLock::new(|| {
    let mut table = Box::new([0u8; 65_536]);
    for raw in 0..BlockStateId::COUNT {
        if let Some(id) = BlockStateId::new(raw) {
            let state = id.to_state();
            let lum = state.luminance.min(15);
            let eff_op = if state.can_occlude() {
                state.opacity.clamp(1, 15)
            } else {
                state.opacity.min(15)
            };
            table[usize::from(raw)] = (eff_op << 4) | lum;
        }
    }
    table
});

/// Secondary 1-byte-per-state lighting metadata LUT for sky-blocking and property-diff checks.
static LIGHT_META: LazyLock<Box<[u8; 65_536]>> = LazyLock::new(|| {
    let mut table = Box::new([0u8; 65_536]);
    for raw in 0..BlockStateId::COUNT {
        if let Some(id) = BlockStateId::new(raw) {
            let state = id.to_state();
            let raw_op = state.opacity.min(15);
            let can_occlude = state.can_occlude();
            let solid_render = state.is_solid_render();
            let eff_op = if can_occlude { raw_op.max(1) } else { raw_op };
            let mut flags = raw_op;
            if can_occlude {
                flags |= META_CAN_OCCLUDE;
            }
            if solid_render {
                flags |= META_SOLID_RENDER;
            }
            if eff_op >= 15 || solid_render {
                flags |= META_BLOCKS_SKY;
            }
            table[usize::from(raw)] = flags;
        }
    }
    table
});

/// Returns the L1-resident packed lighting LUT (`(eff_opacity << 4) | luminance`).
#[inline]
#[must_use]
pub fn light_props_table() -> &'static [u8; 65_536] {
    &LIGHT_PROPS
}

/// Returns the secondary lighting metadata LUT.
#[inline]
#[must_use]
pub fn light_meta_table() -> &'static [u8; 65_536] {
    &LIGHT_META
}

/// Unpacks light emission (`0..=15`) from a `LIGHT_PROPS` byte.
#[inline]
#[must_use]
pub const fn unpack_luminance(packed: u8) -> u8 {
    packed & 0x0F
}

/// Unpacks effective opacity (`0..=15`, with `can_occlude` forcing >= 1) from a `LIGHT_PROPS` byte.
#[inline]
#[must_use]
pub const fn unpack_eff_opacity(packed: u8) -> u8 {
    packed >> 4
}

/// Unpacks block-light attenuation (`1..=15`) from a `LIGHT_PROPS` byte.
#[inline]
#[must_use]
pub const fn unpack_block_opacity(packed: u8) -> u8 {
    let op = packed >> 4;
    if op == 0 { 1 } else { op }
}

/// Looks up the packed `LIGHT_PROPS` byte for `id` with zero bounds check.
#[inline]
#[must_use]
pub const fn lookup_props(table: &[u8; 65_536], id: BlockStateId) -> u8 {
    table[id.as_u16() as usize]
}

/// Looks up the packed `LIGHT_PROPS` byte for `id`.
#[inline]
#[must_use]
pub fn light_props(id: BlockStateId) -> u8 {
    lookup_props(&LIGHT_PROPS, id)
}

/// Looks up the `LIGHT_META` byte for `id`.
#[inline]
#[must_use]
pub fn light_meta(id: BlockStateId) -> u8 {
    LIGHT_META[id.as_u16() as usize]
}

/// Returns block light emission (`0..=15`) for `id`.
#[inline]
#[must_use]
pub fn luminance(id: BlockStateId) -> u8 {
    unpack_luminance(light_props(id))
}

/// Returns effective light opacity (`0..=15`) for `id`.
#[inline]
#[must_use]
pub fn eff_opacity(id: BlockStateId) -> u8 {
    unpack_eff_opacity(light_props(id))
}

/// Returns whether `id` completely blocks skylight (`eff_opacity >= 15 || is_solid_render`).
#[inline]
#[must_use]
pub fn blocks_sky(id: BlockStateId) -> bool {
    (light_meta(id) & META_BLOCKS_SKY) != 0
}
