//! NVIDIA's per-executable shader heap, via the driver profile API.
//! Adapted from LARP's `nvprofile.rs` (gamingwithhomie/larp 6ec5cf2,
//! originally from Darner, GPL-3.0-or-later). Interface IDs are from the
//! NVIDIA NVAPI SDK's `nvapi_interface.h`.

use std::ffi::c_void;
use std::ptr::null_mut;

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};

const HEAP: u32 = 0x001A_BC0F;
const PROFILE: &str = "VIctory (shader heap)";
const MIB: u32 = 1 << 20;
const OK: i32 = 0;
const INVALID_USER_PRIVILEGE: i32 = -137;
const SETTING_NOT_FOUND: i32 = -160;
const PROFILE_NOT_FOUND: i32 = -163;
const EXECUTABLE_NOT_FOUND: i32 = -166;
const CURRENT_PROFILE: u32 = 0;
const DWORD: u32 = 0;
type Handle = *mut c_void;
type Unicode = [u16; 2048];

const fn version<T>() -> u32 {
    size_of::<T>() as u32 | (1 << 16)
}

fn unicode(value: &str) -> Result<Unicode> {
    let mut buffer = [0; 2048];
    for (index, unit) in value.encode_utf16().enumerate() {
        if unit == 0 || index == buffer.len() - 1 {
            bail!("The NVIDIA profile or executable name is invalid.");
        }
        buffer[index] = unit;
    }
    Ok(buffer)
}

#[repr(C)]
struct Profile {
    version: u32,
    name: Unicode,
    gpu_support: u32,
    predefined: u32,
    applications: u32,
    settings: u32,
}

#[repr(C)]
struct Application {
    version: u32,
    predefined: u32,
    name: Unicode,
    friendly_name: Unicode,
    launcher: Unicode,
}

#[repr(C)]
struct Setting {
    version: u32,
    name: Unicode,
    id: u32,
    kind: u32,
    location: u32,
    current_predefined: u32,
    predefined_valid: u32,
    predefined: [u8; 4100],
    current: [u8; 4100],
}

impl Setting {
    fn application_override(&self) -> bool {
        self.location == CURRENT_PROFILE && self.current_predefined == 0
    }

    fn bytes(&self) -> u32 {
        u32::from_ne_bytes(self.current[..4].try_into().expect("DWORD size"))
    }
}

const _: () = assert!(size_of::<Profile>() == 4116);
const _: () = assert!(size_of::<Application>() == 12296);
const _: () = assert!(size_of::<Setting>() == 12320);

struct Library(HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference returned by LoadLibraryExW.
        unsafe { FreeLibrary(self.0) };
    }
}

struct Api {
    _library: Library,
    initialized: bool,
    unload: unsafe extern "C" fn() -> i32,
    create_session: unsafe extern "C" fn(*mut Handle) -> i32,
    destroy_session: unsafe extern "C" fn(Handle) -> i32,
    load_settings: unsafe extern "C" fn(Handle) -> i32,
    save_settings: unsafe extern "C" fn(Handle) -> i32,
    global_profile: unsafe extern "C" fn(Handle, *mut Handle) -> i32,
    find_profile: unsafe extern "C" fn(Handle, *const u16, *mut Handle) -> i32,
    create_profile: unsafe extern "C" fn(Handle, *mut Profile, *mut Handle) -> i32,
    profile_info: unsafe extern "C" fn(Handle, Handle, *mut Profile) -> i32,
    find_app: unsafe extern "C" fn(Handle, *const u16, *mut Handle, *mut Application) -> i32,
    create_app: unsafe extern "C" fn(Handle, Handle, *mut Application) -> i32,
    get_setting: unsafe extern "C" fn(Handle, Handle, u32, *mut Setting) -> i32,
    set_setting: unsafe extern "C" fn(Handle, Handle, *mut Setting) -> i32,
    delete_setting: unsafe extern "C" fn(Handle, Handle, u32) -> i32,
}

