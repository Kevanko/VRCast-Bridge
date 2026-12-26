//! Same policy as launcher/ExecutableTrust.cs. Let Windows verify Authenticode
//! on an open deny-write/deny-delete handle and pin the exact signing
//! certificate that participated in that verification. No registry imports.
use anyhow::{Result, bail};
use std::fs::File;
use std::path::Path;

#[cfg(any(test, windows))]
const PUBLISHER: &[u8] = include_bytes!("../../../launcher/assets/vrcast-code-signing.cer");

// A test can observe which certificate WinTrust actually verified when the
// production pin rejects it. This never changes the verification result.
#[cfg(all(windows, test))]
thread_local! {
    static OBSERVED_SIGNER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(windows, test))]
pub(super) fn assert_refused_fixture(path: &Path, file: &File, expected: &str) {
    OBSERVED_SIGNER.with(|slot| slot.take());
    let result = verify(path, file);
    let observed = OBSERVED_SIGNER.with(|slot| slot.take());
    assert!(result.is_err(), "test signer unexpectedly trusted by installed updater");
    assert_eq!(observed.as_deref(), Some(expected), "fixture lacks the expected verified signature");
}

#[cfg(not(windows))]
pub(super) fn verify(_path: &Path, _file: &File) -> Result<()> {
    bail!("Проверка подписи обновления доступна только в Windows.")
}

#[cfg(windows)]
pub(super) fn verify(path: &Path, file: &File) -> Result<()> {
    use anyhow::ensure;
    use std::{mem::size_of, os::windows::{ffi::OsStrExt, io::AsRawHandle}, ptr::null_mut};
    use windows_sys::{
        core::GUID,
        Win32::Security::WinTrust::{
            WINTRUST_DATA, WINTRUST_FILE_INFO, WinVerifyTrust,
            WTHelperProvDataFromStateData, WTHelperGetProvSignerFromChain, WTHelperGetProvCertFromChain,
        },
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut action = GUID::from_u128(0x00aac56b_cd44_11d0_8cc2_00c04fc295ee);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: wide.as_ptr(), hFile: file.as_raw_handle(), pgKnownSubject: null_mut(),
    };
    // SAFETY: WINTRUST_DATA contains integer tags and nullable pointers.
    // The WTD_CHOICE_FILE arm and all required fields are populated before use.
    let mut data: WINTRUST_DATA = unsafe { std::mem::zeroed() };
    data.cbStruct = size_of::<WINTRUST_DATA>() as u32;
    data.dwUIChoice = 2;            // WTD_UI_NONE
    data.dwUnionChoice = 1;         // WTD_CHOICE_FILE
    data.Anonymous.pFile = &mut info;
    data.dwStateAction = 1;         // WTD_STATEACTION_VERIFY
    data.dwProvFlags = 0x1000;      // WTD_CACHE_ONLY_URL_RETRIEVAL
    // SAFETY: all data backing the policy remains live for VERIFY through
    // CLOSE. Provider-owned pointers are borrowed and consumed before CLOSE.
    let (result, matches) = unsafe {
        let code = WinVerifyTrust(-1isize as _, &mut action, (&mut data as *mut WINTRUST_DATA).cast());
        let pinned = (|| {
            if data.hWVTStateData.is_null() { return false; }
            let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
            if provider.is_null() { return false; }
            let signer = WTHelperGetProvSignerFromChain(provider, 0, 0, 0);
            if signer.is_null() { return false; }
            let Some(cert) = WTHelperGetProvCertFromChain(signer, 0).as_ref() else { return false };
            let Some(ctx) = cert.pCert.as_ref() else { return false };
            #[cfg(test)]
            if (code == 0 || code as u32 == 0x800b0109) && !ctx.pbCertEncoded.is_null()
                && (1..=65536).contains(&ctx.cbCertEncoded) {
                use sha2::{Digest, Sha256};
                let der = std::slice::from_raw_parts(ctx.pbCertEncoded, ctx.cbCertEncoded as usize);
                OBSERVED_SIGNER.with(|slot| slot.replace(Some(format!("{:x}", Sha256::digest(der)))));
            }
            if ctx.pbCertEncoded.is_null() || ctx.cbCertEncoded as usize != PUBLISHER.len() {
                return false;
            }
            std::slice::from_raw_parts(ctx.pbCertEncoded, PUBLISHER.len()) == PUBLISHER
        })();
        if !data.hWVTStateData.is_null() {
            data.dwStateAction = 2; // WTD_STATEACTION_CLOSE
            WinVerifyTrust(-1isize as _, &mut action, (&mut data as *mut WINTRUST_DATA).cast());
        }
        (code, pinned)
    };
    // The project's self-signed certificate can have an untrusted root.
    if result != 0 && result as u32 != 0x800b0109 {
        bail!("Подпись программы недействительна (0x{:08X}).", result as u32);
    }
    ensure!(matches, "Неизвестный издатель программы.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};
    use super::*;

    #[test]
    fn native_and_legacy_installers_pin_the_same_certificate() {
        let fingerprint = format!("{:X}", Sha256::digest(PUBLISHER));
        let code = include_str!("../../../launcher/ExecutableTrust.cs");
        assert!(code.contains(&format!("const string Publisher = \"{fingerprint}\"")));
    }

    #[test]
    fn reject_unsigned_files_before_unpacking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.exe");
        std::fs::write(&path, b"MZ unsigned synthetic update").unwrap();
        let file = File::open(&path).unwrap();
        assert!(verify(&path, &file).is_err());
    }
}
