//! NGINX Dynamic Module (`libngx_rtmp_rs.so`) C-FFI entrypoint.

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod bridge;
pub mod ngx_sys;
pub mod relay_runner;

use bridge::{shutdown_engine, start_engine, EngineConfig};
use libc::{c_char, c_void};
use ngx_sys::{
    NgxCommand, NgxConf, NgxCoreModuleCtx, NgxModule, NgxStr, ShmTelemetryHeader, NGX_CONF_TAKE1,
    NGX_CORE_MODULE, NGX_DIRECT_CONF, NGX_ERROR, NGX_MAIN_CONF, NGX_MODULE_SIGNATURE_BYTES,
    NGX_MODULE_V1_ABI_VERSION, NGX_OK,
};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

static MODULE_NAME: &[u8] = b"ngx_rtmp_rs\0";
static CTX_NAME: NgxStr = NgxStr::from_static(b"rtmp_rs");

static NGX_RTMP_RS_CONF: OnceLock<Mutex<EngineConfig>> = OnceLock::new();

unsafe extern "C" fn create_core_conf(_cycle: *mut c_void) -> *mut c_void {
    let lock = NGX_RTMP_RS_CONF.get_or_init(|| Mutex::new(EngineConfig::default()));
    lock as *const Mutex<EngineConfig> as *mut c_void
}

unsafe extern "C" fn init_core_conf(_cycle: *mut c_void, _conf: *mut c_void) -> *mut c_char {
    std::ptr::null_mut()
}

#[cfg(target_os = "linux")]
extern "C" {
    /// NGINX global: 0=single, 1=master, 2=signaller, 3=worker, 4=helper (cache manager/loader).
    static ngx_process: usize;
    /// NGINX global worker index (0..worker_processes-1).
    static ngx_worker: usize;
}

#[cfg(target_os = "linux")]
unsafe fn should_host_engine() -> bool {
    (ngx_process == 0 || ngx_process == 3) && ngx_worker == 0
}

#[cfg(not(target_os = "linux"))]
unsafe fn should_host_engine() -> bool {
    true
}