impl Api {
    fn load() -> Result<Self> {
        let name = unicode("nvapi64.dll")?;
        // SAFETY: name is terminated and the DLL search is restricted to System32.
        let module = unsafe { LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            bail!("NVIDIA NVAPI is unavailable in System32.");
        }
        let library = Library(module);
        // SAFETY: the module is loaded and the symbol is a terminated C string.
        let entry = unsafe { GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast()) }
            .context("The NVIDIA driver does not export nvapi_QueryInterface")?;
        // SAFETY: this follows the documented x64 signature of nvapi_QueryInterface.
        let query: unsafe extern "C" fn(u32) -> *mut c_void = unsafe { std::mem::transmute(entry) };
        macro_rules! function {
            ($id:expr, $name:literal, $signature:ty) => {{
                // SAFETY: each ID and its paired signature follow the NVAPI SDK.
                let address = unsafe { query($id) };
                if address.is_null() {
                    bail!(concat!("The NVIDIA driver does not provide ", $name));
                }
                unsafe { std::mem::transmute::<*mut c_void, $signature>(address) }
            }};
        }
        let initialize = function!(0x0150_E828, "NvAPI_Initialize", unsafe extern "C" fn() -> i32);
        let mut api = Self {
            _library: library,
            initialized: false,
            unload: function!(0xD22B_DD7E, "NvAPI_Unload", unsafe extern "C" fn() -> i32),
            create_session: function!(0x0694_D52E, "NvAPI_DRS_CreateSession", unsafe extern "C" fn(*mut Handle) -> i32),
            destroy_session: function!(0xDAD9_CFF8, "NvAPI_DRS_DestroySession", unsafe extern "C" fn(Handle) -> i32),
            load_settings: function!(0x375D_BD6B, "NvAPI_DRS_LoadSettings", unsafe extern "C" fn(Handle) -> i32),
            save_settings: function!(0xFCBC_7E14, "NvAPI_DRS_SaveSettings", unsafe extern "C" fn(Handle) -> i32),
            global_profile: function!(0x617B_FF9F, "NvAPI_DRS_GetCurrentGlobalProfile", unsafe extern "C" fn(Handle, *mut Handle) -> i32),
            find_profile: function!(0x7E4A_9A0B, "NvAPI_DRS_FindProfileByName", unsafe extern "C" fn(Handle, *const u16, *mut Handle) -> i32),
            create_profile: function!(0xCC17_6068, "NvAPI_DRS_CreateProfile", unsafe extern "C" fn(Handle, *mut Profile, *mut Handle) -> i32),
            profile_info: function!(0x61CD_6FD6, "NvAPI_DRS_GetProfileInfo", unsafe extern "C" fn(Handle, Handle, *mut Profile) -> i32),
            find_app: function!(0xEEE5_66B2, "NvAPI_DRS_FindApplicationByName", unsafe extern "C" fn(Handle, *const u16, *mut Handle, *mut Application) -> i32),
            create_app: function!(0x4347_A9DE, "NvAPI_DRS_CreateApplication", unsafe extern "C" fn(Handle, Handle, *mut Application) -> i32),
            get_setting: function!(0x73BF_8338, "NvAPI_DRS_GetSetting", unsafe extern "C" fn(Handle, Handle, u32, *mut Setting) -> i32),
            set_setting: function!(0x577D_D202, "NvAPI_DRS_SetSetting", unsafe extern "C" fn(Handle, Handle, *mut Setting) -> i32),
            delete_setting: function!(0xE4A2_6362, "NvAPI_DRS_DeleteProfileSetting", unsafe extern "C" fn(Handle, Handle, u32) -> i32),
        };
        // SAFETY: the DLL stays loaded in `api` for all calls.
        checked(unsafe { initialize() }, "NvAPI_Initialize")?;
        api.initialized = true;
        Ok(api)
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: the initialization was balanced and any DRS session is already gone.
            unsafe { (self.unload)() };
        }
    }
}

fn checked(status: i32, operation: &str) -> Result<()> {
    match status {
        OK => Ok(()),
        INVALID_USER_PRIVILEGE => bail!("{operation} requires an Administrator PowerShell or Command Prompt."),
        otherwise => bail!("{operation} failed with NVAPI status {otherwise}"),
    }
}

