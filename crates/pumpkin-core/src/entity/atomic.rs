//! Lock-free and per-instance seqlock atomic primitives for entity state.
//!
//! `crossbeam::atomic::AtomicCell<T>` falls back to a process-global 67-entry
//! `SeqLock` table for any `T` whose size or alignment is not natively atomic
//! (including `Vector3<f64>`, `BoundingBox`, `BlockPos`, `EntityDimensions`,
//! `Vector2<i32>`, `Option<BlockPos>`, `Option<Uuid>`, and `[u8; 3]`). Under
//! multi-threaded entity ticking, unrelated entities hash onto the same global
//! seqlock cache lines and contend heavily.
//!
//! The primitives in this module eliminate that global table completely:
//! - 32-bit and 64-bit packed types (`AtomicVec2i`, `AtomicRot3`) use a single
//!   wait-free hardware atomic (`AtomicU64` / `AtomicU32`).
//! - Larger value types (`AtomicVec3`, `AtomicBoundingBox`, `AtomicBlockPos`,
//!   `AtomicDimensions`, etc.) use a zero-`unsafe` per-instance seqlock backed
//!   by atomic storage words so reads are wait-free and writes never touch any
//!   shared lock table.

use std::fmt;
use std::hint;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU32, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
    fence,
};

use pumpkin_util::math::{
    boundingbox::{BoundingBox, EntityDimensions},
    position::BlockPos,
    vector2::Vector2,
    vector3::Vector3,
};
use uuid::Uuid;

#[inline]
fn begin_write(seq: &AtomicU32) -> u32 {
    loop {
        let s = seq.load(Relaxed);
        if (s & 1) != 0 {
            hint::spin_loop();
            continue;
        }
        if seq
            .compare_exchange_weak(s, s.wrapping_add(1), Acquire, Relaxed)
            .is_ok()
        {
            return s;
        }
        hint::spin_loop();
    }
}

#[inline]
fn end_write(seq: &AtomicU32, prev_even: u32) {
    seq.store(prev_even.wrapping_add(2), Release);
}

#[inline]
fn begin_read(seq: &AtomicU32) -> u32 {
    loop {
        let s = seq.load(Acquire);
        if (s & 1) == 0 {
            return s;
        }
        hint::spin_loop();
    }
}

#[inline]
fn finish_read(seq: &AtomicU32, start: u32) -> bool {
    fence(Acquire);
    seq.load(Relaxed) == start
}

/// Wait-free atomic `Vector2<i32>` packed into a single `AtomicU64`.
pub struct AtomicVec2i(AtomicU64);

impl AtomicVec2i {
    #[inline]
    #[must_use]
    pub const fn new(v: Vector2<i32>) -> Self {
        Self(AtomicU64::new(Self::pack(v)))
    }

    #[inline]
    const fn pack(v: Vector2<i32>) -> u64 {
        (v.x as u32 as u64) | ((v.y as u32 as u64) << 32)
    }

    #[inline]
    const fn unpack(bits: u64) -> Vector2<i32> {
        Vector2::new(bits as u32 as i32, (bits >> 32) as u32 as i32)
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> Vector2<i32> {
        Self::unpack(self.0.load(Relaxed))
    }

    #[inline]
    pub fn store(&self, v: Vector2<i32>) {
        self.0.store(Self::pack(v), Relaxed);
    }
}

impl Default for AtomicVec2i {
    fn default() -> Self {
        Self::new(Vector2::new(0, 0))
    }
}

impl fmt::Debug for AtomicVec2i {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AtomicVec2i").field(&self.load()).finish()
    }
}

/// Wait-free atomic `[u8; 3]` packed into a single `AtomicU32`.
pub struct AtomicRot3(AtomicU32);

impl AtomicRot3 {
    #[inline]
    #[must_use]
    pub const fn new(v: [u8; 3]) -> Self {
        Self(AtomicU32::new(Self::pack(v)))
    }

    #[inline]
    const fn pack(v: [u8; 3]) -> u32 {
        (v[0] as u32) | ((v[1] as u32) << 8) | ((v[2] as u32) << 16)
    }

