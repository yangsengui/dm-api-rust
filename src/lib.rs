use libloading::{Library, Symbol};
use serde_json::Value;
use std::env;
use std::error::Error as StdError;
use std::ffi::{c_char, c_void, CStr, CString, NulError};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

const DEFAULT_DLL_NAME: &str = "dm_api.dll";
const DEFAULT_BUFFER_SIZE: usize = 256;
const DEFAULT_MODE_BUFFER_SIZE: usize = 64;

const ENV_DM_API_PATH: &str = "DM_API_PATH";
const ENV_DM_APP_ID: &str = "DM_APP_ID";
const ENV_DM_PUBLIC_KEY: &str = "DM_PUBLIC_KEY";
const ENV_DM_LAUNCHER_ENDPOINT: &str = "DM_LAUNCHER_ENDPOINT";
const ENV_DM_LAUNCHER_TOKEN: &str = "DM_LAUNCHER_TOKEN";

const DEV_LICENSE_ERROR: &str =
    "Development license is missing or corrupted. Run `distromate sdk renew` to regenerate the dev certificate.";

type StatusNoArgFn = unsafe extern "C" fn() -> i32;
type StatusStrArgFn = unsafe extern "C" fn(*const c_char) -> i32;
type StatusU32ArgFn = unsafe extern "C" fn(u32) -> i32;
type U32OutFn = unsafe extern "C" fn(*mut u32) -> i32;
type StringOutFn = unsafe extern "C" fn(*mut c_char, u32) -> i32;
type ActivationModeFn = unsafe extern "C" fn(*mut c_char, u32, *mut c_char, u32) -> i32;
type OwnedStringNoArgFn = unsafe extern "C" fn() -> *mut c_char;
type OwnedStringStrArgFn = unsafe extern "C" fn(*const c_char) -> *mut c_char;
type OwnedStringWaitFn = unsafe extern "C" fn(u64, u32) -> *mut c_char;
type StaticStringNoArgFn = unsafe extern "C" fn() -> *const c_char;
type QuitAndInstallFn = unsafe extern "C" fn(*const c_char) -> i32;
type FreeStringFn = unsafe extern "C" fn(*mut c_void);

pub type LicenseCallback = extern "C" fn();

#[derive(Debug)]
pub enum DmApiError {
    LoadLibrary(libloading::Error),
    LoadSymbol {
        name: String,
        source: libloading::Error,
    },
    InvalidCString(NulError),
    Io(std::io::Error),
    MissingAppIdentity,
    DevLicenseInvalid,
}

impl fmt::Display for DmApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LoadLibrary(err) => write!(f, "failed to load dm_api library: {err}"),
            Self::LoadSymbol { name, source } => {
                write!(f, "failed to load symbol {name}: {source}")
            }
            Self::InvalidCString(err) => write!(f, "string contains null byte: {err}"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::MissingAppIdentity => write!(
                f,
                "app identity is required for dev-license checks. Provide app_id/public_key or set DM_APP_ID and DM_PUBLIC_KEY"
            ),
            Self::DevLicenseInvalid => write!(f, "{DEV_LICENSE_ERROR}"),
        }
    }
}

impl StdError for DmApiError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::LoadLibrary(err) => Some(err),
            Self::LoadSymbol { source, .. } => Some(source),
            Self::InvalidCString(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::MissingAppIdentity | Self::DevLicenseInvalid => None,
        }
    }
}

impl From<NulError> for DmApiError {
    fn from(value: NulError) -> Self {
        Self::InvalidCString(value)
    }
}

impl From<std::io::Error> for DmApiError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationMode {
    pub initial_mode: String,
    pub current_mode: String,
}

pub struct DmApi {
    lib: Library,
    license_callback: Option<LicenseCallback>,
}

impl DmApi {
    pub fn new(dll_path: Option<&Path>) -> Result<Self, DmApiError> {
        let resolved = resolve_dll_path(dll_path);
        let lib = unsafe { Library::new(&resolved) }.map_err(DmApiError::LoadLibrary)?;
        Ok(Self {
            lib,
            license_callback: None,
        })
    }

