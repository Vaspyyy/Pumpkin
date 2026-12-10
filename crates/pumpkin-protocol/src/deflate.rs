//! High-throughput whole-packet zlib compression and decompression.
//!
//! Uses a hybrid codec selected by real-chunk profiling:
//! - **Compression** (`ZlibCompressor`): `flate2` (`zlib-rs` AVX2), which is ~30% faster than
//!   `libdeflate` at Minecraft's default level 4 with equivalent compressed size.
//! - **Decompression** (`ZlibDecompressor`): system `libdeflate` (detected via `pkg-config`),
//!   delivering ~3.6 GB/s single-shot exact-length zlib inflation with zero heap allocations
//!   (falls back transparently to `flate2` when `libdeflate` is not installed).

use flate2::{Compress, Compression, FlushCompress, Status};

/// Returns `"libdeflate"` when native `libdeflate` decompression is active, or `"flate2"` otherwise.
#[must_use]
pub const fn backend_name() -> &'static str {
    #[cfg(pumpkin_libdeflate)]
    {
        "libdeflate"
    }
    #[cfg(not(pumpkin_libdeflate))]
    {
        "flate2"
    }
}

/// Reusable single-shot zlib compressor backed by `zlib-rs` (`flate2`).
pub struct ZlibCompressor {
    inner: Compress,
    level: u32,
}

impl ZlibCompressor {
    /// Creates a new reusable zlib compressor at `level` (clamped to `0..=9`).
    #[must_use]
    pub fn new(level: u32) -> Self {
        let clamped = level.min(9);
        Self {
            inner: Compress::new(Compression::new(clamped), true),
            level: clamped,
        }
    }

    #[inline]
    #[must_use]
    pub const fn level(&self) -> u32 {
        self.level
    }

    /// Compresses `input` as a complete zlib stream directly into `out`, replacing its contents.
    pub fn compress_into(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
        out.clear();
        let hint = input
            .len()
            .saturating_add(input.len() / 16)
            .saturating_add(64);
        let cap = out.capacity();
        if hint > cap {
            out.reserve(hint - cap);
        }
        self.inner.reset();
        let status = self
            .inner
            .compress_vec(input, out, FlushCompress::Finish)
            .map_err(|err| err.to_string())?;
        if !matches!(status, Status::StreamEnd) {
            return Err(format!("Unexpected compressor status: {status:?}"));
        }
        Ok(())
    }
}

#[cfg(pumpkin_libdeflate)]
mod imp {
    use std::ffi::{c_int, c_void};
    use std::ptr::NonNull;

    #[repr(C)]
    struct LibdeflateDecompressor {
        _private: [u8; 0],
    }

    const LIBDEFLATE_SUCCESS: c_int = 0;
    const LIBDEFLATE_BAD_DATA: c_int = 1;
    const LIBDEFLATE_SHORT_OUTPUT: c_int = 2;
    const LIBDEFLATE_INSUFFICIENT_SPACE: c_int = 3;

    unsafe extern "C" {
        fn libdeflate_alloc_decompressor() -> *mut LibdeflateDecompressor;
        fn libdeflate_zlib_decompress(
            decompressor: *mut LibdeflateDecompressor,
            in_buf: *const c_void,
            in_nbytes: usize,
            out_buf: *mut c_void,
            out_nbytes_avail: usize,
            actual_out_nbytes_ret: *mut usize,
        ) -> c_int;
        fn libdeflate_free_decompressor(decompressor: *mut LibdeflateDecompressor);
    }

    /// Reusable single-shot zlib decompressor backed by native `libdeflate`.
    pub struct ZlibDecompressor {
        ptr: NonNull<LibdeflateDecompressor>,
    }

    // SAFETY: `libdeflate_decompressor` has no thread affinity and requires `&mut self` to mutate.
    unsafe impl Send for ZlibDecompressor {}
    // SAFETY: no `&self` method dereferences `ptr`; all C calls require exclusive `&mut self`.
    unsafe impl Sync for ZlibDecompressor {}

