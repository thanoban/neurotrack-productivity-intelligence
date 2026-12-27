//! Encryption for the data file. SQLCipher does the work; the cryptography itself
//! comes from Windows (CNG). The key is locked to the Windows account with DPAPI,
//! so a copied data file cannot be read on another computer or by another account.

use anyhow::{Context, Result, bail, ensure};
use std::ffi::{c_char, c_int, c_uchar, c_void};
use std::path::Path;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::*;
use windows::core::w;

const OK: c_int = 0;
const ERROR: c_int = 1;
const BLOCK: c_int = 16;

type Get = unsafe extern "C" fn(*mut c_void) -> c_int;
type Text = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type Ctx = unsafe extern "C" fn(*mut *mut c_void) -> c_int;

/// Same layout as `sqlcipher_provider` in sqlcipher.h.
#[repr(C)]
pub struct Provider {
    init: Option<unsafe extern "C" fn() -> c_int>,
    shutdown: Option<unsafe extern "C" fn()>,
    get_provider_name: Option<Text>,
    add_random: Option<unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int>,
    random: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int>,
    hmac: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *const c_uchar, c_int, *const c_uchar, c_int, *const c_uchar, c_int, *mut c_uchar) -> c_int,
    >,
    kdf: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *const c_uchar, c_int, *const c_uchar, c_int, c_int, c_int, *mut c_uchar) -> c_int,
    >,
    cipher: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *const c_uchar, c_int, *const c_uchar, *const c_uchar, c_int, *mut c_uchar) -> c_int,
    >,
    get_cipher: Option<Text>,
    get_key_sz: Option<Get>,
    get_iv_sz: Option<Get>,
    get_block_sz: Option<Get>,
    get_hmac_sz: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    ctx_init: Option<Ctx>,
    ctx_free: Option<Ctx>,
    fips_status: Option<Get>,
    get_provider_version: Option<Text>,
    next: *mut Provider,
}

fn code(ok: bool) -> c_int {
    if ok { OK } else { ERROR }
}

unsafe fn slice<'a>(p: *const c_uchar, n: c_int) -> &'a [u8] {
    if p.is_null() || n <= 0 { &[] } else { unsafe { std::slice::from_raw_parts(p, n as usize) } }
}

fn hmac_alg(a: c_int) -> Option<(BCRYPT_ALG_HANDLE, usize)> {
    match a {
        0 => Some((BCRYPT_HMAC_SHA1_ALG_HANDLE, 20)),
        1 => Some((BCRYPT_HMAC_SHA256_ALG_HANDLE, 32)),
        2 => Some((BCRYPT_HMAC_SHA512_ALG_HANDLE, 64)),
        _ => None,
    }
}

unsafe extern "C" fn add_random(_: *mut c_void, _: *const c_void, _: c_int) -> c_int {
    OK // Windows gathers its own randomness
}

unsafe extern "C" fn random(_: *mut c_void, out: *mut c_void, n: c_int) -> c_int {
    if out.is_null() || n < 0 {
        return ERROR;
    }
    let out = unsafe { std::slice::from_raw_parts_mut(out as *mut u8, n as usize) };
    code(fill_random(out).is_ok())
}

unsafe extern "C" fn hmac(
    _: *mut c_void, alg: c_int, key: *const c_uchar, key_n: c_int, a: *const c_uchar, a_n: c_int,
    b: *const c_uchar, b_n: c_int, out: *mut c_uchar,
) -> c_int {
    let Some((alg, size)) = hmac_alg(alg) else { return ERROR };
    if a.is_null() || out.is_null() {
        return ERROR;
    }
    unsafe {
        let mut h = BCRYPT_HASH_HANDLE::default();
        if BCryptCreateHash(alg, &mut h, None, Some(slice(key, key_n)), 0).is_err() {
            return ERROR;
        }
        let ok = BCryptHashData(h, slice(a, a_n), 0).is_ok()
            && (b.is_null() || BCryptHashData(h, slice(b, b_n), 0).is_ok())
            && BCryptFinishHash(h, std::slice::from_raw_parts_mut(out, size), 0).is_ok();
        let _ = BCryptDestroyHash(h);
        code(ok)
    }
}

