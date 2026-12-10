//! Hardware-accelerated AES-128-CFB8 encryption and decryption for Minecraft Java Edition.
//!
//! Minecraft encrypts streams with AES-128 in 8-bit CFB mode (`key == iv`).
//! - **Encryption** is inherently serial per stream (`c[i] = p[i] ^ AES(state[i])[0]`), so we keep
//!   all 11 expanded round keys and the 16-byte shift register resident in XMM registers using
//!   inline AES-NI intrinsics (hitting the single-stream silicon latency ceiling).
//! - **Decryption** depends only on the incoming ciphertext (`iv || c[0..i]`), making every byte
//!   independent: we pipeline **8 AES blocks in parallel** across 4 YMM registers via VAES+AVX2
//!   (or 4-way AES-NI on older `x86_64` CPUs), reaching multi-GB/s throughput.
//! - Non-`x86_64` targets and `x86_64` CPUs without AES-NI fall back transparently to `cfb8`.

use aes::cipher::KeyIvInit;

type FallbackEnc = cfb8::Encryptor<aes::Aes128>;
type FallbackDec = cfb8::Decryptor<aes::Aes128>;

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
enum SimdBackend {
    Vaes,
    AesNi,
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn detect_simd_backend() -> Option<SimdBackend> {
    if std::arch::is_x86_feature_detected!("vaes") && std::arch::is_x86_feature_detected!("avx2") {
        Some(SimdBackend::Vaes)
    } else if std::arch::is_x86_feature_detected!("aes")
        && std::arch::is_x86_feature_detected!("sse2")
        && std::arch::is_x86_feature_detected!("sse4.1")
    {
        Some(SimdBackend::AesNi)
    } else {
        None
    }
}

/// Hardware-accelerated AES-128-CFB8 stream encryptor.
pub struct Aes128Cfb8Enc {
    inner: EncInner,
}

enum EncInner {
    #[cfg(target_arch = "x86_64")]
    AesNi {
        round_keys: [[u8; 16]; 11],
        iv: [u8; 16],
    },
    Fallback(Box<FallbackEnc>),
}

/// Hardware-accelerated AES-128-CFB8 stream decryptor.
pub struct Aes128Cfb8Dec {
    inner: DecInner,
}

enum DecInner {
    #[cfg(target_arch = "x86_64")]
    Simd {
        backend: SimdBackend,
        round_keys: [[u8; 16]; 11],
        iv: [u8; 16],
    },
    Fallback(Box<FallbackDec>),
}

impl Aes128Cfb8Enc {
    /// Creates a new AES-128-CFB8 encryptor with the given 16-byte key and IV.
    #[must_use]
    pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        #[cfg(target_arch = "x86_64")]
        if detect_simd_backend().is_some() {
            // SAFETY: AES-NI + SSE2 support was checked via `detect_simd_backend`.
            let round_keys = unsafe { x86::expand_aes128_keys(key) };
            return Self {
                inner: EncInner::AesNi {
                    round_keys,
                    iv: *iv,
                },
            };
        }

        let cipher = FallbackEnc::new(key.into(), iv.into());
        Self {
            inner: EncInner::Fallback(Box::new(cipher)),
        }
    }

    /// Creates a new AES-128-CFB8 encryptor from 16-byte slices.
    pub fn new_from_slices(key: &[u8], iv: &[u8]) -> Result<Self, std::array::TryFromSliceError> {
        let key: &[u8; 16] = key.try_into()?;
        let iv: &[u8; 16] = iv.try_into()?;
        Ok(Self::new(key, iv))
    }

    /// Encrypts `data` in-place, advancing the internal CFB-8 shift register.
    #[inline]
    pub fn encrypt(&mut self, data: &mut [u8]) {
        if data.is_empty() {
            return;
        }
        match &mut self.inner {
            #[cfg(target_arch = "x86_64")]
            EncInner::AesNi { round_keys, iv } => {
                // SAFETY: AES-NI + SSE2 + SSE4.1 verified when constructing `EncInner::AesNi`.
                unsafe { x86::encrypt_aesni(round_keys, iv, data) };
            }
            EncInner::Fallback(cipher) => {
                cipher.encrypt(data);
            }
        }
    }
}

impl Aes128Cfb8Dec {
    /// Creates a new AES-128-CFB8 decryptor with the given 16-byte key and IV.
    #[must_use]
    pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        #[cfg(target_arch = "x86_64")]
        if let Some(backend) = detect_simd_backend() {
            // SAFETY: AES-NI + SSE2 support was checked via `detect_simd_backend`.
            let round_keys = unsafe { x86::expand_aes128_keys(key) };
            return Self {
                inner: DecInner::Simd {
                    backend,
                    round_keys,
                    iv: *iv,
                },
            };
        }

