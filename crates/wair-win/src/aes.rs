//! AES-128 on single blocks through Windows CNG, for the proximity adverts of nearby pairs
//! (resolving their address with the IRK, decrypting their batteries with the ENC_KEY).

use std::io;
use std::ptr;

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_AES_ECB_ALG_HANDLE, BCRYPT_KEY_HANDLE, BCryptDecrypt, BCryptDestroyKey, BCryptEncrypt, BCryptGenerateSymmetricKey,
};
use wair_core::proximity::BlockCipher;

/// One AES-128 key in ECB mode.
pub struct Aes128 {
    key: BCRYPT_KEY_HANDLE,
}

// SAFETY: the key handle may move between threads; it is not shared (no Sync).
unsafe impl Send for Aes128 {}

impl Aes128 {
    pub fn new(key: &[u8; 16]) -> io::Result<Self> {
        let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
        // SAFETY: CNG copies the key; the handle is destroyed on drop.
        let status = unsafe {
            BCryptGenerateSymmetricKey(BCRYPT_AES_ECB_ALG_HANDLE, &mut handle, ptr::null_mut(), 0, key.as_ptr(), 16, 0)
        };
        check(status)?;
        Ok(Self { key: handle })
    }

    fn run(&self, block: &mut [u8; 16], encrypt: bool) {
        let input = *block;
        let mut written = 0u32;
        // SAFETY: one whole block in and out, no IV, no padding (ECB).
        let status = unsafe {
            if encrypt {
                BCryptEncrypt(self.key, input.as_ptr(), 16, ptr::null(), ptr::null_mut(), 0, block.as_mut_ptr(), 16, &mut written, 0)
            } else {
                BCryptDecrypt(self.key, input.as_ptr(), 16, ptr::null(), ptr::null_mut(), 0, block.as_mut_ptr(), 16, &mut written, 0)
            }
        };
        // A single block with a valid key cannot fail; if CNG still does, no plaintext leaks out.
        if status != 0 || written != 16 {
            block.fill(0);
        }
    }
}

impl BlockCipher for Aes128 {
    fn encrypt_block(&self, block: &mut [u8; 16]) { self.run(block, true) }
    fn decrypt_block(&self, block: &mut [u8; 16]) { self.run(block, false) }
}

impl Drop for Aes128 {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { BCryptDestroyKey(self.key) };
    }
}

fn check(status: i32) -> io::Result<()> {
    if status == 0 { Ok(()) } else { Err(io::Error::other(format!("CNG error {:#010X}", status as u32))) }
}

#[cfg(test)]
mod tests {
    use wair_core::device::{Battery, BatteryStatus};
    use wair_core::proximity::{self, PodBatteries};

    use super::*;

    fn hex(s: &str) -> [u8; 16] {
        let v: Vec<u8> = (0..32).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect();
        v.try_into().unwrap()
    }

    #[test]
    fn fips_197_vector() {
        let aes = Aes128::new(&hex("000102030405060708090a0b0c0d0e0f")).unwrap();
        let mut block = hex("00112233445566778899aabbccddeeff");
        aes.encrypt_block(&mut block);
        assert_eq!(block, hex("69c4e0d86a7b0430d8cdb78070b4c55a"));
        aes.decrypt_block(&mut block);
        assert_eq!(block, hex("00112233445566778899aabbccddeeff"));
    }

    /// Bluetooth Core spec, Vol 3 Part H, Appendix D.7 (ah): IRK ec0234a3 57c8ad05 341010a6 0a397d9b,
    /// prand 708194, hash 0dfbaa. AAP sends the IRK least-significant byte first.
    #[test]
    fn resolves_the_spec_sample_address() {
        let mut aap_irk = hex("ec0234a357c8ad05341010a60a397d9b");
        aap_irk.reverse();
        let irk = Aes128::new(&proximity::irk_cipher_key(&aap_irk)).unwrap();
        assert!(proximity::resolves(&irk, 0x7081_940D_FBAA));
        assert!(!proximity::resolves(&irk, 0x7081_940D_FBAB));
        assert!(!proximity::resolves(&irk, 0x7081_950D_FBAA));
    }

    #[test]
    fn reads_an_encrypted_advert() {
        let key = [0x3C; 16];
        let aes = Aes128::new(&key).unwrap();
        let mut payload = [0u8; 16];
        payload[1..4].copy_from_slice(&[83, 0x80 | 91, 64]);
        aes.encrypt_block(&mut payload);
        let mut data = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x20, 0x98, 0x26, 0x00, 0x00, 0x00];
        data.extend_from_slice(&payload);
        let b = proximity::read_batteries(&data, &aes, false, &PodBatteries::default()).unwrap();
        assert_eq!(b.left, Battery::new(Some(83), BatteryStatus::Discharging));
        assert_eq!(b.right, Battery::new(Some(91), BatteryStatus::Charging));
        assert_eq!(b.case.percent, Some(64));
        // Another pair's key does not confirm the clear levels.
        let other = Aes128::new(&[0x3D; 16]).unwrap();
        assert_eq!(proximity::read_batteries(&data, &other, false, &PodBatteries::default()), None);
    }
}