struct Drs {
    api: Api,
    session: Handle,
}

impl Drs {
    fn open() -> Result<Self> {
        let api = Api::load()?;
        let mut session = null_mut();
        // SAFETY: session points at writable storage for an NVAPI handle.
        checked(unsafe { (api.create_session)(&mut session) }, "NvAPI_DRS_CreateSession")?;
        let drs = Self { api, session };
        // SAFETY: the owned session remains alive for this call.
        checked(unsafe { (drs.api.load_settings)(session) }, "NvAPI_DRS_LoadSettings")?;
        Ok(drs)
    }

    fn app_profile(&self, exe: &Unicode) -> Result<Option<Handle>> {
        let mut handle = null_mut();
        // SAFETY: all fields of the C application structure admit zero.
        let mut app: Box<Application> = Box::new(unsafe { std::mem::zeroed() });
        app.version = version::<Application>();
        // SAFETY: the name is terminated and the output buffers have the versioned sizes.
        let status = unsafe { (self.api.find_app)(self.session, exe.as_ptr(), &mut handle, &mut *app) };
        if status == EXECUTABLE_NOT_FOUND {
            return Ok(None);
        }
        checked(status, "NvAPI_DRS_FindApplicationByName")?;
        Ok(Some(handle))
    }

    fn profile_info(&self, handle: Handle) -> Result<Box<Profile>> {
        // SAFETY: all fields of the C profile structure admit zero.
        let mut info: Box<Profile> = Box::new(unsafe { std::mem::zeroed() });
        info.version = version::<Profile>();
        // SAFETY: handle belongs to this session and the versioned output is writable.
        checked(unsafe { (self.api.profile_info)(self.session, handle, &mut *info) }, "NvAPI_DRS_GetProfileInfo")?;
        Ok(info)
    }

    fn global_profile(&self) -> Result<Handle> {
        let mut handle = null_mut();
        // SAFETY: the session is live and the output handle is writable.
        checked(unsafe { (self.api.global_profile)(self.session, &mut handle) }, "NvAPI_DRS_GetCurrentGlobalProfile")?;
        Ok(handle)
    }

    fn add_profile(&self, exe: Unicode) -> Result<Handle> {
        let name = unicode(PROFILE)?;
        let mut handle = null_mut();
        // SAFETY: name is terminated and the output handle is writable.
        let status = unsafe { (self.api.find_profile)(self.session, name.as_ptr(), &mut handle) };
        if status == PROFILE_NOT_FOUND {
            // SAFETY: all fields of the C profile structure admit zero.
            let mut profile: Box<Profile> = Box::new(unsafe { std::mem::zeroed() });
            profile.version = version::<Profile>();
            profile.name = name;
            // SAFETY: the input profile and output handle are writable and correctly sized.
            checked(unsafe { (self.api.create_profile)(self.session, &mut *profile, &mut handle) }, "NvAPI_DRS_CreateProfile")?;
        } else {
            checked(status, "NvAPI_DRS_FindProfileByName")?;
            if self.profile_info(handle)?.applications != 0 {
                bail!("The profile {PROFILE:?} already belongs to another executable.");
            }
        }
        // SAFETY: all fields of the C application structure admit zero.
        let mut app: Box<Application> = Box::new(unsafe { std::mem::zeroed() });
        app.version = version::<Application>();
        app.name = exe;
        app.friendly_name = exe;
        // SAFETY: the profile is live and the input is a versioned application structure.
        checked(unsafe { (self.api.create_app)(self.session, handle, &mut *app) }, "NvAPI_DRS_CreateApplication")?;
        Ok(handle)
    }