unsafe extern "C" fn kdf(
    _: *mut c_void, alg: c_int, pass: *const c_uchar, pass_n: c_int, salt: *const c_uchar, salt_n: c_int,
    rounds: c_int, key_n: c_int, key: *mut c_uchar,
) -> c_int {
    let Some((alg, _)) = hmac_alg(alg) else { return ERROR };
    if key.is_null() || key_n <= 0 || rounds <= 0 {
        return ERROR;
    }
    unsafe {
        let out = std::slice::from_raw_parts_mut(key, key_n as usize);
        code(BCryptDeriveKeyPBKDF2(alg, Some(slice(pass, pass_n)), Some(slice(salt, salt_n)), rounds as u64, out, 0).is_ok())
    }
}

/// AES-256-CBC without padding, whole blocks only.
unsafe extern "C" fn cipher(
    _: *mut c_void, mode: c_int, key: *const c_uchar, key_n: c_int, iv: *const c_uchar,
    input: *const c_uchar, n: c_int, out: *mut c_uchar,
) -> c_int {
    if key.is_null() || iv.is_null() || input.is_null() || out.is_null() || key_n != 32 || n < 0 || n % BLOCK != 0 {
        return ERROR;
    }
    unsafe {
        let mut k = BCRYPT_KEY_HANDLE::default();
        if BCryptGenerateSymmetricKey(BCRYPT_AES_CBC_ALG_HANDLE, &mut k, None, slice(key, key_n), 0).is_err() {
            return ERROR;
        }
        let mut iv = {
            let mut v = [0u8; BLOCK as usize];
            v.copy_from_slice(slice(iv, BLOCK)); // CNG changes the one it is given
            v
        };
        // SQLCipher may pass the same buffer in and out, so work in place.
        if !std::ptr::eq(input, out) {
            std::ptr::copy(input, out, n as usize);
        }
        let (src, dst) = (slice(out, n), std::slice::from_raw_parts_mut(out, n as usize));
        let mut done = 0u32;
        let r = if mode == 1 {
            BCryptEncrypt(k, Some(src), None, Some(&mut iv), Some(dst), &mut done, BCRYPT_FLAGS(0))
        } else {
            BCryptDecrypt(k, Some(src), None, Some(&mut iv), Some(dst), &mut done, BCRYPT_FLAGS(0))
        };
        let _ = BCryptDestroyKey(k);
        code(r.is_ok() && done == n as u32)
    }
}

unsafe extern "C" fn name(_: *mut c_void) -> *const c_char {
    c"windows-cng".as_ptr()
}
unsafe extern "C" fn version(_: *mut c_void) -> *const c_char {
    c"1".as_ptr()
}
unsafe extern "C" fn cipher_name(_: *mut c_void) -> *const c_char {
    c"aes-256-cbc".as_ptr()
}
unsafe extern "C" fn key_size(_: *mut c_void) -> c_int {
    32
}
unsafe extern "C" fn block(_: *mut c_void) -> c_int {
    BLOCK
}
unsafe extern "C" fn hmac_size(_: *mut c_void, alg: c_int) -> c_int {
    hmac_alg(alg).map_or(0, |a| a.1 as c_int)
}
unsafe extern "C" fn ctx(_: *mut *mut c_void) -> c_int {
    OK
}
unsafe extern "C" fn fips(_: *mut c_void) -> c_int {
    0
}

/// Called once by SQLCipher. The name is set in .cargo/config.toml.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn neurotrack_crypto_setup(p: *mut Provider) -> c_int {
    if p.is_null() {
        return ERROR;
    }
    let next = unsafe { (*p).next };
    let it = Provider {
        init: None,
        shutdown: None,
        get_provider_name: Some(name),
        add_random: Some(add_random),
        random: Some(random),
        hmac: Some(hmac),
        kdf: Some(kdf),
        cipher: Some(cipher),
        get_cipher: Some(cipher_name),
        get_key_sz: Some(key_size),
        get_iv_sz: Some(block),
        get_block_sz: Some(block),
        get_hmac_sz: Some(hmac_size),
        ctx_init: Some(ctx),
        ctx_free: Some(ctx),
        fips_status: Some(fips),
        get_provider_version: Some(version),
        next,
    };
    unsafe { p.write(it) };
    OK
}

// ---------------------------------------------------------------- keys

pub fn fill_random(out: &mut [u8]) -> Result<()> {
    unsafe { BCryptGenRandom(None, out, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()? };
    Ok(())
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Lock or unlock bytes for this Windows account.
fn dpapi(data: &[u8], lock: bool) -> Result<Vec<u8>> {
    let mut data = data.to_vec();
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_mut_ptr() };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if lock {
            CryptProtectData(&input, w!("NeuroTrack"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)?;
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)?;
        }
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(out.pbData as *mut c_void)));
        Ok(v)
    }
}