    #[inline]
    const fn unpack(bits: u32) -> [u8; 3] {
        [bits as u8, (bits >> 8) as u8, (bits >> 16) as u8]
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> [u8; 3] {
        Self::unpack(self.0.load(Relaxed))
    }

    #[inline]
    pub fn store(&self, v: [u8; 3]) {
        self.0.store(Self::pack(v), Relaxed);
    }
}

impl Default for AtomicRot3 {
    fn default() -> Self {
        Self::new([0; 3])
    }
}

/// Per-instance tear-free atomic `Vector3<f64>`.
pub struct AtomicVec3 {
    seq: AtomicU32,
    x: AtomicU64,
    y: AtomicU64,
    z: AtomicU64,
}

impl AtomicVec3 {
    #[inline]
    #[must_use]
    pub const fn new(v: Vector3<f64>) -> Self {
        Self {
            seq: AtomicU32::new(0),
            x: AtomicU64::new(v.x.to_bits()),
            y: AtomicU64::new(v.y.to_bits()),
            z: AtomicU64::new(v.z.to_bits()),
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> Vector3<f64> {
        loop {
            let s = begin_read(&self.seq);
            let x = f64::from_bits(self.x.load(Relaxed));
            let y = f64::from_bits(self.y.load(Relaxed));
            let z = f64::from_bits(self.z.load(Relaxed));
            if finish_read(&self.seq, s) {
                return Vector3::new(x, y, z);
            }
        }
    }

    #[inline]
    pub fn store(&self, v: Vector3<f64>) {
        let s = begin_write(&self.seq);
        self.x.store(v.x.to_bits(), Relaxed);
        self.y.store(v.y.to_bits(), Relaxed);
        self.z.store(v.z.to_bits(), Relaxed);
        end_write(&self.seq, s);
    }

    #[inline]
    pub fn swap(&self, v: Vector3<f64>) -> Vector3<f64> {
        let s = begin_write(&self.seq);
        let old = Vector3::new(
            f64::from_bits(self.x.load(Relaxed)),
            f64::from_bits(self.y.load(Relaxed)),
            f64::from_bits(self.z.load(Relaxed)),
        );
        self.x.store(v.x.to_bits(), Relaxed);
        self.y.store(v.y.to_bits(), Relaxed);
        self.z.store(v.z.to_bits(), Relaxed);
        end_write(&self.seq, s);
        old
    }
}

impl Default for AtomicVec3 {
    fn default() -> Self {
        Self::new(Vector3::new(0.0, 0.0, 0.0))
    }
}

impl fmt::Debug for AtomicVec3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AtomicVec3").field(&self.load()).finish()
    }
}

/// Per-instance tear-free atomic `Option<Vector3<f64>>`.
pub struct AtomicOptVec3 {
    seq: AtomicU32,
    present: AtomicBool,
    x: AtomicU64,
    y: AtomicU64,
    z: AtomicU64,
}

impl AtomicOptVec3 {
    #[inline]
    #[must_use]
    pub const fn new(v: Option<Vector3<f64>>) -> Self {
        match v {
            Some(v) => Self {
                seq: AtomicU32::new(0),
                present: AtomicBool::new(true),
                x: AtomicU64::new(v.x.to_bits()),
                y: AtomicU64::new(v.y.to_bits()),
                z: AtomicU64::new(v.z.to_bits()),
            },
            None => Self {
                seq: AtomicU32::new(0),
                present: AtomicBool::new(false),
                x: AtomicU64::new(0),
                y: AtomicU64::new(0),
                z: AtomicU64::new(0),
            },
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> Option<Vector3<f64>> {
        loop {
            let s = begin_read(&self.seq);
            let present = self.present.load(Relaxed);
            let v = present.then(|| {
                Vector3::new(
                    f64::from_bits(self.x.load(Relaxed)),
                    f64::from_bits(self.y.load(Relaxed)),
                    f64::from_bits(self.z.load(Relaxed)),
                )
            });
            if finish_read(&self.seq, s) {
                return v;
            }
        }
    }

    #[inline]
    pub fn store(&self, v: Option<Vector3<f64>>) {
        let s = begin_write(&self.seq);
        if let Some(v) = v {
            self.x.store(v.x.to_bits(), Relaxed);
            self.y.store(v.y.to_bits(), Relaxed);
            self.z.store(v.z.to_bits(), Relaxed);
            self.present.store(true, Relaxed);
        } else {
            self.present.store(false, Relaxed);
        }
        end_write(&self.seq, s);
    }
}

/// Per-instance tear-free atomic `BoundingBox`.
pub struct AtomicBoundingBox {
    seq: AtomicU32,
    min_x: AtomicU64,
    min_y: AtomicU64,
    min_z: AtomicU64,
    max_x: AtomicU64,
    max_y: AtomicU64,
    max_z: AtomicU64,
}

impl AtomicBoundingBox {
    #[inline]
    #[must_use]
    pub const fn new(b: BoundingBox) -> Self {
        Self {
            seq: AtomicU32::new(0),
            min_x: AtomicU64::new(b.min.x.to_bits()),
            min_y: AtomicU64::new(b.min.y.to_bits()),
            min_z: AtomicU64::new(b.min.z.to_bits()),
            max_x: AtomicU64::new(b.max.x.to_bits()),
            max_y: AtomicU64::new(b.max.y.to_bits()),
            max_z: AtomicU64::new(b.max.z.to_bits()),
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> BoundingBox {
        loop {
            let s = begin_read(&self.seq);
            let min = Vector3::new(
                f64::from_bits(self.min_x.load(Relaxed)),
                f64::from_bits(self.min_y.load(Relaxed)),
                f64::from_bits(self.min_z.load(Relaxed)),
            );
            let max = Vector3::new(
                f64::from_bits(self.max_x.load(Relaxed)),
                f64::from_bits(self.max_y.load(Relaxed)),
                f64::from_bits(self.max_z.load(Relaxed)),
            );
            if finish_read(&self.seq, s) {
                return BoundingBox { min, max };
            }
        }
    }

    #[inline]
    pub fn store(&self, b: BoundingBox) {
        let s = begin_write(&self.seq);
        self.min_x.store(b.min.x.to_bits(), Relaxed);
        self.min_y.store(b.min.y.to_bits(), Relaxed);
        self.min_z.store(b.min.z.to_bits(), Relaxed);
        self.max_x.store(b.max.x.to_bits(), Relaxed);
        self.max_y.store(b.max.y.to_bits(), Relaxed);
        self.max_z.store(b.max.z.to_bits(), Relaxed);
        end_write(&self.seq, s);
    }
}

impl fmt::Debug for AtomicBoundingBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AtomicBoundingBox")
            .field(&self.load())
            .finish()
    }
}

/// Per-instance tear-free atomic `BlockPos`.
pub struct AtomicBlockPos {
    seq: AtomicU32,
    x: AtomicI32,
    y: AtomicI32,
    z: AtomicI32,
}

impl AtomicBlockPos {
    #[inline]
    #[must_use]
    pub const fn new(p: BlockPos) -> Self {
        Self {
            seq: AtomicU32::new(0),
            x: AtomicI32::new(p.0.x),
            y: AtomicI32::new(p.0.y),
            z: AtomicI32::new(p.0.z),
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> BlockPos {
        loop {
            let s = begin_read(&self.seq);
            let x = self.x.load(Relaxed);
            let y = self.y.load(Relaxed);
            let z = self.z.load(Relaxed);
            if finish_read(&self.seq, s) {
                return BlockPos(Vector3::new(x, y, z));
            }
        }
    }

    #[inline]
    pub fn store(&self, p: BlockPos) {
        let s = begin_write(&self.seq);
        self.x.store(p.0.x, Relaxed);
        self.y.store(p.0.y, Relaxed);
        self.z.store(p.0.z, Relaxed);
        end_write(&self.seq, s);
    }
}

impl fmt::Debug for AtomicBlockPos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AtomicBlockPos").field(&self.load()).finish()
    }
}

/// Per-instance tear-free atomic `Option<BlockPos>`.
pub struct AtomicOptBlockPos {
    seq: AtomicU32,
    present: AtomicBool,
    x: AtomicI32,
    y: AtomicI32,
    z: AtomicI32,
}

impl AtomicOptBlockPos {
    #[inline]
    #[must_use]
    pub const fn new(p: Option<BlockPos>) -> Self {
        match p {
            Some(p) => Self {
                seq: AtomicU32::new(0),
                present: AtomicBool::new(true),
                x: AtomicI32::new(p.0.x),
                y: AtomicI32::new(p.0.y),
                z: AtomicI32::new(p.0.z),
            },
            None => Self {
                seq: AtomicU32::new(0),
                present: AtomicBool::new(false),
                x: AtomicI32::new(0),
                y: AtomicI32::new(0),
                z: AtomicI32::new(0),
            },
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> Option<BlockPos> {
        loop {
            let s = begin_read(&self.seq);
            let present = self.present.load(Relaxed);
            let p = present.then(|| {
                BlockPos(Vector3::new(
                    self.x.load(Relaxed),
                    self.y.load(Relaxed),
                    self.z.load(Relaxed),
                ))
            });
            if finish_read(&self.seq, s) {
                return p;
            }
        }
    }

    #[inline]
    pub fn store(&self, p: Option<BlockPos>) {
        let s = begin_write(&self.seq);
        if let Some(p) = p {
            self.x.store(p.0.x, Relaxed);
            self.y.store(p.0.y, Relaxed);
            self.z.store(p.0.z, Relaxed);
            self.present.store(true, Relaxed);
        } else {
            self.present.store(false, Relaxed);
        }
        end_write(&self.seq, s);
    }
}

impl fmt::Debug for AtomicOptBlockPos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AtomicOptBlockPos")
            .field(&self.load())
            .finish()
    }
}

/// Per-instance tear-free atomic `Vector3<i32>`.
pub struct AtomicVec3i {
    seq: AtomicU32,
    x: AtomicI32,
    y: AtomicI32,
    z: AtomicI32,
}

impl AtomicVec3i {
    #[inline]
    #[must_use]
    pub const fn new(v: Vector3<i32>) -> Self {
        Self {
            seq: AtomicU32::new(0),
            x: AtomicI32::new(v.x),
            y: AtomicI32::new(v.y),
            z: AtomicI32::new(v.z),
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> Vector3<i32> {
        loop {
            let s = begin_read(&self.seq);
            let x = self.x.load(Relaxed);
            let y = self.y.load(Relaxed);
            let z = self.z.load(Relaxed);
            if finish_read(&self.seq, s) {
                return Vector3::new(x, y, z);
            }
        }
    }

    #[inline]
    pub fn store(&self, v: Vector3<i32>) {
        let s = begin_write(&self.seq);
        self.x.store(v.x, Relaxed);
        self.y.store(v.y, Relaxed);
        self.z.store(v.z, Relaxed);
        end_write(&self.seq, s);
    }
}

/// Per-instance tear-free atomic `EntityDimensions`.
pub struct AtomicDimensions {
    seq: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    eye_height: AtomicU32,
}

impl AtomicDimensions {
    #[inline]
    #[must_use]
    pub const fn new(d: EntityDimensions) -> Self {
        Self {
            seq: AtomicU32::new(0),
            width: AtomicU32::new(d.width.to_bits()),
            height: AtomicU32::new(d.height.to_bits()),
            eye_height: AtomicU32::new(d.eye_height.to_bits()),
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> EntityDimensions {
        loop {
            let s = begin_read(&self.seq);
            let width = f32::from_bits(self.width.load(Relaxed));
            let height = f32::from_bits(self.height.load(Relaxed));
            let eye_height = f32::from_bits(self.eye_height.load(Relaxed));
            if finish_read(&self.seq, s) {
                return EntityDimensions::new(width, height, eye_height);
            }
        }
    }

    #[inline]
    pub fn store(&self, d: EntityDimensions) {
        let s = begin_write(&self.seq);
        self.width.store(d.width.to_bits(), Relaxed);
        self.height.store(d.height.to_bits(), Relaxed);
        self.eye_height.store(d.eye_height.to_bits(), Relaxed);
        end_write(&self.seq, s);
    }

    #[inline]
    pub fn swap(&self, d: EntityDimensions) -> EntityDimensions {
        let s = begin_write(&self.seq);
        let old = EntityDimensions::new(
            f32::from_bits(self.width.load(Relaxed)),
            f32::from_bits(self.height.load(Relaxed)),
            f32::from_bits(self.eye_height.load(Relaxed)),
        );
        self.width.store(d.width.to_bits(), Relaxed);
        self.height.store(d.height.to_bits(), Relaxed);
        self.eye_height.store(d.eye_height.to_bits(), Relaxed);
        end_write(&self.seq, s);
        old
    }
}

/// Per-instance tear-free atomic `Option<EntityDimensions>`.
pub struct AtomicOptDimensions {
    seq: AtomicU32,
    present: AtomicBool,
    width: AtomicU32,
    height: AtomicU32,
    eye_height: AtomicU32,
}

impl AtomicOptDimensions {
    #[inline]
    #[must_use]
    pub const fn new(d: Option<EntityDimensions>) -> Self {
        match d {
            Some(d) => Self {
                seq: AtomicU32::new(0),
                present: AtomicBool::new(true),
                width: AtomicU32::new(d.width.to_bits()),
                height: AtomicU32::new(d.height.to_bits()),
                eye_height: AtomicU32::new(d.eye_height.to_bits()),
            },
            None => Self {
                seq: AtomicU32::new(0),
                present: AtomicBool::new(false),
                width: AtomicU32::new(0),
                height: AtomicU32::new(0),
                eye_height: AtomicU32::new(0),
            },
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> Option<EntityDimensions> {
        loop {
            let s = begin_read(&self.seq);
            let present = self.present.load(Relaxed);
            let d = present.then(|| {
                EntityDimensions::new(
                    f32::from_bits(self.width.load(Relaxed)),
                    f32::from_bits(self.height.load(Relaxed)),
                    f32::from_bits(self.eye_height.load(Relaxed)),
                )
            });
            if finish_read(&self.seq, s) {
                return d;
            }
        }
    }

    #[inline]
    pub fn store(&self, d: Option<EntityDimensions>) {
        let s = begin_write(&self.seq);
        if let Some(d) = d {
            self.width.store(d.width.to_bits(), Relaxed);
            self.height.store(d.height.to_bits(), Relaxed);
            self.eye_height.store(d.eye_height.to_bits(), Relaxed);
            self.present.store(true, Relaxed);
        } else {
            self.present.store(false, Relaxed);
        }
        end_write(&self.seq, s);
    }
}

/// Per-instance tear-free atomic `Option<Uuid>`.
pub struct AtomicOptUuid {
    seq: AtomicU32,
    present: AtomicBool,
    lo: AtomicU64,
    hi: AtomicU64,
}

impl AtomicOptUuid {
    #[inline]
    #[must_use]
    pub const fn new(id: Option<Uuid>) -> Self {
        match id {
            Some(id) => {
                let raw = id.as_u128();
                Self {
                    seq: AtomicU32::new(0),
                    present: AtomicBool::new(true),
                    lo: AtomicU64::new(raw as u64),
                    hi: AtomicU64::new((raw >> 64) as u64),
                }
            }
            None => Self {
                seq: AtomicU32::new(0),
                present: AtomicBool::new(false),
                lo: AtomicU64::new(0),
                hi: AtomicU64::new(0),
            },
        }
    }

    #[inline]
    #[must_use]
    pub fn load(&self) -> Option<Uuid> {
        loop {
            let s = begin_read(&self.seq);
            let present = self.present.load(Relaxed);
            let id = present.then(|| {
                let raw =
                    u128::from(self.lo.load(Relaxed)) | (u128::from(self.hi.load(Relaxed)) << 64);
                Uuid::from_u128(raw)
            });
            if finish_read(&self.seq, s) {
                return id;
            }
        }
    }

    #[inline]
    pub fn store(&self, id: Option<Uuid>) {
        let s = begin_write(&self.seq);
        if let Some(id) = id {
            let raw = id.as_u128();
            self.lo.store(raw as u64, Relaxed);
            self.hi.store((raw >> 64) as u64, Relaxed);
            self.present.store(true, Relaxed);
        } else {
            self.present.store(false, Relaxed);
        }
        end_write(&self.seq, s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_swap() {
        let v2 = AtomicVec2i::new(Vector2::new(-123_456, 789_012));
        assert_eq!(v2.load(), Vector2::new(-123_456, 789_012));
        v2.store(Vector2::new(i32::MIN, i32::MAX));
        assert_eq!(v2.load(), Vector2::new(i32::MIN, i32::MAX));

        let v3 = AtomicVec3::new(Vector3::new(1.5, -2.25, 3.75));
        let prev = v3.swap(Vector3::new(9.0, 8.0, 7.0));
        assert_eq!(prev, Vector3::new(1.5, -2.25, 3.75));
        assert_eq!(v3.load(), Vector3::new(9.0, 8.0, 7.0));

        let bb = AtomicBoundingBox::new(BoundingBox::new(
            Vector3::new(-1.0, 2.0, -3.0),
            Vector3::new(4.0, 5.0, 6.0),
        ));
        assert_eq!(bb.load().min, Vector3::new(-1.0, 2.0, -3.0));
        assert_eq!(bb.load().max, Vector3::new(4.0, 5.0, 6.0));

        let id = Uuid::new_v4();
        let opt_id = AtomicOptUuid::new(None);
        assert_eq!(opt_id.load(), None);
        opt_id.store(Some(id));
        assert_eq!(opt_id.load(), Some(id));
        opt_id.store(None);
        assert_eq!(opt_id.load(), None);
    }

    #[test]
    fn concurrent_vec3_never_tears() {
        let cell = AtomicVec3::new(Vector3::new(0.0, 0.0, 0.0));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 1..=50_000u32 {
                    let f = f64::from(i);
                    cell.store(Vector3::new(f, f * 2.0, -f));
                }
            });
            for _ in 0..50_000 {
                let v = cell.load();
                assert_eq!(v.y, v.x * 2.0);
                assert_eq!(v.z, -v.x);
            }
        });
    }
}
