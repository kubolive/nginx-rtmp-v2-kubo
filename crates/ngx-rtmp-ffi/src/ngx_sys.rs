//! Raw C-ABI bindings for NGINX dynamic module integration (`load_module libngx_rtmp_rs.so`).

use libc::{c_char, c_void, size_t};

pub const NGX_OK: isize = 0;
pub const NGX_ERROR: isize = -1;
pub const NGX_AGAIN: isize = -2;

pub const NGX_CORE_MODULE: usize = 0x4552_4F43; // "CORE"
pub const NGX_MAIN_CONF: usize = 0x0100_0000;
pub const NGX_DIRECT_CONF: usize = 0x0001_0000;
pub const NGX_CONF_TAKE1: usize = 0x0000_0002;
pub const NGX_CONF_BLOCK: usize = 0x0000_0100;

pub const NGX_MODULE_SIGNATURE_BYTES: &[u8] = b"8,4,8,0000111111010111001111111111100110\0";
pub const NGX_MODULE_V1_ABI_VERSION: usize = 1025003;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NgxStr {
    pub len: size_t,
    pub data: *const u8,
}

unsafe impl Sync for NgxStr {}

impl NgxStr {
    pub const fn empty() -> Self {
        Self {
            len: 0,
            data: std::ptr::null(),
        }
    }

    pub const fn from_static(s: &'static [u8]) -> Self {
        Self {
            len: s.len(),
            data: s.as_ptr(),
        }
    }

    pub const fn from_cstr(s: &'static [u8]) -> Self {
        Self {
            len: s.len().saturating_sub(1),
            data: s.as_ptr(),
        }
    }

    /// # Safety
    /// Caller must ensure `data` is valid for `len` bytes.
    pub unsafe fn as_str(&self) -> Option<&str> {
        if self.data.is_null() || self.len == 0 {
            return None;
        }
        let slice = std::slice::from_raw_parts(self.data, self.len);
        std::str::from_utf8(slice).ok()
    }
}

#[repr(C)]
pub struct NgxArray {
    pub elts: *mut c_void,
    pub nelts: usize,
    pub size: size_t,
    pub nalloc: usize,
    pub pool: *mut c_void,
}

#[repr(C)]
pub struct NgxConf {
    pub name: *mut c_char,
    pub args: *mut NgxArray,
    pub cycle: *mut c_void,
    pub pool: *mut c_void,
    pub temp_pool: *mut c_void,
    pub conf_file: *mut c_void,
    pub log: *mut c_void,
    pub ctx: *mut c_void,
    pub module_type: usize,
    pub cmd_type: usize,
    pub handler: *mut c_void,
    pub handler_conf: *mut c_void,
}

#[repr(C)]
pub struct NgxCommand {
    pub name: NgxStr,
    pub type_: usize,
    pub set: Option<
        unsafe extern "C" fn(cf: *mut c_void, cmd: *mut NgxCommand, conf: *mut c_void) -> *mut c_char,
    >,
    pub conf: usize,
    pub offset: usize,
    pub post: *mut c_void,
}

unsafe impl Sync for NgxCommand {}

impl NgxCommand {
    pub const fn null() -> Self {
        Self {
            name: NgxStr::empty(),
            type_: 0,
            set: None,
            conf: 0,
            offset: 0,
            post: std::ptr::null_mut(),
        }
    }
}

#[repr(C)]
pub struct NgxCoreModuleCtx {
    pub name: NgxStr,
    pub create_conf: Option<unsafe extern "C" fn(cycle: *mut c_void) -> *mut c_void>,
    pub init_conf: Option<unsafe extern "C" fn(cycle: *mut c_void, conf: *mut c_void) -> *mut c_char>,
}

unsafe impl Sync for NgxCoreModuleCtx {}

#[repr(C)]
pub struct NgxModule {
    pub ctx_index: usize,
    pub index: usize,
    pub name: *const c_char,
    pub spare0: usize,
    pub spare1: usize,
    pub version: usize,
    pub signature: *const c_char,
    pub ctx: *const c_void,
    pub commands: *const NgxCommand,
    pub type_: usize,
    pub init_master: Option<unsafe extern "C" fn(log: *mut c_void) -> isize>,
    pub init_module: Option<unsafe extern "C" fn(cycle: *mut c_void) -> isize>,
    pub init_process: Option<unsafe extern "C" fn(cycle: *mut c_void) -> isize>,
    pub init_thread: Option<unsafe extern "C" fn(cycle: *mut c_void) -> isize>,
    pub exit_thread: Option<unsafe extern "C" fn(cycle: *mut c_void)>,
    pub exit_process: Option<unsafe extern "C" fn(cycle: *mut c_void)>,
    pub exit_master: Option<unsafe extern "C" fn(cycle: *mut c_void)>,
    pub spare_hook0: usize,
    pub spare_hook1: usize,
    pub spare_hook2: usize,
    pub spare_hook3: usize,
    pub spare_hook4: usize,
    pub spare_hook5: usize,
    pub spare_hook6: usize,
    pub spare_hook7: usize,
}

unsafe impl Sync for NgxModule {}

/// Shared memory zone header (`ngx_shm_zone_t` payload) for cross-worker telemetry.
#[repr(C)]
pub struct ShmTelemetryHeader {
    pub magic: u64,
    pub active_workers: std::sync::atomic::AtomicU64,
    pub total_connections: std::sync::atomic::AtomicU64,
    pub total_kicked_sessions: std::sync::atomic::AtomicU64,
}

impl ShmTelemetryHeader {
    pub const MAGIC: u64 = 0x4E47_5852_544D_5052; // "NGXRTMPR"
}
