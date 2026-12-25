use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_SZ, REG_VALUE_TYPE,
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows_core::{HSTRING, PCWSTR};

use crate::types::Authorization;
use crate::windows::mapping::{WindowsPrivacySnapshot, evaluate_windows_privacy};

const POLICY_SUBKEY: &str = r"SOFTWARE\Policies\Microsoft\Windows\AppPrivacy";
const CONSENT_SUBKEY: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam";
const NON_PACKAGED_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam\NonPackaged";

pub(crate) fn query_camera_privacy() -> Authorization {
    let snapshot = WindowsPrivacySnapshot {
        policy_let_apps_access_camera: read_reg_dword(
            HKEY_LOCAL_MACHINE,
            POLICY_SUBKEY,
            "LetAppsAccessCamera",
        ),
        hklm_webcam: read_reg_string(HKEY_LOCAL_MACHINE, CONSENT_SUBKEY, "Value"),
        hkcu_webcam: read_reg_string(HKEY_CURRENT_USER, CONSENT_SUBKEY, "Value"),
        hkcu_non_packaged: read_reg_string(HKEY_CURRENT_USER, NON_PACKAGED_SUBKEY, "Value"),
    };
    evaluate_windows_privacy(&snapshot)
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open registry key returned by `RegOpenKeyExW`.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open_read_key(root: HKEY, subkey: &str) -> Option<RegKeyGuard> {
    let wide = HSTRING::from(subkey);
    let mut handle = HKEY::default();
    // SAFETY: Opens a registry key read-only with a NUL-terminated UTF-16 subkey path.
    let status = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR::from_raw(wide.as_ptr()),
            Some(0),
            KEY_READ,
            &mut handle,
        )
    };
    (status == ERROR_SUCCESS).then_some(RegKeyGuard(handle))
}

fn read_reg_dword(root: HKEY, subkey: &str, value_name: &str) -> Option<u32> {
    let key = open_read_key(root, subkey)?;
    let wide_name = HSTRING::from(value_name);
    let mut value_type = REG_VALUE_TYPE::default();
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: Queries a 4-byte `REG_DWORD` value from the open registry key.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR::from_raw(wide_name.as_ptr()),
            None,
            Some(&mut value_type),
            Some((&mut data as *mut u32).cast::<u8>()),
            Some(&mut size),
        )
    };
    (status == ERROR_SUCCESS && value_type == REG_DWORD && size == 4).then_some(data)
}

fn read_reg_string(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    let key = open_read_key(root, subkey)?;
    let wide_name = HSTRING::from(value_name);
    let mut value_type = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;
    // SAFETY: Queries required buffer size for a registry string value.
    let probe = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR::from_raw(wide_name.as_ptr()),
            None,
            Some(&mut value_type),
            None,
            Some(&mut byte_len),
        )
    };
    if probe != ERROR_SUCCESS || value_type != REG_SZ || !(2..=4096).contains(&byte_len) {
        return None;
    }
    let mut bytes = vec![0u8; byte_len as usize];
    // SAFETY: Reads the UTF-16 registry string into the allocated buffer of `byte_len` bytes.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR::from_raw(wide_name.as_ptr()),
            None,
            Some(&mut value_type),
            Some(bytes.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    if status != ERROR_SUCCESS || value_type != REG_SZ {
        return None;
    }
    let units: Vec<u16> = bytes[..byte_len as usize]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16(&units).ok()
}
