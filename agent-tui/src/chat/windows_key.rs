//! Persist the enrolled device key under the current Windows user's DPAPI scope.
use super::*;
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};

fn transform(input: &[u8], protect: bool) -> Result<Vec<u8>> {
    let data = CRYPT_INTEGER_BLOB {
        cbData: input.len().try_into()?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // SAFETY: DPAPI only reads the input during the call. It allocates the
    // output with LocalAlloc. Copy the returned bytes before freeing them.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &data,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &data,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        ensure!(!out.pbData.is_null(), "Empty DPAPI output");
        let result = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData.cast());
        Ok(result)
    }
}

pub(super) fn load(dir: &Path) -> Result<Vec<u8>> {
    transform(&fs::read(dir.join("identity.key.dpapi"))?, false)
}
pub(super) fn initialize(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join("identity.key.dpapi");
    if !path.try_exists()? {
        let key = KeyPair::generate()?;
        let sealed = transform(key.serialize_pem().as_bytes(), true)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&sealed)?;
        tmp.persist_noclobber(path)?;
    }
    Ok(())
}
#[test]
fn private_key_roundtrip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    initialize(dir.path())?;
    let key = load(dir.path())?;
    initialize(dir.path())?;
    assert_eq!(load(dir.path())?, key);
    assert!(!dir.path().join("identity.key").exists());
    Ok(())
}