/// The data file's key as 64 hex digits. Made on first use, unless there is already
/// an encrypted file it could not open.
pub fn load_key(dir: &Path, may_create: bool) -> Result<String> {
    let path = dir.join("data.key");
    for _ in 0..20 {
        match std::fs::read(&path) {
            Ok(b) if b.is_empty() => std::thread::sleep(std::time::Duration::from_millis(50)), // being written now
            Ok(b) => {
                let k = dpapi(&b, false).context(
                    "this Windows account cannot unlock the data file. If you saved a recovery key, run: neurotrack recovery-key restore",
                )?;
                ensure!(k.len() == 32, "the key file is damaged");
                return Ok(hex(&k));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !may_create {
                    bail!("the key for the data file is missing. If you saved a recovery key, run: neurotrack recovery-key restore");
                }
                let mut k = [0u8; 32];
                fill_random(&mut k)?;
                match write_new(&path, &dpapi(&k, true)?) {
                    Ok(()) => return Ok(hex(&k)),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {} // another copy won, read its key
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    bail!("the key file is empty")
}

/// Put back a key the user saved earlier.
pub fn restore_key(dir: &Path, text: &str) -> Result<()> {
    let t = text.trim();
    ensure!(t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()), "a recovery key has 64 letters and digits");
    let k: Vec<u8> = (0..32).map(|i| u8::from_str_radix(&t[i * 2..i * 2 + 2], 16)).collect::<Result<_, _>>()?;
    std::fs::write(dir.join("data.key"), dpapi(&k, true)?)?;
    Ok(())
}

/// The key other programs need to use the local API.
pub fn api_key(dir: &Path) -> Result<String> {
    let path = dir.join("api.key");
    for _ in 0..20 {
        match std::fs::read_to_string(&path) {
            Ok(s) if s.trim().len() >= 32 => return Ok(s.trim().to_string()),
            Ok(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(_) => {
                let mut k = [0u8; 24];
                fill_random(&mut k)?;
                match write_new(&path, hex(&k).as_bytes()) {
                    Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e.into()),
                    _ => {}
                }
            }
        }
    }
    bail!("{} is damaged. Delete it and start again", path.display())
}

fn write_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn un(h: &str) -> Vec<u8> {
        (0..h.len() / 2).map(|i| u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }

    #[test]
    fn matches_published_test_vectors() {
        unsafe {
            let null = std::ptr::null_mut();
            // NIST SP 800-38A F.2.5, first block of AES-256-CBC
            let key = un("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
            let iv = un("000102030405060708090a0b0c0d0e0f");
            let text = un("6bc1bee22e409f96e93d7e117393172a");
            let mut out = vec![0u8; 16];
            assert_eq!(cipher(null, 1, key.as_ptr(), 32, iv.as_ptr(), text.as_ptr(), 16, out.as_mut_ptr()), OK);
            assert_eq!(hex(&out), "f58c4c04d6e5f1ba779eabfb5f7bfbd6");
            let p = out.as_mut_ptr();
            assert_eq!(cipher(null, 0, key.as_ptr(), 32, iv.as_ptr(), p, 16, p), OK); // in place
            assert_eq!(out, text);
            // RFC 4231 test case 2, split in two parts
            let mut out = vec![0u8; 64];
            let (a, b) = (b"what do ya want ", b"for nothing?");
            assert_eq!(hmac(null, 2, b"Jefe".as_ptr(), 4, a.as_ptr(), 16, b.as_ptr(), 12, out.as_mut_ptr()), OK);
            assert!(hex(&out).starts_with("164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd6"));
            // RFC 6070 test case 2
            let mut out = vec![0u8; 20];
            assert_eq!(kdf(null, 0, b"password".as_ptr(), 8, b"salt".as_ptr(), 4, 2, 20, out.as_mut_ptr()), OK);
            assert_eq!(hex(&out), "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957");
        }
    }

    #[test]
    fn account_lock_round_trip() {
        let l = dpapi(b"secret", true).unwrap();
        assert!(!l.windows(6).any(|w| w == b"secret"));
        assert_eq!(dpapi(&l, false).unwrap(), b"secret");
    }
}