        let cipher = FallbackDec::new(key.into(), iv.into());
        Self {
            inner: DecInner::Fallback(Box::new(cipher)),
        }
    }

    /// Decrypts `data` in-place, advancing the internal CFB-8 shift register.
    #[inline]
    pub fn decrypt(&mut self, data: &mut [u8]) {
        if data.is_empty() {
            return;
        }
        match &mut self.inner {
            #[cfg(target_arch = "x86_64")]
            DecInner::Simd {
                backend,
                round_keys,
                iv,
            } => match backend {
                SimdBackend::Vaes => {
                    // SAFETY: VAES + AVX2 verified when constructing `SimdBackend::Vaes`.
                    unsafe { x86::decrypt_vaes_8x(round_keys, iv, data) };
                }
                SimdBackend::AesNi => {
                    // SAFETY: AES-NI + SSE2 + SSE4.1 verified when constructing `SimdBackend::AesNi`.
                    unsafe { x86::decrypt_aesni_4x(round_keys, iv, data) };
                }
            },
            DecInner::Fallback(cipher) => {
                cipher.decrypt(data);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[expect(
    clippy::cast_ptr_alignment,
    reason = "_mm_loadu_si128 and _mm_storeu_si128 explicitly accept unaligned byte pointers"
)]
mod x86 {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_aesenc_si128, _mm_aesenclast_si128, _mm_aeskeygenassist_si128,
        _mm_cvtsi128_si32, _mm_insert_epi8, _mm_loadu_si128, _mm_shuffle_epi32, _mm_slli_si128,
        _mm_srli_si128, _mm_storeu_si128, _mm_xor_si128, _mm256_aesenc_epi128,
        _mm256_aesenclast_epi128, _mm256_broadcastsi128_si256, _mm256_castsi256_si128,
        _mm256_extracti128_si256, _mm256_set_m128i, _mm256_xor_si256,
    };

    #[inline]
    #[target_feature(enable = "aes,sse2")]
    unsafe fn aes128_expand_step<const RCON: i32>(key: __m128i) -> __m128i {
        let mut t = _mm_aeskeygenassist_si128::<RCON>(key);
        t = _mm_shuffle_epi32::<0xFF>(t);
        let mut k = _mm_xor_si128(key, _mm_slli_si128::<4>(key));
        k = _mm_xor_si128(k, _mm_slli_si128::<4>(k));
        k = _mm_xor_si128(k, _mm_slli_si128::<4>(k));
        _mm_xor_si128(k, t)
    }

    #[target_feature(enable = "aes,sse2")]
    pub unsafe fn expand_aes128_keys(key: &[u8; 16]) -> [[u8; 16]; 11] {
        // SAFETY: `key` is a valid 16-byte array; caller verified AES-NI + SSE2.
        unsafe {
            let k0 = _mm_loadu_si128(key.as_ptr().cast::<__m128i>());
            let k1 = aes128_expand_step::<0x01>(k0);
            let k2 = aes128_expand_step::<0x02>(k1);
            let k3 = aes128_expand_step::<0x04>(k2);
            let k4 = aes128_expand_step::<0x08>(k3);
            let k5 = aes128_expand_step::<0x10>(k4);
            let k6 = aes128_expand_step::<0x20>(k5);
            let k7 = aes128_expand_step::<0x40>(k6);
            let k8 = aes128_expand_step::<0x80>(k7);
            let k9 = aes128_expand_step::<0x1B>(k8);
            let k10 = aes128_expand_step::<0x36>(k9);

            let ks = [k0, k1, k2, k3, k4, k5, k6, k7, k8, k9, k10];
            let mut out = [[0u8; 16]; 11];
            for (dst, &rk) in out.iter_mut().zip(&ks) {
                _mm_storeu_si128(dst.as_mut_ptr().cast::<__m128i>(), rk);
            }
            out
        }
    }

    #[inline]
    #[target_feature(enable = "aes,sse2")]
    unsafe fn load_round_keys_128(rk: &[[u8; 16]; 11]) -> [__m128i; 11] {
        // SAFETY: each element of `rk` is a 16-byte array.
        unsafe {
            [
                _mm_loadu_si128(rk[0].as_ptr().cast()),
                _mm_loadu_si128(rk[1].as_ptr().cast()),
                _mm_loadu_si128(rk[2].as_ptr().cast()),
                _mm_loadu_si128(rk[3].as_ptr().cast()),
                _mm_loadu_si128(rk[4].as_ptr().cast()),
                _mm_loadu_si128(rk[5].as_ptr().cast()),
                _mm_loadu_si128(rk[6].as_ptr().cast()),
                _mm_loadu_si128(rk[7].as_ptr().cast()),
                _mm_loadu_si128(rk[8].as_ptr().cast()),
                _mm_loadu_si128(rk[9].as_ptr().cast()),
                _mm_loadu_si128(rk[10].as_ptr().cast()),
            ]
        }
    }

    #[inline]
    #[target_feature(enable = "aes,sse2")]
    unsafe fn aes128_block_1x(state: __m128i, rk: &[__m128i; 11]) -> __m128i {
        let mut x = _mm_xor_si128(state, rk[0]);
        x = _mm_aesenc_si128(x, rk[1]);
        x = _mm_aesenc_si128(x, rk[2]);
        x = _mm_aesenc_si128(x, rk[3]);
        x = _mm_aesenc_si128(x, rk[4]);
        x = _mm_aesenc_si128(x, rk[5]);
        x = _mm_aesenc_si128(x, rk[6]);
        x = _mm_aesenc_si128(x, rk[7]);
        x = _mm_aesenc_si128(x, rk[8]);
        x = _mm_aesenc_si128(x, rk[9]);
        _mm_aesenclast_si128(x, rk[10])
    }

    #[target_feature(enable = "aes,sse2,sse4.1")]
    pub unsafe fn encrypt_aesni(round_keys: &[[u8; 16]; 11], iv: &mut [u8; 16], data: &mut [u8]) {
        // SAFETY: caller verified AES-NI + SSE2 + SSE4.1; pointers are valid 16-byte arrays.
        unsafe {
            let rk = load_round_keys_128(round_keys);
            let mut state = _mm_loadu_si128(iv.as_ptr().cast::<__m128i>());

            for byte in data {
                let enc = aes128_block_1x(state, &rk);
                let ks = _mm_cvtsi128_si32(enc) as u8;
                let ct = *byte ^ ks;
                *byte = ct;
                state = _mm_insert_epi8::<15>(_mm_srli_si128::<1>(state), i32::from(ct));
            }

            _mm_storeu_si128(iv.as_mut_ptr().cast::<__m128i>(), state);
        }
    }

    #[inline]
    #[target_feature(enable = "aes,sse2,sse4.1")]
    unsafe fn decrypt_aesni_tail(rk: &[__m128i; 11], iv: &mut [u8; 16], data: &mut [u8]) {
        // SAFETY: caller verified AES-NI + SSE2 + SSE4.1.
        unsafe {
            let mut state = _mm_loadu_si128(iv.as_ptr().cast::<__m128i>());
            for byte in data {
                let enc = aes128_block_1x(state, rk);
                let ks = _mm_cvtsi128_si32(enc) as u8;
                let ct = *byte;
                *byte = ct ^ ks;
                state = _mm_insert_epi8::<15>(_mm_srli_si128::<1>(state), i32::from(ct));
            }
            _mm_storeu_si128(iv.as_mut_ptr().cast::<__m128i>(), state);
        }
    }

    /// 4-way pipelined AES-NI CFB-8 decryption (4 independent AES blocks in flight).
    #[target_feature(enable = "aes,sse2,sse4.1")]
    pub unsafe fn decrypt_aesni_4x(
        round_keys: &[[u8; 16]; 11],
        iv: &mut [u8; 16],
        data: &mut [u8],
    ) {
        // SAFETY: caller verified AES-NI + SSE2 + SSE4.1.
        unsafe {
            let rk = load_round_keys_128(round_keys);
            let mut win = [0u8; 20];
            let (chunks, tail) = data.as_chunks_mut::<4>();

            for chunk in chunks {
                win[0..16].copy_from_slice(iv);
                win[16..20].copy_from_slice(chunk);

                let ptr = win.as_ptr();
                let mut x0 = _mm_xor_si128(_mm_loadu_si128(ptr.cast()), rk[0]);
                let mut x1 = _mm_xor_si128(_mm_loadu_si128(ptr.add(1).cast()), rk[0]);
                let mut x2 = _mm_xor_si128(_mm_loadu_si128(ptr.add(2).cast()), rk[0]);
                let mut x3 = _mm_xor_si128(_mm_loadu_si128(ptr.add(3).cast()), rk[0]);

                for &key in &rk[1..10] {
                    x0 = _mm_aesenc_si128(x0, key);
                    x1 = _mm_aesenc_si128(x1, key);
                    x2 = _mm_aesenc_si128(x2, key);
                    x3 = _mm_aesenc_si128(x3, key);
                }

                x0 = _mm_aesenclast_si128(x0, rk[10]);
                x1 = _mm_aesenclast_si128(x1, rk[10]);
                x2 = _mm_aesenclast_si128(x2, rk[10]);
                x3 = _mm_aesenclast_si128(x3, rk[10]);

                chunk[0] ^= _mm_cvtsi128_si32(x0) as u8;
                chunk[1] ^= _mm_cvtsi128_si32(x1) as u8;
                chunk[2] ^= _mm_cvtsi128_si32(x2) as u8;
                chunk[3] ^= _mm_cvtsi128_si32(x3) as u8;

                iv.copy_from_slice(&win[4..20]);
            }

            if !tail.is_empty() {
                decrypt_aesni_tail(&rk, iv, tail);
            }
        }
    }

    /// 8-way pipelined VAES+AVX2 CFB-8 decryption (4 × 256-bit YMM = 8 AES blocks in flight).
    #[target_feature(enable = "vaes,avx2")]
    pub unsafe fn decrypt_vaes_8x(round_keys: &[[u8; 16]; 11], iv: &mut [u8; 16], data: &mut [u8]) {
        // SAFETY: caller verified VAES + AVX2 (which implies AES-NI + SSE4.1 + SSE2).
        unsafe {
            let rk128 = load_round_keys_128(round_keys);
            let rk256: [__m256i; 11] = [
                _mm256_broadcastsi128_si256(rk128[0]),
                _mm256_broadcastsi128_si256(rk128[1]),
                _mm256_broadcastsi128_si256(rk128[2]),
                _mm256_broadcastsi128_si256(rk128[3]),
                _mm256_broadcastsi128_si256(rk128[4]),
                _mm256_broadcastsi128_si256(rk128[5]),
                _mm256_broadcastsi128_si256(rk128[6]),
                _mm256_broadcastsi128_si256(rk128[7]),
                _mm256_broadcastsi128_si256(rk128[8]),
                _mm256_broadcastsi128_si256(rk128[9]),
                _mm256_broadcastsi128_si256(rk128[10]),
            ];

            let mut win = [0u8; 24];
            let (chunks, tail) = data.as_chunks_mut::<8>();

            for chunk in chunks {
                win[0..16].copy_from_slice(iv);
                win[16..24].copy_from_slice(chunk);

                let ptr = win.as_ptr();
                let mut v0 = _mm256_xor_si256(
                    _mm256_set_m128i(
                        _mm_loadu_si128(ptr.add(1).cast()),
                        _mm_loadu_si128(ptr.cast()),
                    ),
                    rk256[0],
                );
                let mut v1 = _mm256_xor_si256(
                    _mm256_set_m128i(
                        _mm_loadu_si128(ptr.add(3).cast()),
                        _mm_loadu_si128(ptr.add(2).cast()),
                    ),
                    rk256[0],
                );
                let mut v2 = _mm256_xor_si256(
                    _mm256_set_m128i(
                        _mm_loadu_si128(ptr.add(5).cast()),
                        _mm_loadu_si128(ptr.add(4).cast()),
                    ),
                    rk256[0],
                );
                let mut v3 = _mm256_xor_si256(
                    _mm256_set_m128i(
                        _mm_loadu_si128(ptr.add(7).cast()),
                        _mm_loadu_si128(ptr.add(6).cast()),
                    ),
                    rk256[0],
                );

                for &key in &rk256[1..10] {
                    v0 = _mm256_aesenc_epi128(v0, key);
                    v1 = _mm256_aesenc_epi128(v1, key);
                    v2 = _mm256_aesenc_epi128(v2, key);
                    v3 = _mm256_aesenc_epi128(v3, key);
                }

                v0 = _mm256_aesenclast_epi128(v0, rk256[10]);
                v1 = _mm256_aesenclast_epi128(v1, rk256[10]);
                v2 = _mm256_aesenclast_epi128(v2, rk256[10]);
                v3 = _mm256_aesenclast_epi128(v3, rk256[10]);

                chunk[0] ^= _mm_cvtsi128_si32(_mm256_castsi256_si128(v0)) as u8;
                chunk[1] ^= _mm_cvtsi128_si32(_mm256_extracti128_si256::<1>(v0)) as u8;
                chunk[2] ^= _mm_cvtsi128_si32(_mm256_castsi256_si128(v1)) as u8;
                chunk[3] ^= _mm_cvtsi128_si32(_mm256_extracti128_si256::<1>(v1)) as u8;
                chunk[4] ^= _mm_cvtsi128_si32(_mm256_castsi256_si128(v2)) as u8;
                chunk[5] ^= _mm_cvtsi128_si32(_mm256_extracti128_si256::<1>(v2)) as u8;
                chunk[6] ^= _mm_cvtsi128_si32(_mm256_castsi256_si128(v3)) as u8;
                chunk[7] ^= _mm_cvtsi128_si32(_mm256_extracti128_si256::<1>(v3)) as u8;

                iv.copy_from_slice(&win[8..24]);
            }

            if !tail.is_empty() {
                decrypt_aesni_tail(&rk128, iv, tail);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes128_cfb8_matches_reference_across_lengths_and_streaming() {
        let key: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];

        for len in [
            0usize, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 33, 255, 1029,
        ] {
            let plain: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(73) ^ (i >> 3)) & 0xFF) as u8)
                .collect();

            let mut ref_ct = plain.clone();
            let mut ref_enc = FallbackEnc::new((&key).into(), (&iv).into());
            ref_enc.encrypt(&mut ref_ct);

            let mut fast_ct = plain.clone();
            let mut fast_enc = Aes128Cfb8Enc::new(&key, &iv);
            fast_enc.encrypt(&mut fast_ct);
            assert_eq!(fast_ct, ref_ct, "encrypt mismatch at len={len}");

            let mut fast_pt = fast_ct.clone();
            let mut fast_dec = Aes128Cfb8Dec::new(&key, &iv);
            fast_dec.decrypt(&mut fast_pt);
            assert_eq!(fast_pt, plain, "decrypt mismatch at len={len}");
        }

        // Multi-chunk streaming parity check (irregular splits across 1..29 bytes).
        let total = 2048usize;
        let plain: Vec<u8> = (0..total).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
        let mut ref_ct = plain.clone();
        FallbackEnc::new((&key).into(), (&iv).into()).encrypt(&mut ref_ct);

        let mut fast_enc = Aes128Cfb8Enc::new(&key, &iv);
        let mut fast_dec = Aes128Cfb8Dec::new(&key, &iv);
        let mut streamed_ct = plain.clone();
        let mut streamed_pt = ref_ct.clone();

        let splits = [1usize, 3, 7, 13, 8, 16, 29, 2, 11, 5, 19];
        let mut off = 0usize;
        let mut s = 0usize;
        while off < total {
            let step = splits[s % splits.len()].min(total - off);
            fast_enc.encrypt(&mut streamed_ct[off..off + step]);
            fast_dec.decrypt(&mut streamed_pt[off..off + step]);
            off += step;
            s += 1;
        }
        assert_eq!(streamed_ct, ref_ct, "streaming encrypt mismatch");
        assert_eq!(streamed_pt, plain, "streaming decrypt mismatch");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn aesni_4x_and_vaes_8x_paths_match_reference() {
        let key = [0xA5u8; 16];
        let iv = [0x3Cu8; 16];
        let plain: Vec<u8> = (0..519).map(|i| (i * 37) as u8).collect();
        let mut ct = plain.clone();
        FallbackEnc::new((&key).into(), (&iv).into()).encrypt(&mut ct);

        if std::arch::is_x86_feature_detected!("aes")
            && std::arch::is_x86_feature_detected!("sse2")
            && std::arch::is_x86_feature_detected!("sse4.1")
        {
            // SAFETY: AES-NI + SSE2 + SSE4.1 support verified immediately above.
            let rk = unsafe { x86::expand_aes128_keys(&key) };
            let mut iv_copy = iv;
            let mut pt = ct.clone();
            // SAFETY: AES-NI + SSE2 + SSE4.1 support verified immediately above.
            unsafe { x86::decrypt_aesni_4x(&rk, &mut iv_copy, &mut pt) };
            assert_eq!(pt, plain, "decrypt_aesni_4x mismatch");
        }
        if std::arch::is_x86_feature_detected!("vaes")
            && std::arch::is_x86_feature_detected!("avx2")
        {
            // SAFETY: VAES + AVX2 (and AES-NI + SSE2) support verified immediately above.
            let rk = unsafe { x86::expand_aes128_keys(&key) };
            let mut iv_copy = iv;
            let mut pt = ct.clone();
            // SAFETY: VAES + AVX2 support verified immediately above.
            unsafe { x86::decrypt_vaes_8x(&rk, &mut iv_copy, &mut pt) };
            assert_eq!(pt, plain, "decrypt_vaes_8x mismatch");
        }
    }
}
