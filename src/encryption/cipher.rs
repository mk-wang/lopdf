//! The symmetric ciphers and random bytes used by the standard security handlers.
//!
//! Apple targets run every cipher in the operating system through CommonCrypto, so their binaries
//! contain no AES or RC4 implementation. Other targets use the RustCrypto crates. The backend is
//! chosen at compile time; both work in place and produce the same bytes.

use super::{DecryptionError, Direction};

/// AES-128 or AES-256 in CBC mode without padding, chosen by the key length. Only whole 16-byte
/// blocks are processed; trailing bytes are left unchanged.
pub(super) fn aes_cbc(key: &[u8], iv: &[u8; 16], data: &mut [u8], direction: Direction) -> Result<(), DecryptionError> {
    if !matches!(key.len(), 16 | 32) {
        return Err(DecryptionError::InvalidKeyLength);
    }
    backend::aes_cbc(key, iv, data.as_chunks_mut::<16>().0.as_flattened_mut(), direction)
}

/// AES-256 in ECB mode over the single `/Perms` block.
pub(super) fn aes256_ecb(key: &[u8], block: &mut [u8; 16], direction: Direction) -> Result<(), DecryptionError> {
    if key.len() != 32 {
        return Err(DecryptionError::InvalidKeyLength);
    }
    backend::aes256_ecb(key, block, direction)
}

/// RC4 is symmetric, so this both encrypts and decrypts.
pub(super) fn rc4(key: &[u8], data: &mut [u8]) -> Result<(), DecryptionError> {
    if !(1..=256).contains(&key.len()) {
        return Err(DecryptionError::InvalidKeyLength);
    }
    backend::rc4(key, data)
}

/// Fill `bytes` from the operating system's random number generator.
pub(super) fn random(bytes: &mut [u8]) -> Result<(), DecryptionError> {
    getrandom::fill(bytes).map_err(|_| DecryptionError::PlatformCrypto)
}

#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
mod backend {
    use super::{DecryptionError, Direction};
    use std::ffi::c_void;

    // CommonCrypto/CommonCryptor.h
    const ENCRYPT: u32 = 0;
    const DECRYPT: u32 = 1;
    const ALGORITHM_AES: u32 = 0;
    const ALGORITHM_RC4: u32 = 4;
    const OPTION_ECB_MODE: u32 = 2;
    const SUCCESS: i32 = 0;

    unsafe extern "C" {
        fn CCCrypt(
            operation: u32, algorithm: u32, options: u32, key: *const c_void, key_length: usize, iv: *const c_void,
            data_in: *const c_void, data_in_length: usize, data_out: *mut c_void, data_out_available: usize,
            data_out_moved: *mut usize,
        ) -> i32;
    }

    fn crypt(
        operation: u32, algorithm: u32, options: u32, key: &[u8], iv: Option<&[u8; 16]>, data: &mut [u8],
    ) -> Result<(), DecryptionError> {
        let length = data.len();
        if length == 0 {
            return Ok(());
        }
        let buffer = data.as_mut_ptr().cast::<c_void>();
        let mut moved = 0;
        // SAFETY: `key` and `iv` are live for the call and passed with their real lengths; an AES IV
        // is exactly one block, and a null IV is allowed for ECB and RC4. `buffer` covers `length`
        // writable bytes, and CCCrypt documents using one buffer for input and output. No padding is
        // requested, so it never writes more than `length` bytes.
        let status = unsafe {
            CCCrypt(
                operation,
                algorithm,
                options,
                key.as_ptr().cast(),
                key.len(),
                iv.map_or(std::ptr::null(), |iv| iv.as_ptr().cast()),
                buffer.cast_const(),
                length,
                buffer,
                length,
                &mut moved,
            )
        };
        if status == SUCCESS && moved == length {
            Ok(())
        } else {
            Err(DecryptionError::PlatformCrypto)
        }
    }

    fn operation(direction: Direction) -> u32 {
        match direction {
            Direction::Encrypt => ENCRYPT,
            Direction::Decrypt => DECRYPT,
        }
    }

    pub(super) fn aes_cbc(
        key: &[u8], iv: &[u8; 16], data: &mut [u8], direction: Direction,
    ) -> Result<(), DecryptionError> {
        crypt(operation(direction), ALGORITHM_AES, 0, key, Some(iv), data)
    }

    pub(super) fn aes256_ecb(key: &[u8], block: &mut [u8; 16], direction: Direction) -> Result<(), DecryptionError> {
        crypt(operation(direction), ALGORITHM_AES, OPTION_ECB_MODE, key, None, block)
    }

    pub(super) fn rc4(key: &[u8], data: &mut [u8]) -> Result<(), DecryptionError> {
        crypt(ENCRYPT, ALGORITHM_RC4, 0, key, None, data)
    }
}