    pub fn should_skip_check(
        app_id: Option<&str>,
        public_key: Option<&str>,
    ) -> Result<bool, DmApiError> {
        let endpoint = env::var(ENV_DM_LAUNCHER_ENDPOINT).unwrap_or_default();
        let token = env::var(ENV_DM_LAUNCHER_TOKEN).unwrap_or_default();
        if !endpoint.trim().is_empty() && !token.trim().is_empty() {
            return Ok(false);
        }

        let resolved_app_id = app_id
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                env::var(ENV_DM_APP_ID)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            });

        let resolved_public_key = public_key
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                env::var(ENV_DM_PUBLIC_KEY)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            });

        let app_id = resolved_app_id.ok_or(DmApiError::MissingAppIdentity)?;
        let public_key = resolved_public_key.ok_or(DmApiError::MissingAppIdentity)?;

        let home = env::var("USERPROFILE")
            .ok()
            .or_else(|| env::var("HOME").ok())
            .ok_or(DmApiError::DevLicenseInvalid)?;

        let pubkey_path = PathBuf::from(home)
            .join(".distromate-cli")
            .join("dev_licenses")
            .join(app_id)
            .join("pubkey");

        let dev_public_key = fs::read_to_string(pubkey_path)
            .map(|v| v.trim().to_owned())
            .map_err(|_| DmApiError::DevLicenseInvalid)?;

        if dev_public_key.is_empty() || dev_public_key != public_key {
            return Err(DmApiError::DevLicenseInvalid);
        }

        Ok(true)
    }

    pub fn get_version(&self) -> Result<String, DmApiError> {
        let func = self.symbol::<StaticStringNoArgFn>(b"DM_GetVersion\0")?;
        let ptr = unsafe { func() };
        Ok(static_ptr_to_string(ptr))
    }

    pub fn restart_app_if_necessary(&self) -> Result<bool, DmApiError> {
        let func = self.symbol::<StatusNoArgFn>(b"DM_RestartAppIfNecessary\0")?;
        let status = unsafe { func() };
        Ok(status != 0)
    }

    pub fn get_last_error(&self) -> Result<Option<String>, DmApiError> {
        self.call_owned_string_no_arg(b"DM_GetLastError\0")
    }

    pub fn get_activation_error_name(&self, code: Option<u32>) -> Option<String> {
        let code = code?;
        Some(match code {
            0 => "DM_ERR_OK".to_string(),
            1 => "DM_ERR_FAIL".to_string(),
            2 => "DM_ERR_INVALID_PARAMETER".to_string(),
            3 => "DM_ERR_APPID_NOT_SET".to_string(),
            4 => "DM_ERR_LICENSE_KEY_NOT_SET".to_string(),
            5 => "DM_ERR_NOT_ACTIVATED".to_string(),
            6 => "DM_ERR_LICENSE_EXPIRED".to_string(),
            7 => "DM_ERR_NETWORK".to_string(),
            8 => "DM_ERR_FILE_IO".to_string(),
            9 => "DM_ERR_SIGNATURE".to_string(),
            10 => "DM_ERR_BUFFER_TOO_SMALL".to_string(),
            _ => format!("UNKNOWN({code})"),
        })
    }

    pub fn set_product_data(&self, product_data: &str) -> Result<bool, DmApiError> {
        self.call_status_with_str(b"SetProductData\0", product_data)
    }

    pub fn set_product_id(&self, product_id: &str) -> Result<bool, DmApiError> {
        self.call_status_with_str(b"SetProductId\0", product_id)
    }

    pub fn set_data_directory(&self, directory_path: &str) -> Result<bool, DmApiError> {
        self.call_status_with_str(b"SetDataDirectory\0", directory_path)
    }

    pub fn set_debug_mode(&self, enable: bool) -> Result<bool, DmApiError> {
        let func = self.symbol::<StatusU32ArgFn>(b"SetDebugMode\0")?;
        let status = unsafe { func(if enable { 1 } else { 0 }) };
        Ok(status == 0)
    }

    pub fn set_custom_device_fingerprint(&self, fingerprint: &str) -> Result<bool, DmApiError> {
        self.call_status_with_str(b"SetCustomDeviceFingerprint\0", fingerprint)
    }

    pub fn set_license_key(&self, license_key: &str) -> Result<bool, DmApiError> {
        self.call_status_with_str(b"SetLicenseKey\0", license_key)
    }

    pub fn set_license_callback(&mut self, callback: LicenseCallback) -> Result<bool, DmApiError> {
        let func =
            self.symbol::<unsafe extern "C" fn(LicenseCallback) -> i32>(b"SetLicenseCallback\0")?;
        let status = unsafe { func(callback) };
        if status == 0 {
            self.license_callback = Some(callback);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn activate_license(&self) -> Result<bool, DmApiError> {
        self.call_status_no_arg(b"ActivateLicense\0")
    }

    pub fn get_last_activation_error(&self) -> Result<Option<u32>, DmApiError> {
        let func = self.symbol::<U32OutFn>(b"GetLastActivationError\0")?;
        let mut value: u32 = 0;
        let status = unsafe { func(&mut value as *mut u32) };
        if status == 0 {
            return Ok(Some(value));
        }
        Ok(None)
    }

    pub fn is_license_genuine(&self) -> Result<bool, DmApiError> {
        self.call_status_no_arg(b"IsLicenseGenuine\0")
    }

    pub fn is_license_valid(&self) -> Result<bool, DmApiError> {
        self.call_status_no_arg(b"IsLicenseValid\0")
    }

    pub fn get_server_sync_grace_period_expiry_date(&self) -> Result<Option<u32>, DmApiError> {
        let func = self.symbol::<U32OutFn>(b"GetServerSyncGracePeriodExpiryDate\0")?;
        let mut value: u32 = 0;
        let status = unsafe { func(&mut value as *mut u32) };
        if status == 0 {
            return Ok(Some(value));
        }
        Ok(None)
    }

    pub fn get_activation_mode(
        &self,
        buffer_size: Option<usize>,
    ) -> Result<Option<ActivationMode>, DmApiError> {
        let size = buffer_size
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_MODE_BUFFER_SIZE);

        let func = self.symbol::<ActivationModeFn>(b"GetActivationMode\0")?;
        let mut initial = vec![0u8; size];
        let mut current = vec![0u8; size];

        let status = unsafe {
            func(
                initial.as_mut_ptr().cast::<c_char>(),
                size as u32,
                current.as_mut_ptr().cast::<c_char>(),
                size as u32,
            )
        };

        if status != 0 {
            return Ok(None);
        }

        Ok(Some(ActivationMode {
            initial_mode: c_buffer_to_string(&initial),
            current_mode: c_buffer_to_string(&current),
        }))
    }

    pub fn get_license_key(
        &self,
        buffer_size: Option<usize>,
    ) -> Result<Option<String>, DmApiError> {
        self.call_string_out(b"GetLicenseKey\0", buffer_size)
    }

    pub fn get_license_expiry_date(&self) -> Result<Option<u32>, DmApiError> {
        let func = self.symbol::<U32OutFn>(b"GetLicenseExpiryDate\0")?;
        let mut value: u32 = 0;
        let status = unsafe { func(&mut value as *mut u32) };
        if status == 0 {
            return Ok(Some(value));
        }
        Ok(None)
    }

    pub fn get_license_creation_date(&self) -> Result<Option<u32>, DmApiError> {
        let func = self.symbol::<U32OutFn>(b"GetLicenseCreationDate\0")?;
        let mut value: u32 = 0;
        let status = unsafe { func(&mut value as *mut u32) };
        if status == 0 {
            return Ok(Some(value));
        }
        Ok(None)
    }

    pub fn get_license_activation_date(&self) -> Result<Option<u32>, DmApiError> {
        let func = self.symbol::<U32OutFn>(b"GetLicenseActivationDate\0")?;
        let mut value: u32 = 0;
        let status = unsafe { func(&mut value as *mut u32) };
        if status == 0 {
            return Ok(Some(value));
        }
        Ok(None)
    }

    pub fn get_activation_creation_date(&self) -> Result<Option<u32>, DmApiError> {
        let func = self.symbol::<U32OutFn>(b"GetActivationCreationDate\0")?;
        let mut value: u32 = 0;
        let status = unsafe { func(&mut value as *mut u32) };
        if status == 0 {
            return Ok(Some(value));
        }
        Ok(None)
    }

    pub fn get_activation_last_synced_date(&self) -> Result<Option<u32>, DmApiError> {
        let func = self.symbol::<U32OutFn>(b"GetActivationLastSyncedDate\0")?;
        let mut value: u32 = 0;
        let status = unsafe { func(&mut value as *mut u32) };
        if status == 0 {
            return Ok(Some(value));
        }
        Ok(None)
    }

    pub fn get_activation_id(
        &self,
        buffer_size: Option<usize>,
    ) -> Result<Option<String>, DmApiError> {
        self.call_string_out(b"GetActivationId\0", buffer_size)
    }

    pub fn get_library_version(&self) -> Result<String, DmApiError> {
        let func = self.symbol::<StaticStringNoArgFn>(b"GetLibraryVersion\0")?;
        let ptr = unsafe { func() };
        Ok(static_ptr_to_string(ptr))
    }

    pub fn reset(&self) -> Result<bool, DmApiError> {
        self.call_status_no_arg(b"Reset\0")
    }

    pub fn check_for_updates(&self, options: Option<&Value>) -> Result<Option<Value>, DmApiError> {
        self.call_envelope_with_options(b"DM_CheckForUpdates\0", options)
    }

    pub fn download_update(&self, options: Option<&Value>) -> Result<Option<Value>, DmApiError> {
        self.call_envelope_with_options(b"DM_DownloadUpdate\0", options)
    }

    pub fn cancel_update_download(
        &self,
        options: Option<&Value>,
    ) -> Result<Option<Value>, DmApiError> {
        self.call_envelope_with_options(b"DM_CancelUpdateDownload\0", options)
    }

    pub fn get_update_state(&self) -> Result<Option<Value>, DmApiError> {
        self.call_envelope_no_arg(b"DM_GetUpdateState\0")
    }

    pub fn get_post_update_info(&self) -> Result<Option<Value>, DmApiError> {
        self.call_envelope_no_arg(b"DM_GetPostUpdateInfo\0")
    }

    pub fn ack_post_update_info(
        &self,
        options: Option<&Value>,
    ) -> Result<Option<Value>, DmApiError> {
        self.call_envelope_with_options(b"DM_AckPostUpdateInfo\0", options)
    }

    pub fn wait_for_update_state_change(
        &self,
        last_sequence: u64,
        timeout_ms: Option<u32>,
    ) -> Result<Option<Value>, DmApiError> {
        let timeout = timeout_ms.unwrap_or(30_000);
        let func = self.symbol::<OwnedStringWaitFn>(b"DM_WaitForUpdateStateChange\0")?;
        let ptr = unsafe { func(last_sequence, timeout) };
        let raw = self.owned_ptr_to_string(ptr)?;
        Ok(parse_json_value(raw))
    }

    pub fn quit_and_install(&self, options: Option<&Value>) -> Result<i32, DmApiError> {
        let func = self.symbol::<QuitAndInstallFn>(b"DM_QuitAndInstall\0")?;
        let encoded = encode_options(options)?;
        let arg = encoded.as_ref().map_or(ptr::null(), |v| v.as_ptr());
        let status = unsafe { func(arg) };
        Ok(status)
    }

    pub fn json_to_canonical(&self, json_str: &str) -> Result<Option<String>, DmApiError> {
        self.call_owned_string_with_str(b"DM_JsonToCanonical\0", json_str)
    }

    pub fn json_to_canonical_with_dll(
        json_str: &str,
        dll_path: Option<&Path>,
    ) -> Result<Option<String>, DmApiError> {
        let api = Self::new(dll_path)?;
        api.json_to_canonical(json_str)
    }

    fn call_status_no_arg(&self, name: &[u8]) -> Result<bool, DmApiError> {
        let func = self.symbol::<StatusNoArgFn>(name)?;
        let status = unsafe { func() };
        Ok(status == 0)
    }

    fn call_status_with_str(&self, name: &[u8], value: &str) -> Result<bool, DmApiError> {
        let func = self.symbol::<StatusStrArgFn>(name)?;
        let c_value = CString::new(value)?;
        let status = unsafe { func(c_value.as_ptr()) };
        Ok(status == 0)
    }

    fn call_owned_string_no_arg(&self, name: &[u8]) -> Result<Option<String>, DmApiError> {
        let func = self.symbol::<OwnedStringNoArgFn>(name)?;
        let ptr = unsafe { func() };
        self.owned_ptr_to_string(ptr)
    }

    fn call_owned_string_with_str(
        &self,
        name: &[u8],
        value: &str,
    ) -> Result<Option<String>, DmApiError> {
        let func = self.symbol::<OwnedStringStrArgFn>(name)?;
        let c_value = CString::new(value)?;
        let ptr = unsafe { func(c_value.as_ptr()) };
        self.owned_ptr_to_string(ptr)
    }

    fn call_string_out(
        &self,
        name: &[u8],
        buffer_size: Option<usize>,
    ) -> Result<Option<String>, DmApiError> {
        let size = buffer_size
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_BUFFER_SIZE);
        let func = self.symbol::<StringOutFn>(name)?;
        let mut buffer = vec![0u8; size];
        let status = unsafe { func(buffer.as_mut_ptr().cast::<c_char>(), size as u32) };
        if status != 0 {
            return Ok(None);
        }
        Ok(Some(c_buffer_to_string(&buffer)))
    }

    fn call_envelope_no_arg(&self, name: &[u8]) -> Result<Option<Value>, DmApiError> {
        let raw = self.call_owned_string_no_arg(name)?;
        Ok(parse_json_value(raw))
    }

    fn call_envelope_with_options(
        &self,
        name: &[u8],
        options: Option<&Value>,
    ) -> Result<Option<Value>, DmApiError> {
        let func = self.symbol::<OwnedStringStrArgFn>(name)?;
        let encoded = encode_options(options)?;
        let arg = encoded.as_ref().map_or(ptr::null(), |v| v.as_ptr());
        let ptr = unsafe { func(arg) };
        let raw = self.owned_ptr_to_string(ptr)?;
        Ok(parse_json_value(raw))
    }

    fn owned_ptr_to_string(&self, ptr: *mut c_char) -> Result<Option<String>, DmApiError> {
        if ptr.is_null() {
            return Ok(None);
        }

        let text = unsafe { CStr::from_ptr(ptr.cast_const()) }
            .to_string_lossy()
            .into_owned();

        let free = self.symbol::<FreeStringFn>(b"DM_FreeString\0")?;
        unsafe {
            free(ptr.cast::<c_void>());
        }

        Ok(Some(text))
    }

    fn symbol<T>(&self, name: &[u8]) -> Result<Symbol<'_, T>, DmApiError> {
        let human = String::from_utf8_lossy(name)
            .trim_end_matches('\0')
            .to_owned();

        unsafe { self.lib.get::<T>(name) }.map_err(|source| DmApiError::LoadSymbol {
            name: human,
            source,
        })
    }
}

fn resolve_dll_path(explicit_path: Option<&Path>) -> PathBuf {
    let explicit = explicit_path
        .map(|v| v.as_os_str().to_string_lossy().trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let configured = env::var(ENV_DM_API_PATH)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let resolved = explicit
        .or(configured)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DLL_NAME));

    if resolved.is_absolute() {
        return resolved;
    }

    if let Ok(exe_path) = env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let candidate = exe_dir.join(&resolved);
            if candidate.exists() {
                return candidate;
            }

            if let Some(parent) = exe_dir.parent() {
                let candidate = parent.join(&resolved);
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }

    resolved
}

fn c_buffer_to_string(buffer: &[u8]) -> String {
    let len = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..len]).to_string()
}

fn static_ptr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }

    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn encode_options(options: Option<&Value>) -> Result<Option<CString>, DmApiError> {
    if let Some(value) = options {
        let encoded = value.to_string();
        return Ok(Some(CString::new(encoded)?));
    }
    Ok(None)
}

fn parse_json_value(raw: Option<String>) -> Option<Value> {
    let raw = raw?;
    serde_json::from_str::<Value>(&raw).ok()
}