#[no_mangle]
pub unsafe extern "C" fn ngx_rtmp_rs_ffi_init_process() -> isize {
    if !should_host_engine() {
        return NGX_OK;
    }

    let cfg = NGX_RTMP_RS_CONF
        .get_or_init(|| Mutex::new(EngineConfig::default()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    match start_engine(cfg) {
        Ok(_) => NGX_OK,
        Err(_) => NGX_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn ngx_rtmp_rs_ffi_exit_process() {
    if should_host_engine() {
        shutdown_engine();
    }
}

#[no_mangle]
pub unsafe extern "C" fn ngx_rtmp_rs_ffi_set_web_port(arg: *const c_char) {
    if arg.is_null() {
        return;
    }
    if let Ok(s) = std::ffi::CStr::from_ptr(arg).to_str() {
        let lock = NGX_RTMP_RS_CONF.get_or_init(|| Mutex::new(EngineConfig::default()));
        if let Ok(mut guard) = lock.lock() {
            guard.control_listen = parse_listen_arg(s, "127.0.0.1");
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn ngx_rtmp_rs_ffi_set_rtmp_port(arg: *const c_char) {
    if arg.is_null() {
        return;
    }
    if let Ok(s) = std::ffi::CStr::from_ptr(arg).to_str() {
        let lock = NGX_RTMP_RS_CONF.get_or_init(|| Mutex::new(EngineConfig::default()));
        if let Ok(mut guard) = lock.lock() {
            guard.rtmp_listen = parse_listen_arg(s, "0.0.0.0");
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn ngx_rtmp_rs_ffi_set_data_dir(arg: *const c_char) {
    if arg.is_null() {
        return;
    }
    if let Ok(s) = std::ffi::CStr::from_ptr(arg).to_str() {
        let lock = NGX_RTMP_RS_CONF.get_or_init(|| Mutex::new(EngineConfig::default()));
        if let Ok(mut guard) = lock.lock() {
            let p = PathBuf::from(s.trim());
            guard.data_dir = p.clone();
            guard.dvr_spillover_dir = Some(p);
        }
    }
}

unsafe extern "C" fn init_process(_cycle: *mut c_void) -> isize {
    ngx_rtmp_rs_ffi_init_process()
}

unsafe extern "C" fn exit_process(_cycle: *mut c_void) {
    ngx_rtmp_rs_ffi_exit_process();
}

/// Initializes a shared memory zone (`ngx_shm_zone_t`) for cross-worker atomic counters.
#[no_mangle]
pub unsafe extern "C" fn ngx_rtmp_rs_init_shm_zone(
    shm_ptr: *mut c_void,
    _data: *mut c_void,
) -> isize {
    if shm_ptr.is_null() {
        return NGX_ERROR;
    }
    let hdr = &*(shm_ptr as *const ShmTelemetryHeader);
    if hdr.magic != ShmTelemetryHeader::MAGIC {
        let mut_hdr = &mut *(shm_ptr as *mut ShmTelemetryHeader);
        mut_hdr.magic = ShmTelemetryHeader::MAGIC;
        mut_hdr.active_workers.store(1, Ordering::SeqCst);
        mut_hdr.total_connections.store(0, Ordering::SeqCst);
        mut_hdr.total_kicked_sessions.store(0, Ordering::SeqCst);
    } else {
        hdr.active_workers.fetch_add(1, Ordering::SeqCst);
    }
    NGX_OK
}

static NGX_RTMP_RS_CTX: NgxCoreModuleCtx = NgxCoreModuleCtx {
    name: CTX_NAME,
    create_conf: Some(create_core_conf),
    init_conf: Some(init_core_conf),
};

pub fn parse_listen_arg(arg: &str, default_host: &str) -> String {
    let trimmed = arg.trim();
    if trimmed.parse::<u16>().is_ok() {
        format!("{default_host}:{trimmed}")
    } else {
        trimmed.to_string()
    }
}

unsafe extern "C" fn set_web_port(
    cf: *mut c_void,
    _cmd: *mut NgxCommand,
    conf: *mut c_void,
) -> *mut c_char {
    if let (Some(arg), false) = (read_cf_arg1(cf), conf.is_null()) {
        let lock = &*(conf as *const Mutex<EngineConfig>);
        if let Ok(mut guard) = lock.lock() {
            guard.control_listen = parse_listen_arg(arg, "127.0.0.1");
        }
    }
    std::ptr::null_mut()
}

unsafe extern "C" fn set_rtmp_port(
    cf: *mut c_void,
    _cmd: *mut NgxCommand,
    conf: *mut c_void,
) -> *mut c_char {
    if let (Some(arg), false) = (read_cf_arg1(cf), conf.is_null()) {
        let lock = &*(conf as *const Mutex<EngineConfig>);
        if let Ok(mut guard) = lock.lock() {
            guard.rtmp_listen = parse_listen_arg(arg, "0.0.0.0");
        }
    }
    std::ptr::null_mut()
}

unsafe extern "C" fn set_data_dir(
    cf: *mut c_void,
    _cmd: *mut NgxCommand,
    conf: *mut c_void,
) -> *mut c_char {
    if let (Some(arg), false) = (read_cf_arg1(cf), conf.is_null()) {
        let lock = &*(conf as *const Mutex<EngineConfig>);
        if let Ok(mut guard) = lock.lock() {
            let p = PathBuf::from(arg.trim());
            guard.data_dir = p.clone();
            guard.dvr_spillover_dir = Some(p);
        }
    }
    std::ptr::null_mut()
}

unsafe fn read_cf_arg1(cf: *mut c_void) -> Option<&'static str> {
    if cf.is_null() {
        return None;
    }
    let cf_ref = &*(cf as *const NgxConf);
    if cf_ref.args.is_null() {
        return None;
    }
    let args = &*cf_ref.args;
    if args.nelts < 2 || args.elts.is_null() {
        return None;
    }
    let strs = std::slice::from_raw_parts(args.elts as *const NgxStr, args.nelts);
    strs[1].as_str()
}

static NGX_RTMP_RS_COMMANDS: [NgxCommand; 6] = [
    NgxCommand {
        name: NgxStr::from_cstr(b"rtmp_rs_web_port\0"),
        type_: NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        set: Some(set_web_port),
        conf: 0,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    NgxCommand {
        name: NgxStr::from_cstr(b"rtmp_rs_http_listen\0"),
        type_: NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        set: Some(set_web_port),
        conf: 0,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    NgxCommand {
        name: NgxStr::from_cstr(b"rtmp_rs_rtmp_port\0"),
        type_: NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        set: Some(set_rtmp_port),
        conf: 0,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    NgxCommand {
        name: NgxStr::from_cstr(b"rtmp_rs_listen\0"),
        type_: NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        set: Some(set_rtmp_port),
        conf: 0,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    NgxCommand {
        name: NgxStr::from_cstr(b"rtmp_rs_data_dir\0"),
        type_: NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        set: Some(set_data_dir),
        conf: 0,
        offset: 0,
        post: std::ptr::null_mut(),
    },
    NgxCommand::null(),
];

#[cfg(not(feature = "nginx-configure"))]
#[no_mangle]
pub static mut ngx_rtmp_rs_module: NgxModule = NgxModule {
    ctx_index: usize::MAX,
    index: usize::MAX,
    name: MODULE_NAME.as_ptr() as *const c_char,
    spare0: 0,
    spare1: 0,
    version: NGX_MODULE_V1_ABI_VERSION,
    signature: NGX_MODULE_SIGNATURE_BYTES.as_ptr() as *const c_char,
    ctx: &NGX_RTMP_RS_CTX as *const NgxCoreModuleCtx as *const c_void,
    commands: NGX_RTMP_RS_COMMANDS.as_ptr(),
    type_: NGX_CORE_MODULE,
    init_master: None,
    init_module: None,
    init_process: Some(init_process),
    init_thread: None,
    exit_thread: None,
    exit_process: Some(exit_process),
    exit_master: None,
    spare_hook0: 0,
    spare_hook1: 0,
    spare_hook2: 0,
    spare_hook3: 0,
    spare_hook4: 0,
    spare_hook5: 0,
    spare_hook6: 0,
    spare_hook7: 0,
};

#[cfg(not(feature = "nginx-configure"))]
#[no_mangle]
pub static mut ngx_modules: [*mut NgxModule; 2] = [
    &raw mut ngx_rtmp_rs_module,
    std::ptr::null_mut(),
];

#[cfg(not(feature = "nginx-configure"))]
#[no_mangle]
pub static mut ngx_module_names: [*const c_char; 2] = [
    MODULE_NAME.as_ptr() as *const c_char,
    std::ptr::null(),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shm_header_init() {
        let mut hdr = ShmTelemetryHeader {
            magic: 0,
            active_workers: std::sync::atomic::AtomicU64::new(0),
            total_connections: std::sync::atomic::AtomicU64::new(0),
            total_kicked_sessions: std::sync::atomic::AtomicU64::new(0),
        };
        let rc = unsafe { ngx_rtmp_rs_init_shm_zone(&mut hdr as *mut _ as *mut c_void, std::ptr::null_mut()) };
        assert_eq!(rc, NGX_OK);
        assert_eq!(hdr.magic, ShmTelemetryHeader::MAGIC);
        assert_eq!(hdr.active_workers.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_parse_listen_arg() {
        assert_eq!(parse_listen_arg("8081", "127.0.0.1"), "127.0.0.1:8081");
        assert_eq!(parse_listen_arg("0.0.0.0:1936", "0.0.0.0"), "0.0.0.0:1936");
    }
}