#[cfg(not(target_vendor = "apple"))]
mod backend {
    use super::{DecryptionError, Direction};
    use aes::cipher::block_padding::NoPadding;
    use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, InvalidLength, KeyInit, KeyIvInit};
    use aes::{Aes128, Aes256};

    fn encrypt<M: BlockModeEncrypt>(mode: Result<M, InvalidLength>, data: &mut [u8]) -> Result<(), DecryptionError> {
        let length = data.len();
        mode.map_err(|_| DecryptionError::InvalidKeyLength)?
            .encrypt_padded::<NoPadding>(data, length)
            .map_err(|_| DecryptionError::InvalidCipherTextLength)?;
        Ok(())
    }

    fn decrypt<M: BlockModeDecrypt>(mode: Result<M, InvalidLength>, data: &mut [u8]) -> Result<(), DecryptionError> {
        mode.map_err(|_| DecryptionError::InvalidKeyLength)?
            .decrypt_padded::<NoPadding>(data)
            .map_err(|_| DecryptionError::InvalidCipherTextLength)?;
        Ok(())
    }

    pub(super) fn aes_cbc(
        key: &[u8], iv: &[u8; 16], data: &mut [u8], direction: Direction,
    ) -> Result<(), DecryptionError> {
        match (direction, key.len()) {
            (Direction::Encrypt, 16) => encrypt(cbc::Encryptor::<Aes128>::new_from_slices(key, iv), data),
            (Direction::Encrypt, _) => encrypt(cbc::Encryptor::<Aes256>::new_from_slices(key, iv), data),
            (Direction::Decrypt, 16) => decrypt(cbc::Decryptor::<Aes128>::new_from_slices(key, iv), data),
            (Direction::Decrypt, _) => decrypt(cbc::Decryptor::<Aes256>::new_from_slices(key, iv), data),
        }
    }

    pub(super) fn aes256_ecb(key: &[u8], block: &mut [u8; 16], direction: Direction) -> Result<(), DecryptionError> {
        match direction {
            Direction::Encrypt => encrypt(ecb::Encryptor::<Aes256>::new_from_slice(key), block),
            Direction::Decrypt => decrypt(ecb::Decryptor::<Aes256>::new_from_slice(key), block),
        }
    }

    pub(super) fn rc4(key: &[u8], data: &mut [u8]) -> Result<(), DecryptionError> {
        let mut state: [u8; 256] = std::array::from_fn(|i| i as u8);
        let mut j = 0_u8;
        for i in 0..256 {
            j = j.wrapping_add(state[i]).wrapping_add(key[i % key.len()]);
            state.swap(i, j as usize);
        }

        let (mut i, mut j) = (0_u8, 0_u8);
        for byte in data {
            i = i.wrapping_add(1);
            j = j.wrapping_add(state[i as usize]);
            state.swap(i as usize, j as usize);
            *byte ^= state[state[i as usize].wrapping_add(state[j as usize]) as usize];
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    // NIST SP 800-38A, appendix F: the first two plaintext blocks and the CBC IV.
    const PLAIN: &str = "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51";
    const IV: &str = "000102030405060708090a0b0c0d0e0f";
    const KEY_128: &str = "2b7e151628aed2a6abf7158809cf4f3c";
    const KEY_256: &str = "603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4";

    #[test]
    fn aes_matches_nist_vectors_in_both_directions() {
        let iv: [u8; 16] = hex(IV).try_into().unwrap();
        for (key, cipher) in [
            (
                KEY_128,
                "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2",
            ),
            (
                KEY_256,
                "f58c4c04d6e5f1ba779eabfb5f7bfbd69cfc4e967edb808d679f777bc6702c7d",
            ),
        ] {
            // A partial trailing block must pass through unchanged.
            let mut data = hex(PLAIN);
            data.extend_from_slice(b"tail");
            aes_cbc(&hex(key), &iv, &mut data, Direction::Encrypt).unwrap();
            assert_eq!(data[..32], hex(cipher));
            assert_eq!(&data[32..], b"tail");
            aes_cbc(&hex(key), &iv, &mut data, Direction::Decrypt).unwrap();
            assert_eq!(data[..32], hex(PLAIN));
        }

        let mut block: [u8; 16] = hex(PLAIN)[..16].try_into().unwrap();
        aes256_ecb(&hex(KEY_256), &mut block, Direction::Encrypt).unwrap();
        assert_eq!(block[..], hex("f3eed1bdb5d2a03c064b5a7e3db181f8"));
        aes256_ecb(&hex(KEY_256), &mut block, Direction::Decrypt).unwrap();
        assert_eq!(block[..], hex(PLAIN)[..16]);
    }

    #[test]
    fn unusable_keys_are_errors_and_empty_data_is_not() {
        let mut data = [0_u8; 16];
        for length in [0, 15, 24, 33] {
            assert!(matches!(
                aes_cbc(&vec![0; length], &[0; 16], &mut data, Direction::Decrypt),
                Err(DecryptionError::InvalidKeyLength)
            ));
        }
        assert!(matches!(
            aes256_ecb(&[0; 16], &mut data, Direction::Decrypt),
            Err(DecryptionError::InvalidKeyLength)
        ));
        assert!(matches!(rc4(&[], &mut data), Err(DecryptionError::InvalidKeyLength)));
        assert!(matches!(
            rc4(&[0; 257], &mut data),
            Err(DecryptionError::InvalidKeyLength)
        ));
        assert_eq!(data, [0; 16]);

        aes_cbc(&[0; 32], &[0; 16], &mut [], Direction::Encrypt).unwrap();
        rc4(&[0; 5], &mut []).unwrap();
    }
}