    fn heap(&self, profile: Handle) -> Result<Option<Box<Setting>>> {
        // SAFETY: all fields of the C setting structure admit zero.
        let mut setting: Box<Setting> = Box::new(unsafe { std::mem::zeroed() });
        setting.version = version::<Setting>();
        // SAFETY: the profile belongs to this session and the output is versioned and writable.
        let status = unsafe { (self.api.get_setting)(self.session, profile, HEAP, &mut *setting) };
        if status == SETTING_NOT_FOUND {
            return Ok(None);
        }
        checked(status, "NvAPI_DRS_GetSetting")?;
        if setting.kind != DWORD {
            bail!("The NVIDIA driver returned a non-DWORD shader heap size.");
        }
        Ok(Some(setting))
    }

    fn set_heap(&self, profile: Handle, mib: u32) -> Result<()> {
        // SAFETY: all fields of the C setting structure admit zero.
        let mut setting: Box<Setting> = Box::new(unsafe { std::mem::zeroed() });
        setting.version = version::<Setting>();
        setting.id = HEAP;
        setting.kind = DWORD;
        setting.current[..4].copy_from_slice(&(mib * MIB).to_ne_bytes());
        // SAFETY: this is a versioned DWORD setting for a profile in this session.
        checked(unsafe { (self.api.set_setting)(self.session, profile, &mut *setting) }, "NvAPI_DRS_SetSetting")
    }
}

impl Drop for Drs {
    fn drop(&mut self) {
        // SAFETY: this is the owned session, which is destroyed exactly once.
        unsafe { (self.api.destroy_session)(self.session) };
    }
}

pub(crate) fn run(mb: Option<u32>, remove: bool) -> Result<()> {
    if mb.is_some_and(|value| !matches!(value, 1024 | 2048)) {
        bail!("Use --mb 1024 or --mb 2048.");
    }
    let exe = std::env::current_exe().context("Finding this executable")?;
    let exe = exe.file_name().and_then(|name| name.to_str()).context("Reading this executable's file name")?;
    let name = unicode(exe)?;
    let drs = Drs::open()?;
    let profile = drs.app_profile(&name)?;
    if mb.is_none() && !remove {
        return show(&drs, exe, profile);
    }
    if let Some(profile) = profile
        && drs.profile_info(profile)?.applications != 1
    {
        bail!("{exe} is in a shared NVIDIA application profile; changing it would affect other programs.");
    }
    if let Some(mib) = mb {
        let profile = match profile {
            Some(profile) => profile,
            None => drs.add_profile(name)?,
        };
        drs.set_heap(profile, mib)?;
    } else if let Some(profile) = profile
        && drs.heap(profile)?.is_some_and(|s| s.application_override())
    {
        // SAFETY: only the application-specific override in this session is removed.
        checked(unsafe { (drs.api.delete_setting)(drs.session, profile, HEAP) }, "NvAPI_DRS_DeleteProfileSetting")?;
    } else {
        return show(&drs, exe, profile);
    }
    // SAFETY: the session contains only the requested application profile change.
    checked(unsafe { (drs.api.save_settings)(drs.session) }, "NvAPI_DRS_SaveSettings")?;
    drop(drs);
    let drs = Drs::open()?;
    let profile = drs.app_profile(&name)?;
    let applied = match profile {
        Some(profile) => drs.heap(profile)?.filter(|s| s.application_override()).map(|s| s.bytes()),
        None => None,
    };
    if applied != mb.map(|mib| mib * MIB) {
        bail!("The NVIDIA driver did not persist the requested shader heap override for {exe}.");
    }
    show(&drs, exe, profile)?;
    println!("The setting applies the next time {exe} starts.");
    Ok(())
}

fn show(drs: &Drs, exe: &str, profile: Option<Handle>) -> Result<()> {
    let application = match profile {
        Some(profile) => drs.heap(profile)?,
        None => None,
    };
    let (setting, scope) = match application {
        Some(value) if value.location == CURRENT_PROFILE => (Some(value), "application profile"),
        Some(value) => (Some(value), "inherited"),
        None => (drs.heap(drs.global_profile()?)?, "inherited"),
    };
    match setting {
        Some(value) => {
            println!("{exe}: NVIDIA shader heap {} MiB ({scope})", value.bytes() / MIB);
        }
        None => println!("{exe}: NVIDIA shader heap uses the driver default"),
    }
    Ok(())
}
