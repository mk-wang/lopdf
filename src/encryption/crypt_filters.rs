use super::cipher::{aes_cbc, random, rc4};
use super::{DecryptionError, Direction};
use crate::ObjectId;
use md5::{Digest as _, Md5};

pub trait CryptFilter: std::fmt::Debug + Send + Sync {
    fn method(&self) -> &[u8];
    fn compute_key(&self, key: &[u8], obj_id: ObjectId) -> Result<Vec<u8>, DecryptionError>;
    fn encrypt(&self, key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, DecryptionError>;
    fn decrypt(&self, key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, DecryptionError>;
}

#[derive(Clone, Copy, Debug)]
pub struct IdentityCryptFilter;

impl CryptFilter for IdentityCryptFilter {
    fn method(&self) -> &[u8] {
        b"Identity"
    }

    fn compute_key(&self, key: &[u8], _obj_id: ObjectId) -> Result<Vec<u8>, DecryptionError> {
        Ok(key.to_vec())
    }

    fn encrypt(&self, _key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, DecryptionError> {
        Ok(plaintext.to_vec())
    }

    fn decrypt(&self, _key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, DecryptionError> {
        Ok(ciphertext.to_vec())
    }
}

/// Extend the file key with the low-order 3 bytes of the object number and the
/// low-order 2 bytes of the generation number, which is how every per-object
/// key is seeded before hashing (Algorithms 1 and 2.B).
fn key_with_object_number(key: &[u8], obj_id: ObjectId) -> Vec<u8> {
    let mut builder = Vec::with_capacity(key.len() + 5);
    builder.extend_from_slice(key);
    builder.extend_from_slice(&obj_id.0.to_le_bytes()[..3]);
    builder.extend_from_slice(&obj_id.1.to_le_bytes()[..2]);
    builder
}

/// The per-object key is the first min(n + 5, 16) bytes of the MD5 of the
/// extended file key, where n is the file key's length.
fn md5_object_key(extended_key: &[u8], file_key_len: usize) -> Vec<u8> {
    let key_len = (file_key_len + 5).min(16);
    Md5::digest(extended_key)[..key_len].to_vec()
}

#[derive(Clone, Copy, Debug)]
pub struct Rc4CryptFilter;

impl CryptFilter for Rc4CryptFilter {
    fn method(&self) -> &[u8] {
        b"V2"
    }

    fn compute_key(&self, key: &[u8], obj_id: ObjectId) -> Result<Vec<u8>, DecryptionError> {
        Ok(md5_object_key(&key_with_object_number(key, obj_id), key.len()))
    }

    fn encrypt(&self, key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, DecryptionError> {
        let mut data = plaintext.to_vec();
        rc4(key, &mut data)?;
        Ok(data)
    }

    fn decrypt(&self, key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, DecryptionError> {
        self.encrypt(key, ciphertext)
    }
}

/// Prefix a random IV to the AES-CBC ciphertext of `plaintext` with PKCS#5 padding (RFC 2898).
fn aes_encrypt(key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, DecryptionError> {
    // Whole blocks still gain a full block of padding.
    let padding = 16 - plaintext.len() % 16;
    let mut iv = [0u8; 16];
    random(&mut iv)?;

    let mut data = Vec::with_capacity(16 + plaintext.len() + padding);
    data.extend_from_slice(&iv);
    data.extend_from_slice(plaintext);
    data.resize(data.len() + padding, padding as u8);

    aes_cbc(key, &iv, &mut data[16..], Direction::Encrypt)?;
    Ok(data)
}

/// Reverse [`aes_encrypt`], rejecting padding that is not exactly PKCS#5.
fn aes_decrypt(key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, DecryptionError> {
    if !ciphertext.len().is_multiple_of(16) {
        return Err(DecryptionError::InvalidCipherTextLength);
    }

    // There is nothing to decrypt if the ciphertext is empty or only contains the IV.
    let Some((iv, body)) = ciphertext.split_first_chunk::<16>() else {
        return Ok(vec![]);
    };
    if body.is_empty() {
        return Ok(vec![]);
    }

    let mut data = body.to_vec();
    aes_cbc(key, iv, &mut data, Direction::Decrypt)?;

    let padding = data[data.len() - 1];
    let length = data.len() - (padding as usize).min(16);
    if !(1..=16).contains(&padding) || data[length..].iter().any(|&byte| byte != padding) {
        return Err(DecryptionError::Padding);
    }
    data.truncate(length);
    Ok(data)
}

/// `Aes128CryptFilter` and `Aes256CryptFilter` share the whole CBC envelope and
/// differ only in key size, so they are generated; `compute_key` stays
/// per-filter because the two derive the key differently (Algorithms 1 and 2.B
/// respectively).
macro_rules! aes_cbc_crypt_filter {
    ($name:ident, $method:literal, $key_len:literal, $compute_key:expr) => {
        #[derive(Clone, Copy, Debug)]
        pub struct $name;

        impl CryptFilter for $name {
            fn method(&self) -> &[u8] {
                $method
            }

            fn compute_key(&self, key: &[u8], obj_id: ObjectId) -> Result<Vec<u8>, DecryptionError> {
                $compute_key(key, obj_id)
            }

            fn encrypt(&self, key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, DecryptionError> {
                let key: &[u8; $key_len] = key.try_into().map_err(|_| DecryptionError::InvalidKeyLength)?;
                aes_encrypt(key, plaintext)
            }

            fn decrypt(&self, key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, DecryptionError> {
                let key: &[u8; $key_len] = key.try_into().map_err(|_| DecryptionError::InvalidKeyLength)?;
                aes_decrypt(key, ciphertext)
            }
        }
    };
}

/// Algorithm 1: extend the file key with the object number and generation,
/// then, for AES, with the "sAlT" marker, and take the first min(n + 5, 16)
/// bytes of the MD5 as the key.
fn aes128_compute_key(key: &[u8], obj_id: ObjectId) -> Result<Vec<u8>, DecryptionError> {
    let mut builder = key_with_object_number(key, obj_id);

    // If using the AES algorithm, extend the file encryption key an additional 4 bytes by
    // adding the value "sAlT".
    builder.extend_from_slice(b"sAlT");

    Ok(md5_object_key(&builder, key.len()))
}

/// Algorithm 2.B: the 32-byte file encryption key is already the AES-256 key.
fn aes256_compute_key(key: &[u8], _obj_id: ObjectId) -> Result<Vec<u8>, DecryptionError> {
    Ok(key.to_vec())
}

aes_cbc_crypt_filter!(Aes128CryptFilter, b"AESV2", 16, aes128_compute_key);
aes_cbc_crypt_filter!(Aes256CryptFilter, b"AESV3", 32, aes256_compute_key);