    impl Drop for ZlibDecompressor {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` was allocated by `libdeflate_alloc_decompressor` and is freed once.
            unsafe { libdeflate_free_decompressor(self.ptr.as_ptr()) };
        }
    }

    impl Default for ZlibDecompressor {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ZlibDecompressor {
        #[must_use]
        pub fn new() -> Self {
            // SAFETY: FFI constructor returning a heap-allocated opaque decompressor.
            let raw = unsafe { libdeflate_alloc_decompressor() };
            let ptr = NonNull::new(raw).unwrap_or_else(|| {
                std::alloc::handle_alloc_error(std::alloc::Layout::new::<usize>())
            });
            Self { ptr }
        }

        /// Decompresses a complete zlib stream of known exact length `expected_len` into `out`.
        ///
        /// Fails if the stream is corrupt, shorter than `expected_len`, or longer than `expected_len`.
        pub fn decompress_exact(
            &mut self,
            input: &[u8],
            out: &mut Vec<u8>,
            expected_len: usize,
        ) -> Result<(), String> {
            out.clear();
            out.reserve(expected_len);
            // Passing `NULL` for `actual_out_nbytes_ret` instructs libdeflate to verify the
            // decompressed length matches `expected_len` exactly.
            // SAFETY: `out` has at least `expected_len` spare bytes; `self.ptr` is exclusively borrowed.
            let res = unsafe {
                libdeflate_zlib_decompress(
                    self.ptr.as_ptr(),
                    input.as_ptr().cast::<c_void>(),
                    input.len(),
                    out.as_mut_ptr().cast::<c_void>(),
                    expected_len,
                    std::ptr::null_mut(),
                )
            };
            match res {
                LIBDEFLATE_SUCCESS => {
                    // SAFETY: `LIBDEFLATE_SUCCESS` with NULL `actual_out_nbytes_ret` guarantees
                    // exactly `expected_len` bytes were initialized at `out.as_mut_ptr()`.
                    unsafe { out.set_len(expected_len) };
                    Ok(())
                }
                LIBDEFLATE_SHORT_OUTPUT => Err(format!(
                    "Declared decompressed length {expected_len} but stream decoded fewer bytes"
                )),
                LIBDEFLATE_INSUFFICIENT_SPACE => Err(format!(
                    "Decompressed stream exceeded declared length {expected_len}"
                )),
                LIBDEFLATE_BAD_DATA => Err("Corrupt or invalid zlib stream".to_string()),
                code => Err(format!("Unexpected libdeflate error code: {code}")),
            }
        }
    }
}

#[cfg(not(pumpkin_libdeflate))]
mod imp {
    use flate2::{Decompress, FlushDecompress, Status};

    /// Reusable single-shot zlib decompressor backed by `flate2`.
    pub struct ZlibDecompressor {
        inner: Decompress,
    }

    impl Default for ZlibDecompressor {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ZlibDecompressor {
        #[must_use]
        pub fn new() -> Self {
            Self {
                inner: Decompress::new(true),
            }
        }

        pub fn decompress_exact(
            &mut self,
            input: &[u8],
            out: &mut Vec<u8>,
            expected_len: usize,
        ) -> Result<(), String> {
            let max_out = expected_len.saturating_add(1);
            if out.len() < max_out {
                out.resize(max_out, 0);
            }
            self.inner.reset(true);
            let mut in_offset = 0usize;
            let mut out_offset = 0usize;
            loop {
                let before_in = self.inner.total_in();
                let before_out = self.inner.total_out();
                let status = self
                    .inner
                    .decompress(
                        &input[in_offset..],
                        &mut out[out_offset..max_out],
                        FlushDecompress::None,
                    )
                    .map_err(|err| err.to_string())?;
                in_offset += (self.inner.total_in() - before_in) as usize;
                let produced = (self.inner.total_out() - before_out) as usize;
                out_offset += produced;
                if out_offset > expected_len {
                    break;
                }
                match status {
                    Status::StreamEnd => break,
                    Status::Ok | Status::BufError => {
                        if in_offset >= input.len() && produced == 0 {
                            return Err("Unexpected EOF while decompressing packet".to_string());
                        }
                    }
                }
            }
            if out_offset != expected_len {
                return Err(format!(
                    "Declared decompressed length {expected_len} but decoded {out_offset} bytes"
                ));
            }
            out.truncate(expected_len);
            Ok(())
        }
    }
}

pub use imp::ZlibDecompressor;

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};

    use super::*;

    #[test]
    fn zlib_roundtrip_and_flate2_interop() {
        let payloads: [Vec<u8>; 4] = [
            Vec::new(),
            b"hello minecraft".to_vec(),
            vec![0x42u8; 65_536],
            (0..8_192)
                .map(|i| ((i * 251 + (i >> 3) * 17) & 0xFF) as u8)
                .collect(),
        ];

        let mut dec = ZlibDecompressor::new();
        let mut comp_buf = Vec::new();
        let mut out_buf = Vec::new();

        for level in [0u32, 1, 4, 6, 9] {
            let mut comp = ZlibCompressor::new(level);
            for payload in &payloads {
                comp.compress_into(payload, &mut comp_buf)
                    .expect("compress_into");

                // Decode with our ZlibDecompressor.
                dec.decompress_exact(&comp_buf, &mut out_buf, payload.len())
                    .expect("decompress_exact");
                assert_eq!(&out_buf, payload);

                // Cross-check with flate2::read::ZlibDecoder.
                let mut flate_out = Vec::new();
                ZlibDecoder::new(comp_buf.as_slice())
                    .read_to_end(&mut flate_out)
                    .expect("flate2 decode");
                assert_eq!(&flate_out, payload);

                // Cross-check flate2 encode -> our ZlibDecompressor.
                let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(level.min(9)));
                enc.write_all(payload).expect("flate2 write");
                let flate_compressed = enc.finish().expect("flate2 finish");
                dec.decompress_exact(&flate_compressed, &mut out_buf, payload.len())
                    .expect("decompress flate2 stream");
                assert_eq!(&out_buf, payload);
            }
        }
    }

    #[test]
    fn zlib_decompressor_rejects_mismatched_length_and_corruption() {
        let payload = b"minecraft protocol compression verification payload".repeat(8);
        let mut comp = ZlibCompressor::new(4);
        let mut comp_buf = Vec::new();
        comp.compress_into(&payload, &mut comp_buf)
            .expect("compress");

        let mut dec = ZlibDecompressor::new();
        let mut out = Vec::new();

        assert!(
            dec.decompress_exact(&comp_buf, &mut out, payload.len() - 1)
                .is_err()
        );
        assert!(
            dec.decompress_exact(&comp_buf, &mut out, payload.len() + 1)
                .is_err()
        );
        assert!(
            dec.decompress_exact(&[0xFF, 0x00, 0x12, 0x34], &mut out, 10)
                .is_err()
        );
    }
}
